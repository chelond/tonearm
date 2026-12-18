//! Anonymous YouTube Music discovery. Results keep only public catalog IDs,
//! titles and artwork. The playback engine resolves an ID only on play.
mod browse;
mod parse;
mod shelves;

use super::Page;
use crate::library::{CollectionKind, SearchResults, Tile, TrackItem};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://music.youtube.com";
const VERSION: &str = "1.20260707.12.00";
const SONGS: &str = "EgWKAQIIAWoKEAoQAxAEEAkQBQ==";
const NETWORK: &str =
    "Не удалось связаться с YouTube Music. Проверьте сеть или выберите другой источник.";

fn id(s: &str) -> bool {
    (2..=128).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn video_id(s: &str) -> bool {
    s.len() == 11 && id(s)
}

pub fn track_id(uri: &str) -> Option<&str> {
    uri.strip_prefix("music:track:").filter(|s| video_id(s))
}

fn link(q: &str) -> Result<Option<String>, String> {
    let q = q.trim();
    if q.starts_with('/') || q.starts_with("~/") || q.starts_with("file:") || q.contains(":\\") {
        return Err("Добавьте файл через раздел «Медиатека».".into());
    }
    if !q.contains("://") {
        return Ok(None);
    }
    let message = "Вставьте ссылку на песню YouTube Music или введите название";
    let url = url::Url::parse(q).map_err(|_| message)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return Err(message.into());
    }
    let key = match url.host_str() {
        Some("youtu.be") => Some(url.path().trim_start_matches('/').to_owned()),
        Some("music.youtube.com" | "www.youtube.com" | "youtube.com" | "m.youtube.com")
            if url.path() == "/watch" =>
        {
            url.query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned())
        }
        _ => None,
    };
    key.filter(|s| video_id(s))
        .map(Some)
        .ok_or_else(|| message.into())
}

#[derive(Default)]
struct Recent {
    // Successful reads only. A partial catalog can always be retried.
    pages: VecDeque<(Instant, Arc<Page>)>,
    tracks: HashMap<String, TrackItem>,
    tiles: HashMap<String, Tile>,
    // Only keep successful searches in this process. No query history on disk.
    queries: VecDeque<(String, Instant, SearchResults)>,
}

impl Recent {
    fn lookup(&self, query: &str) -> Option<&SearchResults> {
        let q = super::folded(query.trim());
        self.queries
            .iter()
            .find(|(key, when, _)| *key == q && when.elapsed() < Duration::from_secs(180))
            .map(|(_, _, results)| results)
    }

    fn keep(&mut self, query: &str, results: &SearchResults) {
        if results.tracks.is_empty() || query.len() > 512 {
            return;
        }
        let q = super::folded(query.trim());
        self.queries.retain(|(key, _, _)| *key != q);
        self.queries
            .push_front((q, Instant::now(), results.clone()));
        self.queries.truncate(10);
    }

    fn artist_songs(&self, artist: &Tile) -> Vec<TrackItem> {
        self.lookup(&artist.title)
            .into_iter()
            .flat_map(|r| &r.tracks)
            .filter(|t| t.artist_uri.as_ref() == Some(&artist.uri))
            .cloned()
            .collect()
    }
}

// Artist photos and related albums are optional. A slow secondary request
// must not block listening to an already available list of songs.
async fn search_shelves(
    songs: impl Future<Output = Result<Value, String>>,
    general: impl Future<Output = Result<Value, String>>,
) -> Result<SearchResults, String> {
    tokio::pin!(songs, general);
    let (song_data, other) = tokio::select! {
        songs = &mut songs => (songs, None),
        all = &mut general => (songs.await, Some(all)),
    };
    let mut r = song_data
        .as_ref()
        .map(|data| parse::search(data, true))
        .unwrap_or_default();
    let general = match other {
        Some(all) => all,
        None if r.tracks.is_empty() => general.await,
        None => match tokio::time::timeout(Duration::from_millis(650), general).await {
            Ok(data) => data,
            Err(_) => return Ok(r),
        },
    };
    if let Ok(data) = general {
        if r.tracks.is_empty() {
            r = parse::search(&data, true);
        }
        r.extend(parse::search(&data, false));
    } else {
        song_data?;
    }
    Ok(r)
}

#[derive(Clone)]
pub(super) struct Music<H = reqwest::Client> {
    client: H,
    recent: Arc<Mutex<Recent>>,
}

impl Music {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .https_only(true).connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(14))
                .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36")
                .build().unwrap_or_default(),
            recent: Arc::default(),
        }
    }
}

pub(super) trait ReadMusic: Sync {
    fn fetch(
        &self,
        method: &str,
        body: Value,
        legacy: Option<&str>,
    ) -> impl Future<Output = Result<Value, String>> + Send;
}

impl ReadMusic for reqwest::Client {
    async fn fetch(
        &self,
        method: &str,
        mut data: Value,
        legacy: Option<&str>,
    ) -> Result<Value, String> {
        data["context"] = json!({"client":{
            "clientName":"WEB_REMIX","clientVersion":VERSION,"hl":"ru",
        }});
        let mut request = self.post(format!("{ORIGIN}/youtubei/v1/{method}?prettyPrint=false"));
        if let Some(token) = legacy {
            request = request.query(&[("ctoken", token), ("continuation", token)]);
        }
        let response = request
            .header("origin", ORIGIN)
            .header("referer", format!("{ORIGIN}/"))
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", VERSION)
            .json(&data)
            .send()
            .await
            .map_err(|_| NETWORK)?;
        match response.status().as_u16() {
            200 => {}
            401 | 403 => {
                return Err(
                    "У этого источника нет открытого доступа в вашей сети. Попробуйте Audius."
                        .into(),
                );
            }
            429 => return Err("YouTube Music ограничил запросы. Попробуйте позже.".into()),
            status => return Err(format!("Ошибка YouTube Music (HTTP {status}).")),
        }
        crate::net::json_limited(response, crate::net::MAX_API)
            .await
            .ok_or_else(|| "Не удалось прочитать ответ YouTube Music.".to_owned())
    }
}

impl<H: ReadMusic> Music<H> {
    async fn post(&self, method: &str, body: Value) -> Result<Value, String> {
        self.client.fetch(method, body, None).await
    }

    fn remember(&self, tracks: &[TrackItem], tiles: impl Iterator<Item = Tile>) {
        let mut recent = self
            .recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recent.tracks.len() > 1500 {
            recent.tracks.clear();
        }
        if recent.tiles.len() > 750 {
            recent.tiles.clear();
        }
        recent
            .tracks
            .extend(tracks.iter().take(1500).map(|t| (t.uri.clone(), t.clone())));
        recent
            .tiles
            .extend(tiles.take(750).map(|t| (t.uri.clone(), t)));
    }

    pub fn known(&self, uri: &str) -> Option<TrackItem> {
        self.recent.lock().ok()?.tracks.get(uri).cloned()
    }

    pub async fn search(&self, query: &str) -> Result<SearchResults, String> {
        if let Some(key) = link(query)? {
            let item = self
                .next(&key)
                .await?
                .into_iter()
                .find(|t| track_id(&t.uri) == Some(key.as_str()))
                .ok_or("Эта запись недоступна на YouTube Music")?;
            self.remember(std::slice::from_ref(&item), std::iter::empty());
            return Ok(SearchResults {
                tracks: vec![item],
                ..Default::default()
            });
        }
        if let Some(result) = self.cached(query) {
            return Ok(result);
        }
        let mut r = search_shelves(
            self.post("search", json!({"query":query,"params":SONGS})),
            self.post("search", json!({"query":query})),
        )
        .await?;
        complete(&mut r, query);
        self.remember(
            &r.tracks,
            r.artists
                .iter()
                .chain(&r.albums)
                .chain(&r.playlists)
                .cloned(),
        );
        if let Ok(mut recent) = self.recent.lock() {
            recent.keep(query, &r);
        }
        Ok(r)
    }

    pub fn cached(&self, query: &str) -> Option<SearchResults> {
        self.recent.lock().ok()?.lookup(query).cloned()
    }

    async fn next(&self, key: &str) -> Result<Vec<TrackItem>, String> {
        let data = self
            .post(
                "next",
                json!({"videoId":key,"playlistId":format!("RDAMVM{key}"),"isAudioOnly":true}),
            )
            .await?;
        let tracks = parse::radio(&data);
        self.remember(&tracks, std::iter::empty());
        Ok(tracks)
    }

    pub async fn radio(&self, uri: &str) -> Result<Vec<TrackItem>, String> {
        let mut tracks = self
            .next(track_id(uri).ok_or("Неверная ссылка на трек")?)
            .await?;
        if let Some(i) = tracks.iter().position(|t| t.uri == uri) {
            tracks.swap(0, i);
        }
        if tracks.is_empty() {
            return Err("Не удалось подобрать похожие песни.".into());
        }
        Ok(tracks)
    }
}

fn complete(r: &mut SearchResults, query: &str) {
    // When the client only returns songs, artist and album links still work.
    let mut ids: HashSet<_> = r
        .artists
        .iter()
        .chain(&r.albums)
        .map(|t| t.uri.clone())
        .collect();
    for t in &r.tracks {
        if let Some(uri) = &t.artist_uri
            && ids.insert(uri.clone())
        {
            r.artists.push(Tile {
                kind: CollectionKind::Artist,
                uri: uri.clone(),
                title: t.artists.split(", ").next().unwrap_or(&t.artists).into(),
                subtitle: "Исполнитель".into(),
                image_url: t.image_url.clone(),
            });
        }
        if let Some(uri) = &t.album_uri
            && ids.insert(uri.clone())
        {
            r.albums.push(Tile {
                kind: CollectionKind::Album,
                uri: uri.clone(),
                title: t.album.clone(),
                subtitle: t.artists.clone(),
                image_url: t.image_url.clone(),
            });
        }
    }
    super::rank::rank(r, query, false);
    // Don't let an inferred guest artist displace a more relevant album or song.
    r.artists.truncate(24);
    r.albums.truncate(32);
}

#[cfg(test)]
mod tests;
