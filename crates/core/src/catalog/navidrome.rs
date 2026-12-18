//! OpenSubsonic. Only opaque IDs enter the queue and the cover and history models.
//! Authentication is added to the form body at the HTTP boundary.
use super::{
    Action, CollectionKind, Command, Event, Page, PageFeed, PageRequest, PlaylistSummary,
    SearchKind, Status, Tile, TrackItem, cancel, collections, files, folded, local_search, rank,
};
use crate::{Secret, config::NavidromeSettings, net};
use reqwest::{Response, Url};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinSet};

type Result<T> = std::result::Result<T, String>;
const INVALID: &str = "Проверьте адрес сервера Navidrome, включая https:// или http://";
const LOGIN: &str = "Navidrome не принял данные входа. Проверьте логин и пароль или API-ключ.";
const OFFLINE: &str = "Не удалось связаться с Navidrome. Проверьте адрес и подключение.";
const PAGE: usize = 500;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(text, "{b:02x}");
    }
    text
}

pub fn settings(address: &str, username: &str) -> Result<NavidromeSettings> {
    let mut url = Url::parse(address.trim()).map_err(|_| INVALID)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(INVALID.into());
    }
    let base = url
        .path()
        .trim_end_matches('/')
        .trim_end_matches("/rest")
        .to_owned();
    url.set_path(&format!("{base}/"));
    Ok(NavidromeSettings {
        url: url.to_string(),
        username: username.trim().into(),
    })
}

pub fn credential_id(config: &NavidromeSettings) -> String {
    let id = format!("{}\0{}", config.url, config.username);
    format!(
        "navidrome-{}",
        hex(ring::digest::digest(&ring::digest::SHA256, id.as_bytes()).as_ref())
    )
}

#[derive(Clone)]
pub struct Client(Arc<Inner>);
struct Inner {
    config: NavidromeSettings,
    secret: Secret,
    http: reqwest::Client,
    scan: std::sync::RwLock<std::sync::Weak<files::Scan>>,
}

impl Client {
    pub fn new(config: &NavidromeSettings, secret: Secret) -> Result<Self> {
        let config = settings(&config.url, &config.username)?;
        if secret.expose().is_empty() {
            return Err(LOGIN.into());
        }
        let http = reqwest::Client::builder()
            .user_agent("Tonearm")
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| OFFLINE)?;
        Ok(Self(Arc::new(Inner {
            config,
            secret,
            http,
            scan: Default::default(),
        })))
    }
    pub fn history_id(&self) -> String {
        let c = &self.0.config;
        if c.username.is_empty() {
            let mut profile = c.clone();
            profile.username = self.0.secret.expose().into();
            credential_id(&profile)
        } else {
            credential_id(c)
        }
    }
    async fn request(&self, method: &str, args: &[(&str, &str)]) -> Result<Response> {
        let inner = &self.0;
        let mut fields = vec![("c", "Tonearm"), ("v", "1.16.1"), ("f", "json")];
        let (salt, token);
        if inner.config.username.is_empty() {
            fields.push(("apiKey", inner.secret.expose()));
        } else {
            let mut nonce = [0u8; 16];
            SystemRandom::new()
                .fill(&mut nonce)
                .map_err(|_| "Не удалось создать соль")?;
            salt = hex(&nonce);
            token = hex(&crate::lastfm::md5(
                format!("{}{salt}", inner.secret.expose()).as_bytes(),
            ));
            fields.extend([
                ("u", inner.config.username.as_str()),
                ("t", &token),
                ("s", &salt),
            ]);
        }
        fields.extend_from_slice(args);
        let url = format!("{}rest/{method}.view", inner.config.url);
        let mut request = inner.http.post(url).form(&fields);
        // Bound each metadata page even if the server trickles bytes. Audio
        // uses the inactivity timeout only, so long tracks can play through.
        if method != "stream" {
            request = request.timeout(Duration::from_secs(30));
        }
        let response = request.send().await.map_err(|_| OFFLINE)?;
        match response.status().as_u16() {
            200..=299 => Ok(response),
            401 | 403 => Err(LOGIN.into()),
            300..=399 | 404 => Err(
                "Проверьте базовый адрес Navidrome. Укажите адрес без /app и без перенаправлений."
                    .into(),
            ),
            n => Err(format!("Ошибка Navidrome (HTTP {n})")),
        }
    }
    async fn json(&self, method: &str, args: &[(&str, &str)]) -> Result<Reply> {
        let body = net::body_limited(
            self.request(method, args).await?,
            net::MAX_API,
            Duration::from_secs(20),
        )
        .await
        .map_err(|_| OFFLINE)?;
        reply(&body)
    }
    pub async fn ping(&self) -> Result<()> {
        self.json("ping", &[]).await.map(|_| ())
    }
    pub async fn stream(&self, uri: &str) -> Result<Response> {
        let id = uri
            .strip_prefix("nav:track:")
            .filter(|id| !id.is_empty())
            .ok_or("Недопустимый трек Navidrome")?;
        let r = self
            .request(
                "stream",
                &[("id", id), ("format", "mp3"), ("maxBitRate", "320")],
            )
            .await?;
        if r.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .is_some_and(|v| {
                v.as_bytes().starts_with(b"application/json") || v.as_bytes().starts_with(b"text/")
            })
        {
            return Err("Navidrome не вернул аудиопоток. Проверьте доступ к треку.".into());
        }
        Ok(r)
    }
    pub(crate) async fn cover(&self, id: &str, size: u32) -> Result<Vec<u8>> {
        let response = self
            .request("getCoverArt", &[("id", id), ("size", &size.to_string())])
            .await?;
        net::body_limited(response, net::MAX_IMAGE, Duration::from_secs(15))
            .await
            .map_err(|_| OFFLINE.into())
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "subsonic-response")]
    response: Reply,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    status: String,
    error: Option<ApiError>,
    search_result3: Option<Songs>,
    playlists: Option<Lists>,
    playlist: Option<List>,
    lyrics_list: Option<LyricTracks>,
}
#[derive(Deserialize)]
struct LyricTracks {
    #[serde(rename = "structuredLyrics", default)]
    tracks: Vec<SongLyrics>,
}
#[derive(Deserialize)]
struct SongLyrics {
    synced: bool,
    #[serde(default)]
    line: Vec<Line>,
}
#[derive(Deserialize)]
struct Line {
    start: Option<u32>,
    value: String,
}

impl LyricTracks {
    fn best(self, ms: u32, words: bool) -> Option<crate::library::lyrics::Lyrics> {
        use crate::library::lyrics::{LyricLine, Lyrics, fill_timings};
        let track = self
            .tracks
            .into_iter()
            .filter(|t| !t.line.is_empty())
            .max_by_key(|t| t.synced)?;
        let mut lines: Vec<_> = track
            .line
            .into_iter()
            .map(|l| LyricLine {
                start_ms: l.start,
                text: l.value,
                words: vec![],
            })
            .collect();
        if words && track.synced {
            fill_timings(&mut lines, ms, true);
        }
        Some(Lyrics {
            lines,
            synced: track.synced,
            provider: "Navidrome".into(),
            ..Default::default()
        })
    }
}
#[derive(Deserialize)]
struct ApiError {
    code: u32,
}
fn reply(body: &[u8]) -> Result<Reply> {
    let r = serde_json::from_slice::<Envelope>(body)
        .map_err(|_| "Проверьте адрес сервера. Ожидался ответ Navidrome.")?
        .response;
    if r.status == "ok" {
        return Ok(r);
    }
    Err(match r.error.map(|e| e.code) {
        Some(40..=44) => LOGIN.into(),
        Some(50) => "Недостаточно прав на сервере Navidrome".into(),
        Some(70) => "Объект не найден в Navidrome. Обновите медиатеку.".into(),
        _ => "Navidrome отклонил запрос".into(),
    })
}
#[derive(Deserialize)]
struct Lists {
    #[serde(default)]
    playlist: Vec<List>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct List {
    id: String,
    name: String,
    owner: Option<String>,
    song_count: Option<u32>,
    cover_art: Option<String>,
    #[serde(default)]
    entry: Vec<Song>,
}
#[derive(Deserialize)]
struct Songs {
    #[serde(default)]
    song: Vec<Song>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Song {
    id: String,
    title: String,
    artist: Option<String>,
    artist_id: Option<String>,
    album: Option<String>,
    album_id: Option<String>,
    cover_art: Option<String>,
    duration: Option<f64>,
    track: Option<u32>,
    disc_number: Option<u32>,
    starred: Option<String>,
}
fn cover(id: Option<String>) -> Option<String> {
    id.filter(|s| !s.is_empty())
        .map(|s| format!("nav:cover:{s}"))
}
impl From<Song> for TrackItem {
    fn from(s: Song) -> Self {
        Self {
            uri: format!("nav:track:{}", s.id),
            title: s.title,
            artists: s.artist.unwrap_or_default(),
            artist_uri: s.artist_id.map(|id| format!("nav:artist:{id}")),
            album: s.album.unwrap_or_default(),
            album_uri: s.album_id.map(|id| format!("nav:album:{id}")),
            image_url: cover(s.cover_art),
            duration_ms: (s.duration.unwrap_or_default() * 1000.) as u32,
            track_number: s.track.unwrap_or_default(),
            disc_number: s.disc_number.unwrap_or_default(),
            playable: true,
            explicit: false,
        }
    }
}

#[derive(Default)]
struct Library {
    scan: Arc<files::Scan>,
    liked: HashSet<String>,
    playlists: Vec<PlaylistSummary>,
}

struct Snapshot {
    library: Library,
    groups: Event,
    playlist_error: Option<String>,
}

impl Library {
    fn set_liked(&mut self, uri: &str, saved: bool) {
        if saved {
            self.liked.insert(uri.to_owned());
        } else {
            self.liked.remove(uri);
        }
    }

    fn status(&self, scanning: bool) -> Event {
        Event::Catalog(Status {
            roots: vec![],
            scanning,
            count: self.scan.tracks.len(),
            skipped: 0,
            favorites: self.liked.iter().cloned().collect(),
        })
    }
    async fn sync(client: Client) -> Result<Snapshot> {
        let mut tracks = Vec::new();
        let mut liked = HashSet::new();
        let mut ids = HashSet::new();
        let mut offset = 0usize;
        loop {
            let response = client
                .json(
                    "search3",
                    &[
                        ("query", ""),
                        ("songCount", &PAGE.to_string()),
                        ("songOffset", &offset.to_string()),
                        ("albumCount", "0"),
                        ("artistCount", "0"),
                    ],
                )
                .await?;
            let songs = response
                .search_result3
                .ok_or("Navidrome не вернул каталог")?
                .song;
            let count = songs.len();
            let before = tracks.len();
            for s in songs {
                if s.id.is_empty() || !ids.insert(s.id.clone()) {
                    continue;
                }
                let starred = s.starred.is_some();
                let t = TrackItem::from(s);
                if starred {
                    liked.insert(t.uri.clone());
                }
                tracks.push(t);
            }
            if count < PAGE {
                break;
            }
            if tracks.len() == before {
                return Err("Не удалось получить следующую страницу Navidrome".into());
            }
            offset += count;
        }
        drop(ids);
        let mut playlists = vec![PlaylistSummary {
            uri: "nav:all".into(),
            name: "Все треки".into(),
            owner: "Navidrome".into(),
            track_count: tracks.len() as u32,
            image_url: tracks.first().and_then(|t| t.image_url.clone()),
        }];
        let playlist_error = match client.json("getPlaylists", &[]).await {
            Ok(reply) => {
                if let Some(lists) = reply.playlists {
                    playlists.extend(lists.playlist.into_iter().map(|p| PlaylistSummary {
                        uri: format!("nav:playlist:{}", p.id),
                        name: p.name,
                        owner: p.owner.unwrap_or_default(),
                        track_count: p.song_count.unwrap_or_default(),
                        image_url: cover(p.cover_art),
                    }));
                }
                None
            }
            Err(message) => Some(message),
        };
        let (scan, groups) = tokio::task::spawn_blocking(move || {
            let groups = collections(&tracks);
            let keys = rank::LocalIndex::new(&tracks);
            (
                Arc::new(files::Scan {
                    tracks,
                    keys,
                    skipped: 0,
                }),
                groups,
            )
        })
        .await
        .map_err(|_| "Не удалось обработать медиатеку Navidrome")?;
        Ok(Snapshot {
            library: Self {
                scan,
                liked,
                playlists,
            },
            groups,
            playlist_error,
        })
    }

    async fn publish(&self, groups: Event, events: &mpsc::Sender<Event>) {
        if let Event::LocalCollections { albums, .. } = &groups {
            let _ = events
                .send(Event::Home(albums.iter().take(12).cloned().collect()))
                .await;
        }
        let _ = events.send(groups).await;
        let _ = events.send(Event::Playlists(self.playlists.clone())).await;
        let _ = events
            .send(Event::LikedCount(self.liked.len() as u32))
            .await;
    }

    fn search(
        &self,
        query: &str,
        kind: Option<SearchKind>,
        offset: u32,
    ) -> crate::library::SearchResults {
        let mut r = local_search(&self.scan, query, kind, offset);
        if kind.is_none() || kind == Some(SearchKind::Playlist) {
            let q = folded(query);
            r.playlists = self
                .playlists
                .iter()
                .skip(1)
                .filter(|p| folded(&p.name).contains(&q))
                .skip(offset as usize)
                .take(super::FILE_PAGE + 1)
                .map(|p| Tile {
                    uri: p.uri.clone(),
                    kind: CollectionKind::Playlist,
                    title: p.name.clone(),
                    subtitle: p.owner.clone(),
                    image_url: p.image_url.clone(),
                })
                .collect();
            r.more[3] = r.playlists.len() > super::FILE_PAGE;
            r.playlists.truncate(super::FILE_PAGE);
        }
        r
    }
    fn page(&self, req: &PageRequest) -> Result<Page> {
        let tracks = &self.scan.tracks;
        match req {
            PageRequest::Liked => Ok(Page::new(
                "liked",
                "Любимые треки",
                "Navidrome",
                CollectionKind::Liked,
                tracks
                    .iter()
                    .filter(|t| self.liked.contains(&t.uri))
                    .cloned()
                    .collect(),
            )),
            PageRequest::Playlist(uri) if uri == "nav:all" => Ok(Page::new(
                uri,
                "Все треки",
                "Navidrome",
                CollectionKind::Playlist,
                tracks.clone(),
            )),
            PageRequest::Artist(uri) | PageRequest::Album(uri) => {
                let artist = matches!(req, PageRequest::Artist(_));
                let mut selected: Vec<_> = tracks
                    .iter()
                    .filter(|t| {
                        let id = if artist { &t.artist_uri } else { &t.album_uri };
                        id.as_ref() == Some(uri)
                    })
                    .cloned()
                    .collect();
                if !artist {
                    selected.sort_by_key(|t| (t.disc_number, t.track_number));
                }
                let tile = selected
                    .first()
                    .and_then(|t| super::group(t, artist))
                    .ok_or("Коллекция не найдена в Navidrome")?;
                let mut page = Page::tile(tile, selected);
                if artist {
                    page.include_albums();
                }
                Ok(page)
            }
            _ => Err("Плейлист не найден в Navidrome".into()),
        }
    }
}

async fn playlist(client: &Client, uri: &str, id: &str) -> Result<Page> {
    let p = client
        .json("getPlaylist", &[("id", id)])
        .await?
        .playlist
        .ok_or("Нет доступа к плейлисту")?;
    Ok(Page::tile(
        Tile {
            uri: uri.into(),
            kind: CollectionKind::Playlist,
            title: p.name,
            subtitle: p.owner.unwrap_or_else(|| "Navidrome".into()),
            image_url: cover(p.cover_art),
        },
        p.entry.into_iter().map(TrackItem::from).collect(),
    ))
}

impl Client {
    pub fn recording(&self, title: &str, artist: &str, duration: u32) -> Option<TrackItem> {
        let scan = self.0.scan.read().ok()?.upgrade()?;
        super::replacement::matching(&scan.tracks, title, artist, duration).cloned()
    }
    pub(super) async fn import(&self) -> Result<super::import::Batch> {
        let snapshot = Library::sync(self.clone()).await?;
        let mut batch = super::import::Batch::default();
        if snapshot.playlist_error.is_some() {
            batch.skipped += 1;
        }
        let lib = snapshot.library;
        batch.favorites = lib
            .scan
            .tracks
            .iter()
            .filter(|t| lib.liked.contains(&t.uri))
            .cloned()
            .collect();
        for list in lib.playlists.into_iter().skip(1) {
            let Some(id) = list.uri.strip_prefix("nav:playlist:") else {
                continue;
            };
            match playlist(self, &list.uri, id).await {
                Ok(page) => batch.list(
                    format!("{}:{}", self.history_id(), list.uri),
                    &list.name,
                    page.tracks,
                )?,
                Err(_) => batch.skipped += 1,
            }
        }
        Ok(batch)
    }
}

pub async fn run(
    client: Client,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) {
    let mut library = Library::default();
    let mut page_id = 0;
    let (mut page, mut search, mut lyric) = (None, None, None);
    // Keep serving the last complete catalog while one replacement loads.
    // Dropping the JoinSet cancels an outstanding request on shutdown.
    let mut updates = JoinSet::<Result<Snapshot>>::new();
    let mut edits = HashMap::<String, bool>::new();
    let mut initialized = false;
    let mut deferred = VecDeque::from([Command::Refresh]);
    loop {
        let cmd = if updates.is_empty()
            && let Some(cmd) = deferred.pop_front()
        {
            cmd
        } else {
            tokio::select! {
                _ = events.closed() => break,
                cmd = commands.recv(), if initialized || deferred.len() < commands.max_capacity() => {
                    let Some(cmd) = cmd else { break };
                    cmd
                }
                Some(result) = updates.join_next(), if !updates.is_empty() => {
                    initialized = true;
                    match result.unwrap_or_else(|_| Err("Не удалось обновить медиатеку Navidrome".into())) {
                        Ok(Snapshot { library: mut next, groups, playlist_error }) => {
                            // A track may already have been downloaded before
                            // the server confirmed a later star/unstar.
                            for (uri, saved) in &edits {
                                next.set_liked(uri, *saved);
                            }
                            if let Some(message) = playlist_error {
                                next.playlists.extend(library.playlists.into_iter().skip(1));
                                let _ = events.send(Event::Error(format!(
                                    "Не удалось получить плейлисты. {message}"
                                ))).await;
                            }
                            library = next;
                            if let Ok(mut scan)=client.0.scan.write(){ *scan=Arc::downgrade(&library.scan); }
                            library.publish(groups, &events).await;
                        }
                        Err(message) => {
                            let _ = events.send(Event::Error(message)).await;
                        }
                    }
                    edits.clear();
                    let _ = events.send(library.status(false)).await;
                    continue;
                }
            }
        };
        match cmd {
            Command::Catalog(Action::Shutdown) => break,
            Command::Refresh => {
                if updates.is_empty() {
                    let _ = events.send(library.status(true)).await;
                    updates.spawn(Library::sync(client.clone()));
                }
            }
            // Only the first load has no usable snapshot. Preserve command
            // order (including page IDs) and keep this queue bounded.
            cmd if !initialized => deferred.push_back(cmd),
            Command::Catalog(Action::CancelSearch) => cancel(&mut search),
            Command::Catalog(Action::LeavePage) => cancel(&mut page),
            Command::Search {
                query,
                kind,
                offset,
            } => {
                cancel(&mut search);
                let lib = Library {
                    scan: library.scan.clone(),
                    playlists: library.playlists.clone(),
                    ..Default::default()
                };
                let tx = events.clone();
                search = Some(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(130)).await;
                    let q = query.clone();
                    let event =
                        match tokio::task::spawn_blocking(move || lib.search(&q, kind, offset))
                            .await
                        {
                            Ok(results) => Event::Search {
                                query,
                                kind,
                                offset,
                                results,
                            },
                            Err(_) => Event::SearchError {
                                query,
                                message: "Не удалось выполнить поиск".into(),
                            },
                        };
                    let _ = tx.send(event).await;
                }));
            }
            Command::Open(req) => {
                cancel(&mut page);
                page_id += 1;
                let tx = events.clone();
                let api = client.clone();
                let lib = Library {
                    scan: library.scan.clone(),
                    liked: library.liked.clone(),
                    ..Default::default()
                };
                page = Some(tokio::spawn(async move {
                    let result = if let PageRequest::Playlist(uri) = &req
                        && let Some(id) = uri.strip_prefix("nav:playlist:")
                    {
                        playlist(&api, uri, id).await
                    } else {
                        lib.page(&req)
                    };
                    match result {
                        Ok(data) => PageFeed::new(page_id, &tx, Vec::new()).finish(data).await,
                        Err(message) => {
                            let _ = tx.send(Event::PageError { page_id, message }).await;
                        }
                    }
                }));
            }
            Command::Catalog(Action::Favorite(item, saved)) => {
                let uri = item.uri;
                if let Some(id) = uri.strip_prefix("nav:track:") {
                    let method = if saved { "star" } else { "unstar" };
                    match client.json(method, &[("id", id)]).await {
                        Ok(_) => {
                            library.set_liked(&uri, saved);
                            if !updates.is_empty() {
                                edits.insert(uri.clone(), saved);
                            }
                            let _ = events.send(Event::Saved { uri, saved }).await;
                        }
                        Err(message) => {
                            let _ = events.send(Event::Error(message)).await;
                        }
                    }
                    let _ = events
                        .send(Event::LikedCount(library.liked.len() as u32))
                        .await;
                    let _ = events.send(library.status(!updates.is_empty())).await;
                }
            }
            Command::TrackMeta(uri) => {
                if let Some(t) = library.scan.tracks.iter().find(|t| t.uri == uri) {
                    let _ = events.send(Event::TrackMeta(t.clone())).await;
                }
            }
            Command::Radio { uri, title } => {
                let mut tracks = Vec::new();
                if let Some(t) = library.scan.tracks.iter().find(|t| t.uri == uri) {
                    tracks.push(t.clone());
                    tracks.extend(
                        library
                            .scan
                            .tracks
                            .iter()
                            .filter(|s| s.uri != uri && s.artists == t.artists)
                            .take(39)
                            .cloned(),
                    );
                    tracks.extend(
                        library
                            .scan
                            .tracks
                            .iter()
                            .filter(|s| s.artists != t.artists)
                            .take(40 - tracks.len())
                            .cloned(),
                    );
                }
                let _ = events.send(Event::Radio { tracks, title }).await;
            }
            Command::Lyrics {
                uri,
                duration_ms,
                words,
                ..
            } => {
                cancel(&mut lyric);
                let api = client.clone();
                let tx = events.clone();
                lyric = Some(tokio::spawn(async move {
                    let lyrics = if let Some(id) = uri.strip_prefix("nav:track:") {
                        api.json("getLyricsBySongId", &[("id", id)])
                            .await
                            .ok()
                            .and_then(|r| r.lyrics_list)
                            .and_then(|tracks| tracks.best(duration_ms, words))
                    } else {
                        None
                    };
                    let _ = tx.send(Event::Lyrics { uri, lyrics }).await;
                }));
            }
            _ => {
                let _ = events
                    .send(Event::Error(
                        "Это действие недоступно в режиме Navidrome".into(),
                    ))
                    .await;
            }
        }
    }
    cancel(&mut search);
    cancel(&mut page);
    cancel(&mut lyric);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    use tokio::time::timeout;
    #[test]
    fn address_and_identity() {
        let a = settings(" https://test.example/media/rest/ ", " alex ").unwrap();
        assert_eq!(a.url, "https://test.example/media/");
        assert_ne!(
            credential_id(&a),
            credential_id(&settings(&a.url, "other").unwrap())
        );
        for invalid in [
            "file:///tmp/x",
            "https://me:password@example.org",
            "http://host/?apiKey=x",
            "bad",
        ] {
            assert!(settings(invalid, "a").is_err());
        }
        let failure=reply(br#"{"subsonic-response":{"status":"failed","error":{"code":40,"message":"sensitive"}}}"#);
        assert_eq!(failure.err().as_deref(), Some(LOGIN));
    }

    fn accept(
        server: &TcpListener,
        method: &str,
    ) -> (std::net::TcpStream, HashMap<String, String>) {
        let (mut socket, _) = server.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut raw = Vec::new();
        let mut chunk = [0; 1024];
        let form = loop {
            let n = socket.read(&mut chunk).unwrap();
            assert!(n > 0);
            raw.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&raw);
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                if body.len() < len {
                    continue;
                }
                assert!(head.starts_with(&format!("POST /music/rest/{method}.view HTTP/")));
                assert!(!text.contains("not-a-real-password"));
                break url::form_urlencoded::parse(body.as_bytes())
                    .into_owned()
                    .collect::<std::collections::HashMap<_, _>>();
            }
        };
        (socket, form)
    }
    fn respond(mut socket: std::net::TcpStream, extra: &str) {
        let body = format!(r#"{{"subsonic-response":{{"status":"ok"{extra}}}}}"#);
        write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    }

    #[tokio::test]
    async fn server_library_login_and_favorites() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = settings(
            &format!("http://{}/music", server.local_addr().unwrap()),
            "test",
        )
        .unwrap();
        let client = Client::new(&config, Secret::new("not-a-real-password")).unwrap();
        let worker = std::thread::spawn(move || {
            for (method, extra) in [
                ("ping", ""),
                (
                    "search3",
                    r#","searchResult3":{"song":[{"id":"s1","title":"Маяк","artist":"Луна","artistId":"r","album":"Берег","albumId":"a","duration":12.5,"coverArt":"im"}]}"#,
                ),
                (
                    "getPlaylists",
                    r#","playlists":{"playlist":[{"id":"p","name":"Дорога","songCount":1}]}"#,
                ),
                (
                    "getPlaylist",
                    r#","playlist":{"id":"p","name":"Дорога","entry":[{"id":"s1","title":"Маяк"}]}"#,
                ),
                ("star", ""),
                ("unstar", ""),
                ("ping", ""),
            ] {
                let (socket, form) = accept(&server, method);
                if form.contains_key("apiKey") {
                    assert!(!form.contains_key("u"));
                    assert_eq!(form["apiKey"], "demo&key");
                } else {
                    assert_eq!(form["u"], "test");
                    assert_eq!(
                        form["t"],
                        hex(&crate::lastfm::md5(
                            format!("not-a-real-password{}", form["s"]).as_bytes()
                        ))
                    );
                }
                if method == "star" || method == "unstar" {
                    assert_eq!(form["id"], "s1");
                }
                respond(socket, extra);
            }
        });
        client.ping().await.unwrap();
        let (tx, rx) = mpsc::channel(20);
        let (out, mut events) = mpsc::channel(32);
        let task = tokio::spawn(run(client, rx, out));
        macro_rules! read {
            () => {
                timeout(Duration::from_secs(5), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            };
        }
        loop {
            match read!() {
                Event::Playlists(p) => assert_eq!(p[1].uri, "nav:playlist:p"),
                Event::Catalog(s) if !s.scanning => {
                    assert_eq!(s.count, 1);
                    break;
                }
                Event::Error(e) => panic!("{e}"),
                _ => {}
            }
        }
        tx.send(Command::Search {
            query: "маяк".into(),
            kind: None,
            offset: 0,
        })
        .await
        .unwrap();
        let Event::Search { results, .. } = read!() else {
            panic!()
        };
        let t = results.tracks[0].clone();
        assert_eq!(t.duration_ms, 12500);
        assert_eq!(t.image_url.as_deref(), Some("nav:cover:im"));
        assert_eq!(results.albums[0].uri, "nav:album:a");
        for req in [
            PageRequest::Album("nav:album:a".into()),
            PageRequest::Playlist("nav:playlist:p".into()),
        ] {
            tx.send(Command::Open(req)).await.unwrap();
            assert!(matches!(read!(), Event::PageHeader { .. }));
            assert!(
                matches!(read!(),Event::PageTracks{tracks,..} if tracks[0].uri=="nav:track:s1")
            );
        }
        for saved in [true, false] {
            tx.send(Command::Catalog(Action::Favorite(
                Box::new(t.clone()),
                saved,
            )))
            .await
            .unwrap();
            assert!(matches!(read!(),Event::Saved{saved:s,..} if s==saved));
            assert!(matches!(read!(),Event::LikedCount(n) if n==u32::from(saved)));
            assert!(matches!(read!(),Event::Catalog(s) if s.favorites.contains(&t.uri)==saved));
        }
        tx.send(Command::Catalog(Action::Shutdown)).await.unwrap();
        task.await.unwrap();
        let api =
            Client::new(&settings(&config.url, "").unwrap(), Secret::new("demo&key")).unwrap();
        api.ping().await.unwrap();
        worker.join().unwrap();
    }

    #[tokio::test]
    async fn closing_the_window_cancels_the_first_scan_even_with_a_full_queue() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = settings(
            &format!("http://{}/music", server.local_addr().unwrap()),
            "guest",
        )
        .unwrap();
        let client = Client::new(&config, Secret::new("mock")).unwrap();
        let (ready, waiting) = tokio::sync::oneshot::channel();
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = accept(&server, "search3");
            ready.send(()).unwrap();
            assert_eq!(socket.read(&mut [0]).unwrap(), 0);
        });
        let (tx, rx) = mpsc::channel(1);
        let (out, events) = mpsc::channel(1);
        let service = tokio::spawn(run(client, rx, out));
        timeout(Duration::from_secs(3), waiting)
            .await
            .unwrap()
            .unwrap();
        for _ in 0..2 {
            timeout(
                Duration::from_secs(2),
                tx.send(Command::Open(PageRequest::Liked)),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert!(tx.try_send(Command::Catalog(Action::Shutdown)).is_err());
        drop(events);
        timeout(Duration::from_secs(2), service)
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || worker.join().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn refresh_keeps_search_and_favorites_live_until_the_snapshot_is_ready() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = settings(
            &format!("http://{}/music", server.local_addr().unwrap()),
            "guest",
        )
        .unwrap();
        let client = Client::new(&config, Secret::new("mock")).unwrap();
        let (resume, paused) = std::sync::mpsc::channel();
        let (waiting, mut barrier) = mpsc::channel(2);
        let worker = std::thread::spawn(move || {
            let take = |method| accept(&server, method).0;
            respond(
                take("search3"),
                r#","searchResult3":{"song":[{"id":"s1","title":"Маяк"}]}"#,
            );
            respond(
                take("getPlaylists"),
                r#","playlists":{"playlist":[{"id":"p","name":"В пути"}]}"#,
            );

            // Hold back the playlists after returning a stale unstarred song.
            respond(
                take("search3"),
                r#","searchResult3":{"song":[{"id":"s1","title":"Маяк"},{"id":"s2","title":"Берег"}]}"#,
            );
            let mut lists = take("getPlaylists");
            waiting.blocking_send(()).unwrap();
            respond(take("star"), "");
            paused.recv_timeout(Duration::from_secs(5)).unwrap();
            write!(
                lists,
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();

            // A failed song request must leave the entire last snapshot intact.
            let mut failed = take("search3");
            write!(
                failed,
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut hanging = take("search3");
            waiting.blocking_send(()).unwrap();
            assert_eq!(hanging.read(&mut [0]).unwrap(), 0);
        });

        let (tx, rx) = mpsc::channel(16);
        let (out, mut events) = mpsc::channel(32);
        let service = tokio::spawn(run(client, rx, out));
        macro_rules! read {
            () => {
                timeout(Duration::from_secs(3), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
            };
        }
        // Commands submitted before the first snapshot keep their original order.
        tx.send(Command::Open(PageRequest::Playlist("nav:all".into())))
            .await
            .unwrap();
        while !matches!(read!(), Event::Catalog(s) if !s.scanning && s.count == 1) {}
        assert!(matches!(read!(), Event::PageHeader { page_id: 1, .. }));
        assert!(matches!(read!(), Event::PageTracks { tracks, .. } if tracks.len() == 1));

        tx.send(Command::Refresh).await.unwrap();
        assert!(matches!(read!(), Event::Catalog(s) if s.scanning));
        timeout(Duration::from_secs(3), barrier.recv())
            .await
            .unwrap()
            .unwrap();
        tx.send(Command::Refresh).await.unwrap(); // coalesced
        tx.send(Command::Search {
            query: "маяк".into(),
            kind: None,
            offset: 0,
        })
        .await
        .unwrap();
        let Event::Search { results, .. } = read!() else {
            panic!("no results during refresh")
        };
        let track = results.tracks[0].clone();
        tx.send(Command::Catalog(Action::Favorite(Box::new(track), true)))
            .await
            .unwrap();
        assert!(matches!(read!(), Event::Saved { saved: true, .. }));
        assert_eq!(read!(), Event::LikedCount(1));
        assert!(matches!(read!(), Event::Catalog(s) if s.scanning && s.count == 1));

        resume.send(()).unwrap();
        assert!(matches!(read!(), Event::Error(e) if e.contains("503")));
        assert!(matches!(read!(), Event::Home(_)));
        assert!(matches!(read!(), Event::LocalCollections { .. }));
        assert!(
            matches!(read!(), Event::Playlists(p) if p.len() == 2 && p[0].track_count == 2 && p[1].uri=="nav:playlist:p")
        );
        assert_eq!(read!(), Event::LikedCount(1));
        let Event::Catalog(updated) = read!() else {
            panic!()
        };
        assert!(!updated.scanning);
        assert_eq!(updated.count, 2);
        assert_eq!(updated.favorites, ["nav:track:s1"]);

        tx.send(Command::Refresh).await.unwrap();
        assert!(matches!(read!(), Event::Catalog(s) if s.scanning));
        assert!(matches!(read!(), Event::Error(e) if e.contains("503")));
        assert_eq!(read!(), Event::Catalog(updated));

        tx.send(Command::Refresh).await.unwrap();
        timeout(Duration::from_secs(3), barrier.recv())
            .await
            .unwrap()
            .unwrap();
        tx.send(Command::Catalog(Action::Shutdown)).await.unwrap();
        timeout(Duration::from_secs(2), service)
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || worker.join().unwrap())
            .await
            .unwrap();
    }
}
