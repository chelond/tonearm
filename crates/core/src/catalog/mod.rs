//! Independent library. No session or Spotify client is constructed in this mode.
pub mod audius;
pub mod everywhere;
pub mod files;
pub mod helpers;
pub mod import;
pub mod music;
pub mod navidrome;
mod playlists;
mod rank;
pub mod replacement;
pub mod unified;
pub mod wave;
pub use playlists::Edit;
pub(crate) mod sleeve;

use crate::fsutil;
use crate::library::{
    CollectionKind, LibraryCommand as Command, LibraryEvent as Event, PageHeader, PageRequest,
    PlaylistSummary, SearchKind, SearchResults, Tile, TrackItem, lyrics,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const CHARTS: &[(&str, &str, &str)] = &[
    ("week", "Топ недели", ""),
    ("electronic", "Электроника", "Electronic"),
    ("hiphop", "Хип-хоп", "Hip-Hop/Rap"),
    ("ambient", "Эмбиент", "Ambient"),
    ("house", "Хаус", "House"),
    ("pop", "Поп", "Pop"),
    ("techno", "Техно", "Techno"),
    ("rock", "Рок", "Rock"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Import(Vec<PathBuf>),
    Merge(Box<import::Batch>),
    PlayFiles(Vec<PathBuf>),
    Forget(PathBuf),
    Wave {
        id: u64,
        refill: bool,
        request: wave::Request,
    },
    SearchMusic(String),
    SearchAll {
        id: u64,
        query: String,
        stream_music: bool,
    },
    CancelSearch,
    LeavePage,
    SearchFiles {
        query: String,
        kind: Option<SearchKind>,
        offset: u32,
    },
    Pin(Tile, bool),
    Favorite(Box<TrackItem>, bool),
    Playlist(Edit),
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub roots: Vec<PathBuf>,
    pub scanning: bool,
    pub count: usize,
    pub skipped: usize,
    pub favorites: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Library {
    roots: Vec<PathBuf>,
    favorites: Vec<TrackItem>,
    pins: Vec<Tile>,
    lists: Vec<playlists::Playlist>,
    last_id: u64,
}

impl Library {
    fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let data = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        fsutil::write_atomic(path, &data, fsutil::Access::Private)
    }

    fn favorite(&mut self, item: TrackItem, saved: bool) {
        self.favorites.retain(|t| t.uri != item.uri);
        if saved {
            self.favorites.insert(0, item);
        }
    }
}

#[derive(Clone)]
struct Page {
    header: PageHeader,
    tracks: Vec<TrackItem>,
    tiles: Vec<Tile>,
    incomplete: bool,
}

impl Page {
    fn new(
        uri: &str,
        title: &str,
        subtitle: &str,
        kind: CollectionKind,
        tracks: Vec<TrackItem>,
    ) -> Self {
        Self::tile(
            Tile {
                uri: uri.into(),
                kind,
                title: title.into(),
                subtitle: subtitle.into(),
                image_url: None,
            },
            tracks,
        )
    }

    fn tile(tile: Tile, tracks: Vec<TrackItem>) -> Self {
        let first = tracks.first();
        let header = PageHeader {
            kind: tile.kind,
            uri: tile.uri,
            title: tile.title,
            byline: tile.subtitle,
            byline_uri: if tile.kind == CollectionKind::Album {
                first.and_then(|t| t.artist_uri.clone())
            } else {
                None
            },
            total_tracks: Some(tracks.len() as u32),
            year: None,
            image_url: tile
                .image_url
                .or_else(|| first.and_then(|t| t.image_url.clone())),
        };
        Self {
            header,
            tracks,
            tiles: Vec::new(),
            incomplete: false,
        }
    }

    /// Keep service-supplied releases first. Songs can also reference older
    /// releases or collaborations missing from the artist's album shelf.
    fn include_albums(&mut self) {
        let mut ids: HashSet<_> = self.tiles.iter().map(|t| t.uri.clone()).collect();
        for track in &self.tracks {
            if let Some(uri) = &track.album_uri
                && ids.insert(uri.clone())
                && let Some(album) = group(track, false)
            {
                self.tiles.push(album);
            }
        }
    }
}

/// A page can grow over multiple network requests. Only send new track rows.
/// The user's own playlists stay outside the service cache.
struct PageFeed<'a> {
    id: u64,
    events: &'a mpsc::Sender<Event>,
    personal: Vec<Tile>,
    header: Option<PageHeader>,
    sent: usize,
    tiles: usize,
}

impl<'a> PageFeed<'a> {
    fn new(id: u64, events: &'a mpsc::Sender<Event>, personal: Vec<Tile>) -> Self {
        Self {
            id,
            events,
            personal,
            header: None,
            sent: 0,
            tiles: 0,
        }
    }

    async fn metadata(&mut self, page: &Page, done: bool) {
        let page_id = self.id;
        let mut header = page.header.clone();
        header.total_tracks = done.then_some(page.tracks.len() as u32);
        if self.header.as_ref() != Some(&header) {
            self.header = Some(header.clone());
            let _ = self
                .events
                .send(Event::PageHeader { page_id, header })
                .await;
        }
        let count = page.tiles.len() + self.personal.len();
        if self.tiles != count || (done && page.header.kind == CollectionKind::Artist) {
            self.tiles = count;
            let tiles = self.personal.iter().chain(&page.tiles).cloned().collect();
            let _ = self.events.send(Event::PageTiles { page_id, tiles }).await;
        }
    }

    async fn progress(&mut self, page: &Page) {
        self.metadata(page, false).await;
        if page.tracks.len() > self.sent {
            let tracks = page.tracks[self.sent..].to_vec();
            self.sent = page.tracks.len();
            let _ = self
                .events
                .send(Event::PageTracks {
                    page_id: self.id,
                    tracks,
                    done: false,
                })
                .await;
        }
    }

    async fn finish(mut self, mut page: Page) {
        self.metadata(&page, true).await;
        let page_id = self.id;
        let tracks = if self.sent == 0 {
            page.tracks
        } else {
            page.tracks.split_off(self.sent)
        };
        let _ = self
            .events
            .send(Event::PageTracks {
                page_id,
                tracks,
                done: true,
            })
            .await;
        if page.incomplete {
            let _ = self
                .events
                .send(Event::PageError {
                    page_id,
                    message: "Часть музыки не загрузилась".into(),
                })
                .await;
        }
    }
}

fn imported_page(pin: Option<Tile>, tracks: &[TrackItem]) -> Result<Page, String> {
    let unavailable = "Для полного каталога этого исполнителя или альбома выберите Spotify.";
    let tile = pin.ok_or(unavailable)?;
    let artist = tile.kind == CollectionKind::Artist;
    let title = folded(&tile.title);
    let subtitle = folded(&tile.subtitle);
    let found: Vec<_> = tracks
        .iter()
        .filter(|t| {
            if artist {
                folded(&t.artists) == title
            } else {
                folded(&t.album) == title && (subtitle.is_empty() || folded(&t.artists) == subtitle)
            }
        })
        .cloned()
        .collect();
    if found.is_empty() {
        return Err(unavailable.into());
    }
    let mut page = Page::tile(tile, found);
    if artist {
        page.include_albums();
    }
    Ok(page)
}

fn local_page(uri: &str, files: &[TrackItem]) -> Page {
    let tracks: Vec<_> = files
        .iter()
        .filter(|t| {
            uri == "local:all"
                || t.artist_uri.as_deref() == Some(uri)
                || t.album_uri.as_deref() == Some(uri)
        })
        .cloned()
        .collect();
    if let Some(t) = tracks.first() {
        if uri.starts_with("local:album:") {
            let (album, artist) = (t.album.clone(), t.artists.clone());
            return Page::new(uri, &album, &artist, CollectionKind::Album, tracks);
        }
        if uri.starts_with("local:artist:") {
            let name = t.artists.clone();
            let byline = if uri.starts_with("local:artist:shared-") {
                "Медиатека"
            } else {
                "Мои файлы"
            };
            let mut page = Page::new(uri, &name, byline, CollectionKind::Artist, tracks);
            page.include_albums();
            return page;
        }
    }
    Page::new(
        uri,
        "Мои файлы",
        "На этом компьютере",
        CollectionKind::Playlist,
        tracks,
    )
}

fn folded(s: &str) -> String {
    s.to_lowercase().replace('ё', "е")
}

fn group(t: &TrackItem, artist: bool) -> Option<Tile> {
    let (uri, title, kind) = if artist {
        (t.artist_uri.as_ref()?, &t.artists, CollectionKind::Artist)
    } else {
        (t.album_uri.as_ref()?, &t.album, CollectionKind::Album)
    };
    Some(Tile {
        uri: uri.clone(),
        title: title.clone(),
        kind,
        subtitle: if artist && uri.starts_with("nav:") {
            "Navidrome".into()
        } else if artist && uri.starts_with("local:artist:shared-") {
            "Медиатека".into()
        } else if artist {
            "Мои файлы".into()
        } else {
            t.artists.clone()
        },
        image_url: t.image_url.clone(),
    })
}

fn collections(tracks: &[TrackItem]) -> Event {
    let mut albums = Vec::new();
    let mut artists = Vec::new();
    let mut seen = HashSet::new();
    for t in tracks {
        if let Some(uri) = &t.album_uri
            && seen.insert(uri)
            && let Some(tile) = group(t, false)
        {
            albums.push(tile);
        }
        if let Some(uri) = &t.artist_uri
            && seen.insert(uri)
            && let Some(tile) = group(t, true)
        {
            artists.push(tile);
        }
    }
    artists.sort_by_cached_key(|t| folded(&t.title));
    Event::LocalCollections { albums, artists }
}

// Return at most one page per category. Importing thousands of files must
// not cause thousands of image decodes when the search field gets one letter.
const FILE_PAGE: usize = 48;
fn local_search(
    scan: &files::Scan,
    query: &str,
    kind: Option<SearchKind>,
    offset: u32,
) -> SearchResults {
    let mut result = SearchResults::default();
    let mut seen = HashSet::new();
    let mut counts = [0usize; 4];
    let mut include = |k: SearchKind| {
        let i = k.index();
        if kind.is_some_and(|v| v != k) || result.more[i] {
            return false;
        }
        counts[i] += 1;
        result.more[i] = counts[i] > offset as usize + FILE_PAGE;
        counts[i] > offset as usize && !result.more[i]
    };
    for i in scan.keys.matches(query) {
        let t = &scan.tracks[i];
        if include(SearchKind::Track) {
            result.tracks.push(t.clone());
        }
        if let Some(uri) = &t.artist_uri
            && seen.insert(uri)
            && include(SearchKind::Artist)
            && let Some(tile) = group(t, true)
        {
            result.artists.push(tile);
        }
        if let Some(uri) = &t.album_uri
            && seen.insert(uri)
            && include(SearchKind::Album)
            && let Some(tile) = group(t, false)
        {
            result.albums.push(tile);
        }
    }
    result
}

fn with_shelf(mut groups: Event, shelf: &[TrackItem]) -> Event {
    if !shelf.is_empty()
        && let Event::LocalCollections { albums, artists } = &mut groups
        && let Event::LocalCollections {
            albums: extra,
            artists: more,
        } = collections(shelf)
    {
        albums.extend(extra);
        artists.extend(more);
    }
    groups
}

fn publish_status(library: &Library, scan: &files::Scan, scanning: bool) -> Event {
    Event::Catalog(Status {
        roots: library.roots.clone(),
        scanning,
        count: scan.tracks.len(),
        skipped: scan.skipped,
        favorites: library.favorites.iter().map(|t| t.uri.clone()).collect(),
    })
}

async fn publish(
    events: &mpsc::Sender<Event>,
    library: &Library,
    scan: &files::Scan,
    scanning: bool,
) {
    let mut lists = vec![PlaylistSummary {
        uri: "local:all".into(),
        name: "Мои файлы".into(),
        owner: String::new(),
        track_count: scan.tracks.len() as u32,
        image_url: scan
            .tracks
            .first()
            .and_then(|t| t.image_url.clone())
            .or_else(|| Some("sleeve:files".into())),
    }];
    lists.extend(library.lists.iter().map(playlists::Playlist::summary));
    let _ = events.send(Event::Playlists(lists)).await;
    let _ = events
        .send(Event::LikedCount(library.favorites.len() as u32))
        .await;
    let _ = events.send(publish_status(library, scan, scanning)).await;
}

async fn radio(
    api: &audius::Api,
    uri: &str,
    files: &[TrackItem],
) -> Result<Vec<TrackItem>, String> {
    let (seed, mut rest) = if uri.starts_with("file:") {
        let t = files
            .iter()
            .find(|t| t.uri == uri)
            .cloned()
            .ok_or("Файл больше не в медиатеке")?;
        let mut rest = files.to_vec();
        rest.sort_by_key(|r| (r.artists != t.artists, r.album != t.album));
        (t, rest)
    } else {
        let t = api.details(uri).await?;
        let key = CHARTS
            .iter()
            .find(|(_, _, g)| g.eq_ignore_ascii_case(&t.album))
            .map_or("week", |c| c.0);
        let page = api.page(&format!("audius:chart:{key}")).await?;
        (t, page.tracks)
    };
    rest.retain(|t| t.uri != uri);
    rest.truncate(39);
    rest.insert(0, seed);
    Ok(rest)
}

fn cancel(task: &mut Option<JoinHandle<()>>) {
    if let Some(t) = task.take() {
        t.abort();
    }
}

pub async fn run(
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    import: Vec<PathBuf>,
) {
    let Some(dir) = directories::ProjectDirs::from("", "", "tonearm") else {
        let _ = events
            .send(Event::Error("Не найдена папка данных".into()))
            .await;
        return;
    };
    serve(
        commands,
        events,
        import,
        dir.data_dir().join("collection.json"),
        audius::Api::new(),
    )
    .await;
}

async fn serve(
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    import: Vec<PathBuf>,
    path: PathBuf,
    api: audius::Api,
) {
    let music = music::Music::new();
    let mut writable = true;
    let mut library = match Library::load(&path) {
        Ok(v) => v,
        Err(_) => {
            writable = false;
            let _ = events
                .send(Event::Error(
                    "Не удалось прочитать collection.json. Изменения временно не сохраняются."
                        .into(),
                ))
                .await;
            Library::default()
        }
    };
    let mut shelf = Arc::new(library.shelf());
    // File groups change only on a scan, not when a user likes an online song.
    let mut file_groups = Arc::new(collections(&[]));
    let mut scan = Arc::new(files::Scan::default());
    let mut page_id = 0;
    let mut wave_task = None;
    let mut wave_id = 0;
    let (mut page, mut search, mut mix, mut lyric) = (None, None, None, None);
    let mut scanning = false;
    let mut rescan = false;
    let (tx, mut rx) = mpsc::channel(1);
    let charts = CHARTS
        .iter()
        .map(|(key, title, _)| Tile {
            uri: format!("audius:chart:{key}"),
            title: (*title).into(),
            kind: CollectionKind::Playlist,
            subtitle: "Audius · за неделю".into(),
            image_url: Some(format!("sleeve:{key}")),
        })
        .collect();
    let _ = events.send(Event::Home(charts)).await;
    let _ = events.send(Event::Pins(library.pins.clone())).await;
    let mut initial = Some(Command::Catalog(Action::Import(import)));
    loop {
        let cmd = if let Some(c) = initial.take() {
            c
        } else {
            tokio::select! {
                cmd=commands.recv()=>match cmd {Some(c)=>c,None=>break},
                Some(result)=rx.recv()=>{
                    scanning=false;
                    match result {
                        Ok((s, groups)) => {
                            scan = Arc::new(s);
                            file_groups = Arc::new(groups);
                            if !rescan { let _ = events.send(with_shelf((*file_groups).clone(), &shelf)).await; }
                        }
                        Err(_)=>{let _=events.send(Event::Error("Не удалось прочитать музыку".into())).await;}
                    }
                    if !rescan { publish(&events,&library,&scan,false).await; continue; }
                    rescan=false;
                    Command::Refresh
                }
            }
        };
        let mut save = false;
        let mut rebuild_shelf = false;
        let mut refresh = false;
        match cmd {
            Command::Catalog(Action::Shutdown) => break,
            Command::Catalog(Action::LeavePage) => cancel(&mut page),
            Command::Catalog(Action::CancelSearch) => cancel(&mut search),
            Command::Catalog(Action::SearchAll {
                id,
                query,
                stream_music,
            }) => {
                cancel(&mut search);
                search = Some(tokio::spawn(everywhere::run(
                    id,
                    query,
                    stream_music,
                    scan.clone(),
                    music.clone(),
                    api.clone(),
                    events.clone(),
                )));
            }
            Command::Catalog(Action::SearchMusic(query)) => {
                cancel(&mut search);
                let events = events.clone();
                let music = music.clone();
                search = Some(tokio::spawn(async move {
                    let result = if let Some(page) = music.cached(&query) {
                        Ok(page)
                    } else {
                        tokio::time::sleep(Duration::from_millis(240)).await;
                        music.search(&query).await
                    };
                    let _ = events.send(Event::MusicSearch { query, result }).await;
                }));
            }
            Command::Catalog(Action::SearchFiles {
                query,
                kind,
                offset,
            }) => {
                cancel(&mut search);
                let events = events.clone();
                let scan = scan.clone();
                search = Some(tokio::spawn(async move {
                    let q = query.clone();
                    let event = match tokio::task::spawn_blocking(move || {
                        local_search(&scan, &q, kind, offset)
                    })
                    .await
                    {
                        Ok(results) => Event::LocalSearch {
                            query,
                            kind,
                            offset,
                            results,
                        },
                        Err(_) => Event::Error("Ошибка поиска по медиатеке".into()),
                    };
                    let _ = events.send(event).await;
                }));
            }
            Command::Catalog(Action::PlayFiles(paths)) => {
                cancel(&mut mix);
                let events = events.clone();
                mix = Some(tokio::spawn(async move {
                    let tracks = tokio::task::spawn_blocking(move || files::selected(paths)).await;
                    let reply = match tracks {
                        Ok(items) if !items.is_empty() => Event::PlaySelection(items),
                        _ => Event::Error(
                            "Не удалось открыть выбранные файлы. Проверьте путь и формат.".into(),
                        ),
                    };
                    let _ = events.send(reply).await;
                }));
            }
            Command::Catalog(Action::Import(paths)) => {
                for p in paths {
                    if let Ok(p) = p.canonicalize()
                        && !library.roots.contains(&p)
                    {
                        library.roots.push(p);
                        save = true;
                    } else if !p.exists() {
                        let _ = events
                            .send(Event::Error(
                                "Путь не найден. Проверьте имя файла или папки.".into(),
                            ))
                            .await;
                    }
                }
                refresh = true;
            }
            Command::Catalog(Action::Forget(path)) => {
                library.roots.retain(|p| p != &path);
                save = true;
                refresh = true;
            }
            Command::Refresh => refresh = true,
            Command::Catalog(Action::Merge(batch)) => {
                if !writable {
                    let _ = events
                        .send(Event::ImportFinished(Err(
                            "Не удалось прочитать медиатеку. Файл оставлен без изменений.".into(),
                        )))
                        .await;
                    continue;
                }
                // Merge into a private copy and publish only after atomic persistence.
                let mut next = library.clone();
                let destination = path.clone();
                let groups = file_groups.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let message = next.merge(*batch)?;
                    let shelf = Arc::new(next.shelf());
                    let groups = with_shelf((*groups).clone(), &shelf);
                    next.save(&destination).map_err(|_| {
                        "Не удалось сохранить импорт. Медиатека не изменена.".to_string()
                    })?;
                    Ok::<_, String>((next, shelf, groups, message))
                })
                .await
                .unwrap_or_else(|_| Err("Не удалось завершить импорт".into()));
                let message = match result {
                    Ok((next, updated, groups, message)) => {
                        library = next;
                        shelf = updated;
                        let _ = events.send(groups).await;
                        let _ = events.send(Event::Pins(library.pins.clone())).await;
                        publish(&events, &library, &scan, scanning).await;
                        Ok(message)
                    }
                    Err(e) => Err(e),
                };
                let _ = events.send(Event::ImportFinished(message)).await;
            }
            Command::Catalog(Action::Playlist(edit)) => {
                let deleted = matches!(&edit, Edit::Delete(_));
                rebuild_shelf = !matches!(
                    &edit,
                    Edit::Rename { .. } | Edit::Create { first: None, .. }
                );
                match library.edit(edit) {
                    Ok((uri, message)) => {
                        publish(&events, &library, &scan, scanning).await;
                        let _ = events
                            .send(Event::PlaylistChanged {
                                uri,
                                message,
                                deleted,
                            })
                            .await;
                        save = true;
                    }
                    Err(e) => {
                        let _ = events.send(Event::Error(e.into())).await;
                    }
                }
            }
            Command::Catalog(Action::Pin(tile, pinned)) => {
                library.pins.retain(|p| p.uri != tile.uri);
                if pinned {
                    library.pins.insert(0, tile);
                }
                let _ = events.send(Event::Pins(library.pins.clone())).await;
                save = true;
            }
            Command::Catalog(Action::Favorite(item, saved)) => {
                let uri = item.uri.clone();
                rebuild_shelf = !uri.starts_with("file:");
                library.favorite(*item, saved);
                let _ = events.send(Event::Saved { uri, saved }).await;
                let _ = events
                    .send(Event::LikedCount(library.favorites.len() as u32))
                    .await;
                let _ = events.send(publish_status(&library, &scan, scanning)).await;
                save = true;
            }
            Command::SetSaved { .. } => {}
            Command::Open(req) => {
                cancel(&mut page);
                page_id += 1;
                let events = events.clone();
                let api = api.clone();
                let scan = scan.clone();
                let music = music.clone();
                let shelf = shelf.clone();
                let playlist = match &req {
                    PageRequest::Playlist(uri) if uri.starts_with("mix:") => library.playlist(uri),
                    _ => None,
                };
                let personal = match &req {
                    PageRequest::Artist(uri) => library.artist_lists(uri),
                    _ => Vec::new(),
                };
                let pin = match &req {
                    PageRequest::Artist(uri)
                    | PageRequest::Album(uri)
                    | PageRequest::Playlist(uri) => {
                        library.pins.iter().find(|t| t.uri == *uri).cloned()
                    }
                    PageRequest::Liked => None,
                };
                let liked = (req == PageRequest::Liked).then(|| library.favorites.clone());
                page = Some(tokio::spawn(async move {
                    let mut feed = PageFeed::new(page_id, &events, personal);
                    let result = match req {
                        PageRequest::Liked => Ok(Page::new(
                            "liked",
                            "Любимые треки",
                            "На этом компьютере",
                            CollectionKind::Liked,
                            liked.unwrap_or_default(),
                        )),
                        PageRequest::Album(uri)
                        | PageRequest::Artist(uri)
                        | PageRequest::Playlist(uri) => {
                            if uri.starts_with("mix:") {
                                playlist.ok_or_else(|| "Плейлист больше не существует".into())
                            } else if uri.starts_with("spotify:") {
                                imported_page(pin, &shelf)
                            } else if uri.starts_with("music:") {
                                music.page(&uri, pin, &mut feed).await
                            } else if uri.starts_with("local:artist:shared-")
                                || uri.starts_with("local:album:shared-")
                            {
                                Ok(local_page(&uri, &shelf))
                            } else if uri.starts_with("local:") {
                                Ok(local_page(&uri, &scan.tracks))
                            } else {
                                api.page(&uri).await
                            }
                        }
                    };
                    match result {
                        Ok(mut p) => {
                            if p.header.uri == "liked" || p.header.uri.starts_with("mix:") {
                                for t in &mut p.tracks {
                                    import::shelf_links(t);
                                }
                            }
                            feed.finish(p).await
                        }
                        Err(message) => {
                            let _ = events.send(Event::PageError { page_id, message }).await;
                        }
                    }
                }));
            }
            Command::Search {
                query,
                kind,
                offset,
            } => {
                cancel(&mut search);
                let events = events.clone();
                let api = api.clone();
                search = Some(tokio::spawn(async move {
                    let result = {
                        if offset == 0 {
                            tokio::time::sleep(Duration::from_millis(330)).await;
                        }
                        api.search(&query, kind, offset).await
                    };
                    let event = match result {
                        Ok(results) => Event::Search {
                            query,
                            kind,
                            offset,
                            results,
                        },
                        Err(message) => Event::SearchError { query, message },
                    };
                    let _ = events.send(event).await;
                }));
            }
            Command::Catalog(Action::Wave {
                id,
                refill,
                request,
            }) => {
                // A background send can arrive after a newer press of Play.
                if id < wave_id {
                    continue;
                }
                wave_id = id;
                if !refill {
                    cancel(&mut mix);
                }
                cancel(&mut wave_task);
                let scan = scan.clone();
                let favorites = library.favorites.clone();
                let events = events.clone();
                wave_task = Some(tokio::spawn(async move {
                    let tracks = tokio::task::spawn_blocking(move || {
                        request.build(&scan.tracks, &favorites)
                    })
                    .await
                    .unwrap_or_default();
                    let _ = events.send(Event::Wave { id, refill, tracks }).await;
                }));
            }
            Command::Radio { uri, title } => {
                cancel(&mut mix);
                let events = events.clone();
                let api = api.clone();
                let scan = scan.clone();
                let music = music.clone();
                mix = Some(tokio::spawn(async move {
                    let result = if uri.starts_with("music:") {
                        music.radio(&uri).await
                    } else {
                        radio(&api, &uri, &scan.tracks).await
                    };
                    let event = match result {
                        Ok(tracks) => Event::Radio { tracks, title },
                        Err(m) => Event::Error(m),
                    };
                    let _ = events.send(event).await;
                }));
            }
            Command::Lyrics {
                uri,
                title,
                artist,
                duration_ms,
                words,
            } => {
                cancel(&mut lyric);
                let events = events.clone();
                lyric = Some(tokio::spawn(async move {
                    let lyrics =
                        lyrics::independent(&uri, &title, &artist, duration_ms, words).await;
                    let _ = events.send(Event::Lyrics { lyrics, uri }).await;
                }));
            }
            Command::TrackMeta(uri) => {
                let t = scan
                    .tracks
                    .iter()
                    .chain(shelf.iter())
                    .find(|t| t.uri == uri)
                    .cloned()
                    .or_else(|| music.known(&uri));
                let events = events.clone();
                let api = api.clone();
                tokio::spawn(async move {
                    let item = match t {
                        Some(t) => t,
                        None => api.details(&uri).await.unwrap_or(TrackItem {
                            uri,
                            ..Default::default()
                        }),
                    };
                    let _ = events.send(Event::TrackMeta(item)).await;
                });
            }
        }
        if save && writable {
            let snapshot = library.clone();
            let path = path.clone();
            let groups = file_groups.clone();
            match tokio::task::spawn_blocking(move || {
                snapshot.save(&path)?;
                Ok::<_, std::io::Error>(rebuild_shelf.then(|| {
                    let shelf = Arc::new(snapshot.shelf());
                    let groups = with_shelf((*groups).clone(), &shelf);
                    (shelf, groups)
                }))
            })
            .await
            {
                Ok(Ok(None)) => {}
                Ok(Ok(Some((updated, groups)))) => {
                    shelf = updated;
                    let _ = events.send(groups).await;
                }
                _ => {
                    let _ = events
                        .send(Event::Error(
                            "Не удалось сохранить медиатеку на диске".into(),
                        ))
                        .await;
                }
            }
        }
        if refresh {
            if scanning {
                rescan = true;
                continue;
            }
            let roots = library.roots.clone();
            let tags = path.with_file_name("music").join("tag-cache.json");
            if roots.is_empty() {
                if writable {
                    let _ = tokio::fs::remove_file(tags).await;
                }
                scan = Arc::new(files::Scan::default());
                file_groups = Arc::new(collections(&[]));
                let _ = events.send(collections(&shelf)).await;
            } else {
                scanning = true;
                let tx = tx.clone();
                tokio::spawn(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        let found = files::indexed_scan(roots, writable.then_some(tags.as_path()));
                        let grouped = collections(&found.tracks);
                        (found, grouped)
                    })
                    .await;
                    let _ = tx.send(result).await;
                });
            }
            publish(&events, &library, &scan, scanning).await;
        }
    }
    for task in [&mut page, &mut search, &mut mix, &mut lyric, &mut wave_task] {
        cancel(task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/audio")
    }

    #[test]
    fn reads_tags_and_deduplicates_an_overlapping_import() {
        let scan = files::scan(vec![folder(), folder().join("short.mp3")]);
        assert_eq!(scan.skipped, 0);
        let all = &scan.tracks;
        assert_eq!(all.len(), 3);
        assert!(
            all.iter()
                .all(|t| t.artists == "Лунный свет" && t.album == "Полночь" && t.playable)
        );
        let mp3 = &all[2];
        assert_eq!(mp3.title, "Маяк");
        assert_eq!(mp3.track_number, 3);
        assert!((1500..=1800).contains(&mp3.duration_ms));
        assert_eq!(local_search(&scan, "свет — озера", None, 0).tracks.len(), 1);
        assert_eq!(local_search(&scan, "СВЕТ", None, 0).albums.len(), 1);
        assert_eq!(
            local_page(mp3.album_uri.as_ref().unwrap(), all)
                .tracks
                .len(),
            3
        );
        assert_eq!(
            local_page(mp3.artist_uri.as_ref().unwrap(), all)
                .tracks
                .len(),
            3
        );
    }

    #[test]
    fn large_library_search_pages_each_category_independently() {
        let all: Vec<_> = (0..1000)
            .map(|i| TrackItem {
                title: format!("Волна {i}"),
                uri: format!("file:///song{i}.mp3"),
                album_uri: Some(format!("local:album:{}", i / 2)),
                artist_uri: Some(format!("local:artist:{}", i / 10)),
                ..Default::default()
            })
            .collect();
        let scan = files::Scan {
            keys: rank::LocalIndex::new(&all),
            tracks: all,
            skipped: 0,
        };
        let r = local_search(&scan, "волна", None, 0);
        assert_eq!(r.tracks.len(), FILE_PAGE);
        assert_eq!(r.more, [true, true, true, false]);
        let last = local_search(&scan, "волна", Some(SearchKind::Artist), 96);
        assert_eq!(last.artists.len(), 4);
        assert_eq!(last.artists[0].uri, "local:artist:96");
        assert!(last.tracks.is_empty() && last.albums.is_empty());
        assert_eq!(last.more, [false; 4]);
        let Event::LocalCollections { albums, artists } = collections(&scan.tracks) else {
            panic!()
        };
        assert_eq!((albums.len(), artists.len()), (500, 100));
    }

    #[test]
    fn local_search_ranks_before_paging_and_preserves_separate_files() {
        let mut tracks: Vec<_> = (0..100)
            .map(|i| TrackItem {
                title: format!("Озёра {i}"),
                ..Default::default()
            })
            .collect();
        tracks.extend((0..2).map(|i| TrackItem {
            title: "Озёра".into(),
            artists: "Свет".into(),
            uri: format!("file:///song{i}.mp3"),
            ..Default::default()
        }));
        let scan = files::Scan {
            keys: rank::LocalIndex::new(&tracks),
            tracks,
            skipped: 0,
        };
        for q in ["ОЗЕРА", "Свет — Озёра", "Озера Свет"] {
            let r = local_search(&scan, q, None, 0);
            assert_eq!(r.tracks[0].title, "Озёра");
            assert_eq!(r.tracks[1].title, "Озёра");
            assert_ne!(r.tracks[0].uri, r.tracks[1].uri);
        }
    }

    #[tokio::test]
    async fn local_lyrics_cover_and_unicode_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Песня #1 + 2.MP3");
        std::fs::copy(folder().join("short.mp3"), &file).unwrap();
        std::fs::write(
            file.with_extension("lrc"),
            "[00:00.20]Привет\n[00:01.00]Мир",
        )
        .unwrap();
        let image = dir.path().join("cover.png");
        image::RgbImage::new(16, 16).save(&image).unwrap();
        let t = files::scan(vec![dir.path().to_owned()]).tracks.remove(0);
        let l = lyrics::independent(&t.uri, "", "", 2000, false)
            .await
            .unwrap();
        assert_eq!(l.provider, "LRC");
        assert_eq!(l.lines[0].start_ms, Some(200));
        let cover = crate::covers::CoverCache::with_dir(None, 0)
            .get(t.image_url.as_ref().unwrap(), 12)
            .await
            .unwrap();
        assert_eq!(cover.width, 12);
        assert_eq!(
            files::path(&t.uri).unwrap().canonicalize().unwrap(),
            file.canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn favorites_and_roots_survive_restart_and_removal_does_not_delete_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.json");
        let (cmd, rx) = mpsc::channel(16);
        let (tx, mut events) = mpsc::channel(32);
        let task = tokio::spawn(serve(
            rx,
            tx,
            vec![folder()],
            path.clone(),
            audius::Api::new(),
        ));
        let mut status = None;
        while let Some(ev) = events.recv().await {
            if let Event::Catalog(s) = ev
                && !s.scanning
            {
                status = Some(s);
                break;
            }
        }
        let status = status.unwrap();
        assert_eq!(status.count, 3);
        let track = files::scan(vec![folder()]).tracks.remove(0);
        for _ in 0..2 {
            cmd.send(Command::Catalog(Action::Favorite(
                Box::new(track.clone()),
                true,
            )))
            .await
            .unwrap();
        }
        drop(cmd);
        task.await.unwrap();
        let mut library = Library::load(&path).unwrap();
        assert_eq!(library.roots.len(), 1);
        assert_eq!(library.favorites, vec![track.clone()]);
        library.favorite(track, false);
        library.save(&path).unwrap();
        assert!(Library::load(&path).unwrap().favorites.is_empty());
        let (cmd, rx) = mpsc::channel(8);
        let (tx, _events) = mpsc::channel(32);
        cmd.send(Command::Catalog(Action::Forget(library.roots.remove(0))))
            .await
            .unwrap();
        drop(cmd);
        serve(rx, tx, vec![], path.clone(), audius::Api::new()).await;
        assert!(Library::load(&path).unwrap().roots.is_empty());
        assert!(folder().join("short.mp3").is_file());
    }
}
