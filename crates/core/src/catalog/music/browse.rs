//! Public music browse requests. Artist searches are a fast preview only.
//! Follow the artist's song list, discography and playlist links independently.
use super::shelves::{Link, Scope, Shelf};
use super::{Music, ReadMusic, id, parse, shelves};
use crate::catalog::{Page, PageFeed, folded};
use crate::library::{CollectionKind, Tile};
use futures_util::{StreamExt, stream};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PLAYLISTS: &str = "Eg-KAQwIABAAGAAgACgBMABqChAEEAMQCRAFEAo=";
const EMPTY: &str = "В этой подборке нет доступных песен.";
const PARALLEL: usize = 3;

fn tile_from_uri(uri: &str) -> Result<Tile, String> {
    let (prefix, _) = uri
        .rsplit_once(':')
        .filter(|(_, key)| id(key))
        .ok_or("Неверная ссылка на подборку")?;
    let (kind, title) = match prefix {
        "music:album" => (CollectionKind::Album, "Альбом"),
        "music:artist" => (CollectionKind::Artist, "Исполнитель"),
        "music:playlist" => (CollectionKind::Playlist, "Плейлист"),
        _ => return Err("Неверный тип подборки".into()),
    };
    Ok(Tile {
        uri: uri.into(),
        kind,
        title: title.into(),
        subtitle: "YouTube Music".into(),
        image_url: None,
    })
}

fn key(tile: &Tile) -> &str {
    tile.uri.rsplit(':').next().unwrap_or_default()
}

fn merge<T>(target: &mut Vec<T>, seen: &mut HashSet<String>, items: Vec<T>, uri: fn(&T) -> &str) {
    target.extend(items.into_iter().filter(|t| seen.insert(uri(t).to_owned())));
}

fn named_playlist(name: &str, artist: &str) -> bool {
    let words = |s: &str| {
        folded(s)
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let artist = words(artist);
    !artist.is_empty() && words(name).windows(artist.len()).any(|part| part == artist)
}

impl<H: ReadMusic> Music<H> {
    fn cached_page(&self, uri: &str) -> Option<Arc<Page>> {
        self.recent
            .lock()
            .ok()?
            .pages
            .iter()
            .find(|(when, page)| {
                page.header.uri == uri && when.elapsed() < Duration::from_secs(300)
            })
            .map(|(_, p)| p.clone())
    }

    fn keep_page(&self, page: &Page) {
        if page.incomplete || page.tracks.len() > 10_000 {
            return;
        }
        let cached = Arc::new(page.clone());
        if let Ok(mut recent) = self.recent.lock() {
            recent
                .pages
                .retain(|(_, p)| p.header.uri != page.header.uri);
            recent.pages.push_front((Instant::now(), cached));
            while recent.pages.len() > 128
                || recent
                    .pages
                    .iter()
                    .map(|(_, p)| p.tracks.len() + p.tiles.len())
                    .sum::<usize>()
                    > 15_000
            {
                recent.pages.pop_back();
            }
        }
    }

    async fn read_all(&self, link: &Link, scope: Scope, tile: &mut Tile) -> Result<Shelf, String> {
        let data = self.post("browse", link.body()).await?;
        let mut shelf = shelves::read(&data, scope, tile);
        drop(data);
        if !shelf.recognized {
            return Err("Не удалось прочитать список YouTube Music.".into());
        }
        let mut tokens = HashSet::new();
        // New playlists use a POST continuation. Older grids expect the
        // original browse parameters plus two query-string parameters.
        while let Some(next) = shelf.next.take() {
            if !tokens.insert(next.clone()) {
                shelf.incomplete = true;
                break;
            }
            let answer = if next.legacy {
                self.client
                    .fetch("browse", link.body(), Some(&next.token))
                    .await
            } else {
                self.post("browse", json!({"continuation":next.token}))
                    .await
            };
            let Ok(data) = answer else {
                shelf.incomplete = true;
                break;
            };
            let part = shelves::read(&data, scope, tile);
            if !part.recognized {
                shelf.incomplete = true;
                break;
            }
            shelf.next = part.next;
            shelf.tracks.extend(part.tracks);
            shelf.tiles.extend(part.tiles);
        }
        Ok(shelf)
    }

    async fn collection(&self, mut tile: Tile) -> Result<Page, String> {
        if let Some(page) = self.cached_page(&tile.uri) {
            return Ok((*page).clone());
        }
        let mut shelf = self
            .read_all(&Link::new(key(&tile)), Scope::Songs, &mut tile)
            .await?;
        if shelf.tracks.is_empty() {
            return Err(EMPTY.into());
        }
        let mut ids = HashSet::new();
        shelf.tracks.retain(|t| ids.insert(t.uri.clone()));
        for (i, t) in shelf.tracks.iter_mut().enumerate() {
            t.track_number = i as u32 + 1;
        }
        if tile.kind == CollectionKind::Album && tile.subtitle == "YouTube Music" {
            tile.subtitle.clone_from(&shelf.tracks[0].artists);
        }
        self.remember(&shelf.tracks, std::iter::once(tile.clone()));
        let mut page = Page::tile(tile, shelf.tracks);
        page.header.year = shelf.year;
        if page.header.kind == CollectionKind::Album && shelf.artist_uri.is_some() {
            page.header.byline_uri = shelf.artist_uri;
        }
        page.incomplete = shelf.incomplete;
        self.keep_page(&page);
        Ok(page)
    }

    pub(in crate::catalog) async fn page(
        &self,
        uri: &str,
        pin: Option<Tile>,
        feed: &mut PageFeed<'_>,
    ) -> Result<Page, String> {
        let fallback = tile_from_uri(uri)?;
        let cached = self
            .recent
            .lock()
            .ok()
            .and_then(|r| r.tiles.get(uri).cloned());
        let tile = cached
            .or(pin)
            .filter(|t| t.uri == uri && t.kind == fallback.kind)
            .unwrap_or(fallback);
        if tile.kind != CollectionKind::Artist {
            return self.collection(tile).await;
        }
        if let Some(page) = self.cached_page(uri) {
            return Ok((*page).clone());
        }
        self.artist(tile, feed).await
    }

    async fn playlists(&self, name: &str) -> Vec<Tile> {
        // Not every artist has a featured-playlists shelf. Include only
        // playlist titles which contain the artist's whole name.
        if name == "Исполнитель" || name.trim().chars().count() < 2 {
            return vec![];
        }
        let request = self.post("search", json!({"query": name, "params": PLAYLISTS}));
        let Ok(Ok(response)) = tokio::time::timeout(Duration::from_secs(5), request).await else {
            return vec![];
        };
        parse::search(&response, false)
            .playlists
            .into_iter()
            .filter(|p| named_playlist(&p.title, name))
            .map(|mut p| {
                if p.subtitle == "Плейлист" {
                    p.subtitle = "Из поиска YouTube Music".into();
                }
                p
            })
            .collect()
    }

    async fn artist(&self, mut tile: Tile, feed: &mut PageFeed<'_>) -> Result<Page, String> {
        tile.subtitle = "YouTube Music".into();
        let seed = self
            .recent
            .lock()
            .map(|r| r.artist_songs(&tile))
            .unwrap_or_default();
        let mut page = Page::tile(tile.clone(), seed);
        if tile.title != "Исполнитель" {
            feed.progress(&page).await;
        }
        let profile = self
            .read_all(&Link::new(key(&tile)), Scope::Profile, &mut tile)
            .await;
        let mut profile = match profile {
            Ok(data) => data,
            Err(error) if page.tracks.is_empty() => return Err(error),
            Err(_) => {
                page.incomplete = true;
                page.include_albums();
                return Ok(page);
            }
        };
        page.header.title.clone_from(&tile.title);
        page.header.image_url.clone_from(&tile.image_url);
        page.incomplete = profile.incomplete
            || (!page.tracks.is_empty()
                && profile.tracks.is_empty()
                && profile.songs.is_none()
                && !profile
                    .tiles
                    .iter()
                    .any(|t| t.kind == CollectionKind::Album));
        let mut tracks: HashSet<_> = page.tracks.iter().map(|t| t.uri.clone()).collect();
        let mut tiles = HashSet::new();
        merge(&mut page.tracks, &mut tracks, profile.tracks, |t| &t.uri);
        merge(&mut page.tiles, &mut tiles, profile.tiles, |t| &t.uri);
        self.remember(
            &page.tracks,
            std::iter::once(tile.clone()).chain(page.tiles.iter().cloned()),
        );
        feed.progress(&page).await;

        let mut sources = Vec::new();
        if let Some(mut songs) = profile.songs.take() {
            if songs.key.starts_with("PL") || songs.key.starts_with("OLAK") {
                songs.key.insert_str(0, "VL");
            }
            sources.push(Some((Scope::Songs, songs)));
        }
        sources.extend(
            profile
                .groups
                .into_iter()
                .map(|link| Some((Scope::Groups, link))),
        );
        if !page
            .tiles
            .iter()
            .any(|t| t.kind == CollectionKind::Playlist)
        {
            sources.push(None);
        }
        let mut lists = stream::iter(sources)
            .map(|job| {
                let mut context = tile.clone();
                async move {
                    match job {
                        Some((scope, link)) => self.read_all(&link, scope, &mut context).await,
                        None => Ok(Shelf {
                            tiles: self.playlists(&context.title).await,
                            ..Default::default()
                        }),
                    }
                }
            })
            .buffered(PARALLEL);
        while let Some(answer) = lists.next().await {
            let Ok(shelf) = answer else {
                page.incomplete = true;
                continue;
            };
            page.incomplete |= shelf.incomplete;
            self.remember(&shelf.tracks, shelf.tiles.iter().cloned());
            merge(&mut page.tracks, &mut tracks, shelf.tracks, |t| &t.uri);
            merge(&mut page.tiles, &mut tiles, shelf.tiles, |t| &t.uri);
            feed.progress(&page).await;
        }
        // The channel's song list can itself be a top-N playlist. Read the
        // actual releases, not "appears on" albums inferred from search hits.
        // Ordered buffering keeps release/track order stable across requests.
        let releases: Vec<_> = page
            .tiles
            .iter()
            .filter(|t| t.kind == CollectionKind::Album)
            .cloned()
            .collect();
        let artist_name = folded(&tile.title);
        let mut albums = stream::iter(releases)
            .map(|mut release| {
                release.subtitle.clone_from(&tile.title);
                self.collection(release)
            })
            .buffered(PARALLEL);
        let mut failures = 0;
        let mut since_update = Instant::now();
        while let Some(answer) = albums.next().await {
            let album = match answer {
                Ok(album) => album,
                Err(message) if message == EMPTY => continue,
                Err(message) => {
                    page.incomplete = true;
                    failures += 1;
                    if failures >= 3 || message.contains("ограничил запросы") {
                        break;
                    }
                    continue;
                }
            };
            failures = 0;
            page.incomplete |= album.incomplete;
            let belongs = album.header.byline_uri.as_deref() == Some(&tile.uri)
                || folded(&album.header.byline) == artist_name;
            for mut track in album.tracks {
                if !belongs
                    && track.artist_uri.as_ref() != Some(&tile.uri)
                    && !track.artists.split(", ").any(|s| folded(s) == artist_name)
                {
                    continue;
                }
                if track.artist_uri.is_none() {
                    track.artist_uri = Some(tile.uri.clone());
                }
                if tracks.insert(track.uri.clone()) {
                    page.tracks.push(track);
                }
            }
            if since_update.elapsed() > Duration::from_millis(220) {
                feed.progress(&page).await;
                since_update = Instant::now();
            }
        }

        if page.tracks.is_empty()
            && tile.title != "Исполнитель"
            && let Ok(data) = self
                .post("search", json!({"query":tile.title, "params":super::SONGS}))
                .await
        {
            page.tracks = parse::search(&data, true)
                .tracks
                .into_iter()
                .filter(|t| t.artist_uri.as_ref() == Some(&tile.uri))
                .collect();
            page.incomplete = !page.tracks.is_empty();
        }
        if page.tracks.is_empty() && page.tiles.is_empty() {
            return Err(EMPTY.into());
        }
        page.include_albums();
        page.header.total_tracks = Some(page.tracks.len() as u32);
        self.remember(
            &page.tracks,
            std::iter::once(tile.clone()).chain(page.tiles.iter().cloned()),
        );
        self.keep_page(&page);
        Ok(page)
    }
}
