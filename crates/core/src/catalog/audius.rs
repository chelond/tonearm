//! Public, read-only Audius API. Store stable IDs, never temporary stream URLs.
use super::Page;
use crate::library::{CollectionKind, SearchKind, SearchResults, Tile, TrackItem};
use serde_json::Value;
use std::time::Duration;

const API: &str = "https://api.audius.co/v1";
const LIMIT: usize = 32;

fn valid(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn stream_url(uri: &str) -> Option<String> {
    let id = uri.strip_prefix("audius:track:")?;
    valid(id).then(|| format!("{API}/tracks/{id}/stream?app_name=Tonearm"))
}

fn text<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn picture(art: &Value) -> Option<String> {
    ["480x480", "150x150", "1000x1000"]
        .iter()
        .find_map(|k| text(art, k).filter(|url| crate::covers::audius_host(url)))
        .map(str::to_owned)
}

fn artist(user: &Value) -> Option<Tile> {
    let id = text(user, "id").filter(|s| valid(s))?;
    Some(Tile {
        uri: format!("audius:artist:{id}"),
        kind: CollectionKind::Artist,
        title: text(user, "name").or_else(|| text(user, "handle"))?.into(),
        subtitle: "Исполнитель · Audius".into(),
        image_url: picture(&user["profile_picture"])
            .or_else(|| Some(format!("sleeve:artist-{id}"))),
    })
}

fn playlist(obj: &Value) -> Option<Tile> {
    let id = text(obj, "id").filter(|s| valid(s))?;
    let album = obj["is_album"] == true;
    Some(Tile {
        uri: format!("audius:playlist:{id}"),
        kind: if album {
            CollectionKind::Album
        } else {
            CollectionKind::Playlist
        },
        title: text(obj, "playlist_name")
            .or_else(|| text(obj, "name"))?
            .into(),
        subtitle: text(&obj["user"], "name").unwrap_or("Audius").into(),
        image_url: picture(&obj["artwork"]).or_else(|| Some(format!("sleeve:{id}"))),
    })
}

fn track(obj: &Value) -> Option<TrackItem> {
    let id = text(obj, "id").filter(|s| valid(s))?;
    let user = artist(&obj["user"])?;
    if obj["is_streamable"] == false
        || obj["is_stream_gated"] == true
        || obj["access"]["stream"] == false
        || obj["is_delete"] == true
    {
        return None;
    }
    let album = playlist(&obj["album"]);
    Some(TrackItem {
        uri: format!("audius:track:{id}"),
        title: text(obj, "title")?.into(),
        artists: user.title,
        artist_uri: Some(user.uri),
        album: album
            .as_ref()
            .map(|a| a.title.clone())
            .unwrap_or_else(|| text(obj, "genre").unwrap_or("Audius").into()),
        album_uri: album.map(|a| a.uri),
        image_url: picture(&obj["artwork"]).or_else(|| Some(format!("sleeve:{id}"))),
        duration_ms: obj["duration"].as_u64().unwrap_or(0).min(86_400) as u32 * 1000,
        explicit: obj["is_explicit"] == true,
        playable: true,
        ..TrackItem::default()
    })
}

fn tracks(data: &Value) -> Vec<TrackItem> {
    data.as_array()
        .into_iter()
        .flatten()
        .filter_map(track)
        .collect()
}

#[derive(Clone)]
pub(super) struct Api<H = reqwest::Client>(H);

impl Api {
    pub fn new() -> Self {
        Self(
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .https_only(true)
                .user_agent("Tonearm")
                .build()
                .unwrap_or_default(),
        )
    }
}

/// Keep request construction identical for the live service and contract tests.
pub(super) trait ReadApi: Sync {
    fn fetch(&self, url: url::Url) -> impl Future<Output = Result<Value, String>> + Send;
}

impl ReadApi for reqwest::Client {
    async fn fetch(&self, url: url::Url) -> Result<Value, String> {
        let response = self.get(url).send().await.map_err(|_| {
            "Нет связи с Audius. Проверьте сеть или откройте «Мои файлы».".to_owned()
        })?;
        match response.status().as_u16() {
            200 => {}
            429 => return Err("Audius ограничил запросы. Попробуйте чуть позже.".into()),
            404 => return Err("Публикация недоступна на Audius.".into()),
            code => return Err(format!("Audius не ответил на запрос (HTTP {code}).")),
        }
        crate::net::json_limited(response, crate::net::MAX_API)
            .await
            .and_then(|mut data| data.get_mut("data").map(Value::take))
            .filter(|v| !v.is_null())
            .ok_or_else(|| "Audius вернул неполные данные. Повторите запрос.".into())
    }
}

fn canonical(query: &str) -> Result<Option<String>, String> {
    let s = query.trim();
    let value = if s.starts_with("audius.co/") {
        format!("https://{s}")
    } else {
        s.to_owned()
    };
    if s.starts_with('/') || s.starts_with("~/") || s.contains(":\\") || s.starts_with("file:") {
        return Err("Для импорта укажите путь в разделе «Медиатека».".into());
    }
    if !value.contains("://") {
        return Ok(None);
    }
    if let Ok(mut url) = url::Url::parse(&value)
        && matches!(url.scheme(), "https" | "http")
        && matches!(url.host_str(), Some("audius.co" | "www.audius.co"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.path().len() > 1
    {
        url.set_query(None);
        url.set_fragment(None);
        return Ok(Some(format!("https://audius.co{}", url.path())));
    }
    Err("Для поиска по ссылке нужен адрес трека, плейлиста или исполнителя на audius.co.".into())
}

impl<H: ReadApi> Api<H> {
    async fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value, String> {
        let mut url =
            url::Url::parse(&format!("{API}/{path}")).map_err(|_| "Неверный адрес Audius")?;
        url.query_pairs_mut()
            .append_pair("app_name", "Tonearm")
            .extend_pairs(params);
        self.0.fetch(url).await
    }

    async fn resolve(&self, url: &str) -> Result<SearchResults, String> {
        let data = self.get("resolve", &[("url", url)]).await?;
        let obj = data.get(0).unwrap_or(&data);
        let mut results = SearchResults::default();
        if obj.get("title").is_some() {
            results
                .tracks
                .push(track(obj).ok_or("Трек недоступен для прослушивания")?);
        } else if obj.get("playlist_name").is_some() || obj.get("is_album").is_some() {
            let list = playlist(obj).ok_or("Плейлист недоступен")?;
            if list.kind == CollectionKind::Album {
                results.albums.push(list);
            } else {
                results.playlists.push(list);
            }
        } else {
            results
                .artists
                .push(artist(obj).ok_or("Исполнитель не найден")?);
        }
        Ok(results)
    }

    pub async fn search(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        offset: u32,
    ) -> Result<SearchResults, String> {
        if let Some(url) = canonical(query)? {
            return self.resolve(&url).await;
        }
        let offset = offset.to_string();
        let limit = LIMIT.to_string();
        let params = [
            ("query", query),
            ("limit", limit.as_str()),
            ("offset", offset.as_str()),
        ];
        let fetch = |path, enabled| async move {
            if enabled {
                self.get(path, &params).await
            } else {
                Ok(Value::Null)
            }
        };
        let (songs, users, lists) = tokio::join!(
            fetch(
                "tracks/search",
                kind.is_none() || kind == Some(SearchKind::Track)
            ),
            fetch(
                "users/search",
                kind.is_none() || kind == Some(SearchKind::Artist)
            ),
            fetch(
                "playlists/search",
                kind.is_none() || matches!(kind, Some(SearchKind::Album | SearchKind::Playlist))
            ),
        );
        let mut results = SearchResults::default();
        if let Ok(data) = &songs {
            results.tracks = tracks(data);
            results.more[0] = results.tracks.len() == LIMIT;
        }
        if let Ok(data) = &users {
            results.artists = data
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(artist)
                .collect();
            results.more[2] = results.artists.len() == LIMIT;
        }
        if let Ok(data) = &lists {
            for tile in data.as_array().into_iter().flatten().filter_map(playlist) {
                if tile.kind == CollectionKind::Album {
                    results.albums.push(tile);
                } else {
                    results.playlists.push(tile);
                }
            }
        }
        super::rank::rank(&mut results, query, true);
        if results.is_empty() {
            songs?;
            users?;
            lists?;
        }
        Ok(results)
    }

    // Advance by raw response length, including gated and unavailable records.
    async fn artist_items<T>(
        &self,
        path: &str,
        parse: fn(&Value) -> Option<T>,
    ) -> Result<(Vec<T>, bool), String> {
        let mut items = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut offset = 0;
        loop {
            let from = offset.to_string();
            let mut params = vec![("limit", "100"), ("offset", from.as_str())];
            if path.ends_with("/tracks") {
                params.push(("sort_method", "plays"));
            }
            let data = match self.get(path, &params).await {
                Ok(data) => data,
                Err(_) if offset > 0 => return Ok((items, false)),
                Err(message) => return Err(message),
            };
            let rows = data
                .as_array()
                .ok_or("Не удалось прочитать страницу Audius.")?;
            let before = ids.len();
            for v in rows {
                if let Some(key) = text(v, "id")
                    && ids.insert(key.to_owned())
                    && let Some(item) = parse(v)
                {
                    items.push(item);
                }
            }
            if rows.len() < 100 {
                return Ok((items, true));
            }
            if before == ids.len() {
                return Ok((items, false));
            }
            offset += rows.len();
        }
    }

    pub async fn page(&self, uri: &str) -> Result<Page, String> {
        let invalid = "Эта подборка недоступна.";
        if let Some(key) = uri.strip_prefix("audius:chart:") {
            let (_, name, genre) = super::CHARTS
                .iter()
                .find(|(k, _, _)| *k == key)
                .ok_or(invalid)?;
            let mut params = vec![("time", "week"), ("limit", "50")];
            if !genre.is_empty() {
                params.push(("genre", *genre));
            }
            let songs = self.get("tracks/trending", &params).await?;
            return Ok(Page::new(
                uri,
                name,
                "Audius · за неделю",
                CollectionKind::Playlist,
                tracks(&songs),
            ));
        }
        if let Some(id) = uri.strip_prefix("audius:artist:").filter(|id| valid(id)) {
            let info = format!("users/{id}");
            let user = self.get(&info, &[]).await?;
            let tile = artist(&user).ok_or(invalid)?;
            let music = format!("{info}/tracks");
            let albums = format!("{info}/albums");
            let lists = format!("{info}/playlists");
            let (songs, albums, lists) = tokio::join!(
                self.artist_items(&music, track),
                self.artist_items(&albums, playlist),
                self.artist_items(&lists, playlist),
            );
            let (tracks, complete) = songs?;
            let mut page = Page::tile(tile, tracks);
            page.incomplete = !complete;
            let mut seen = std::collections::HashSet::new();
            for (group, kind) in [
                (albums, CollectionKind::Album),
                (lists, CollectionKind::Playlist),
            ] {
                let (tiles, complete) = group.unwrap_or_default();
                page.incomplete |= !complete;
                for mut tile in tiles {
                    if seen.insert(tile.uri.clone()) {
                        tile.kind = kind;
                        page.tiles.push(tile);
                    }
                }
            }
            page.include_albums();
            return Ok(page);
        }
        if let Some(id) = uri.strip_prefix("audius:playlist:").filter(|id| valid(id)) {
            let info = format!("playlists/{id}");
            let music = format!("{info}/tracks");
            let (list, songs) = tokio::try_join!(self.get(&info, &[]), self.get(&music, &[]))?;
            let tile = playlist(list.get(0).unwrap_or(&list)).ok_or(invalid)?;
            return Ok(Page::tile(tile, tracks(&songs)));
        }
        Err(invalid.into())
    }

    pub async fn details(&self, uri: &str) -> Result<TrackItem, String> {
        let id = uri
            .strip_prefix("audius:track:")
            .filter(|s| valid(s))
            .ok_or("Недоступный трек")?;
        track(&self.get(&format!("tracks/{id}"), &[]).await?)
            .ok_or_else(|| "Трек недоступен на Audius".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_public_streams_with_valid_ids() {
        let mut t = json!({"title":"Wave","id":"a3R","duration":155,"user":{"name":"A","id":"ff9"},"is_streamable":true,
            "artwork":{"480x480":"https://creatornode2.audius.co/content/123.jpg"}});
        let item = track(&t).unwrap();
        assert_eq!(item.duration_ms, 155000);
        assert!(item.image_url.is_some());
        assert_eq!(
            stream_url(&item.uri).unwrap(),
            "https://api.audius.co/v1/tracks/a3R/stream?app_name=Tonearm"
        );
        assert!(stream_url("audius:track:../private").is_none());
        assert!(stream_url("https://example.com").is_none());
        t["is_stream_gated"] = true.into();
        assert!(track(&t).is_none());
        t["is_stream_gated"] = false.into();
        t["access"] = json!({"stream":false});
        assert!(track(&t).is_none());
    }
    struct Fixture;
    impl ReadApi for Fixture {
        async fn fetch(&self, url: url::Url) -> Result<Value, String> {
            assert_eq!(url.host_str(), Some("api.audius.co"));
            let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(params["app_name"], "Tonearm");
            let artist = json!({"id":"abc","name":"Луна"});
            let album = json!({"id":"def","playlist_name":"Космос","is_album":true,"user":artist});
            let song =
                json!({"id":"xyz","title":"Тень","duration":195,"user":artist,"album":album});
            if url.path().ends_with("/search") {
                assert_eq!(params["query"], "рок + & джаз");
            }
            Ok(match url.path() {
                "/v1/resolve" => {
                    assert_eq!(params["url"], "https://audius.co/artist/song");
                    song
                }
                "/v1/tracks/trending" => {
                    assert_eq!(params["genre"], "Hip-Hop/Rap");
                    assert_eq!(params["time"], "week");
                    json!([song])
                }
                "/v1/tracks/search" | "/v1/playlists/def/tracks" | "/v1/users/abc/tracks" => {
                    json!([null,song,{"id":"invalid"}])
                }
                "/v1/playlists/search" | "/v1/playlists/def" => json!([album]),
                "/v1/users/search" => json!([artist]),
                "/v1/users/abc" => artist,
                "/v1/users/abc/albums" => json!([album]),
                "/v1/users/abc/playlists" => {
                    json!([{"id":"list","playlist_name":"Подборка","user":artist}])
                }
                "/v1/tracks/xyz" => song,
                _ => panic!("unexpected URL {url}"),
            })
        }
    }

    #[tokio::test]
    #[ignore = "requires internet access to Audius"]
    async fn public_audius_live() {
        let api = Api::new();
        let page = api.page("audius:chart:week").await.unwrap();
        let song = &page.tracks[0];
        let query = &song.title;
        assert!(
            !api.search(query, Some(SearchKind::Track), 0)
                .await
                .unwrap()
                .tracks
                .is_empty()
        );
        let response = api
            .0
            .get(stream_url(&song.uri).unwrap())
            .header("Range", "bytes=0-2047")
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(
                    |s| s.starts_with("audio/") || s.starts_with("application/octet-stream")
                )
        );
    }

    #[tokio::test]
    async fn search_resolve_and_browse() {
        let api = Api(Fixture);
        let r = api.search("рок + & джаз", None, 0).await.unwrap();
        assert_eq!(r.tracks.len(), 1);
        assert_eq!(r.tracks[0].album, "Космос");
        assert_eq!(r.artists[0].title, "Луна");
        assert_eq!(r.albums[0].uri, "audius:playlist:def");
        for uri in [&*r.artists[0].uri, &*r.albums[0].uri, "audius:chart:hiphop"] {
            let page = api.page(uri).await.unwrap();
            assert_eq!(page.tracks, r.tracks);
            if page.header.kind == CollectionKind::Artist {
                assert_eq!(page.tiles.len(), 2);
                assert_eq!(page.tiles[0].kind, CollectionKind::Album);
                assert_eq!(page.tiles[1].kind, CollectionKind::Playlist);
            }
        }
        assert_eq!(api.details(&r.tracks[0].uri).await.unwrap(), r.tracks[0]);
        let link = api
            .search("https://audius.co/artist/song?ref=discard", None, 0)
            .await
            .unwrap();
        assert_eq!(link.tracks, r.tracks);
        for bad in [
            "https://audius.co.example.com/path",
            "file:///tmp/song.mp3",
            "/home/music.mp3",
            "https://user@audius.co/path",
        ] {
            assert!(canonical(bad).is_err());
        }
    }

    #[tokio::test]
    async fn artist_paging_counts_raw_rows_and_stops_if_the_endpoint_repeats() {
        struct Many;
        impl ReadApi for Many {
            async fn fetch(&self, url: url::Url) -> Result<Value, String> {
                let params: std::collections::HashMap<_, _> = url.query_pairs().collect();
                let offset = params["offset"].parse::<usize>().unwrap();
                assert_eq!(params["limit"], "100");
                assert!(offset <= 200);
                if url.path().ends_with("/tracks") {
                    let end = (offset + 100).min(206);
                    let rows = (offset..end)
                        .map(|id| {
                            json!({"title":"Трек","id":format!("s{id}"),"is_stream_gated":id==45,
                        "user":{"id":"a","name":"Луна"}})
                        })
                        .collect();
                    return Ok(Value::Array(rows));
                }
                Ok(Value::Array(
                    (0..100)
                        .map(|i| json!({"playlist_name":"Подборка","id":format!("p{i}")}))
                        .collect(),
                ))
            }
        }
        let api = Api(Many);
        let (songs, complete) = api.artist_items("users/a/tracks", track).await.unwrap();
        assert_eq!(songs.len(), 205);
        assert!(complete);
        assert_eq!(songs[204].uri, "audius:track:s205");
        let (lists, complete) = api
            .artist_items("users/a/playlists", playlist)
            .await
            .unwrap();
        assert_eq!(lists.len(), 100);
        assert!(!complete);
    }
}
