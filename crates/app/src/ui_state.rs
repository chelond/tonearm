//! UI-thread state: maps backend events onto Slint properties and models.
//!
//! Lives in a thread-local because Slint objects and `Rc` models are not `Send`; backend events
//! reach it through `slint::invoke_from_event_loop`.

use std::cell::RefCell;
use std::rc::Rc;

use crate::art::Artwork;
use slint::{Color, ComponentHandle, Global, Image, ModelRc, VecModel};
use tonearm_core::library::lyrics::{LyricLine, current_line};
use tonearm_core::library::{
    CollectionKind, LibraryCommand, LibraryEvent, PageHeader, PageRequest, PlaylistSummary,
    SearchKind, SearchResults, Tile, TrackItem, format_duration,
};
use tonearm_player::{PlaybackState, PlayerCommand, QueueItem, QueueSnapshot, TrackInfo};

use crate::history::{self, Context, Entry, Resume, Store};
use crate::{
    AppWindow, LyricRow, LyricWord, PaletteRow, PlayView, PlaylistEntry, QueueRow, RowState,
    StatRow, Theme, ThemeCard, TileData, TrackData,
};
use crate::{smart, themes};

mod insights;
mod wave;
pub use insights::wrapped_rows;

/// Requests from the UI state to the async side (covers, playback, navigation).
pub enum Effect {
    Cover {
        url: String,
        size: u32,
        target: CoverTarget,
    },
    Open(PageRequest),
    Player(PlayerCommand),
    Search(LibraryCommand),
    Library(LibraryCommand),
    /// Write the history and resume files (off the UI thread).
    Save(Box<Store>),
    /// Write only the resume point (cheap; every few seconds while playing).
    SaveResume(Box<Resume>),
    /// Add a finished play to the permanent play log.
    LogPlay(Box<Entry>),
    /// Build a smart playlist off the UI thread; the answer carries `token`.
    /// `plays`: `None` reads the play log (sample data in the preview).
    Smart {
        token: u64,
        rule: Box<smart::Rule>,
        liked: Vec<TrackItem>,
        plays: Option<Vec<Entry>>,
    },
    /// Compute the summary of a year (0 = the latest with plays).
    Wrapped {
        year: i32,
        plays: Option<Vec<Entry>>,
    },
    LastFm(tonearm_core::lastfm::LastFmCommand),
    /// Write the smart playlist rules.
    SaveRules(Vec<smart::Rule>),
}

#[derive(Clone, PartialEq, Eq)]
pub enum CoverTarget {
    Home(String),
    Recent(String),
    Page(u64),
    Thumbnail(usize),
    Deck(String),
    Sleeve(String),
    Search(String),
    SearchTrack(usize),
    Playlist(String),
    History(String),
    Wrapped(String),
}

const DEFAULT_PAGE_ACCENT: Color = Color::from_rgb_u8(0x4A, 0x4A, 0x58);
// The expanded cover is at most 426 logical pixels. Allow for 2x scaling.
pub const DECK_SIDE: u32 = 432;
const RECENT_TILES: usize = 8;
const HISTORY_ROWS: usize = 30;

/// Something the quick-jump palette can do.
#[derive(Clone)]
enum PaletteAction {
    Page(crate::Page),
    Open(PageRequest),
    Search(String),
    Radio,
    Lyrics,
    Shuffle,
    Mini,
    Glass,
    Listening,
}

struct HistoryPage {
    request: PageRequest,
    tab: i32,
    card_filter: slint::SharedString,
    card_scroll: f32,
    track_filter: String,
    sort: i32,
}

#[derive(Default)]
pub struct UiState {
    pub page_id: u64,
    /// Events of pages older than this belong to a page we left (still in flight when we
    /// navigated): ignore them.
    min_page_id: u64,
    pub page_kind: Option<CollectionKind>,
    pub page_uri: String,
    pub page_title: String,
    page_image_url: Option<String>,
    pub byline_uri: Option<String>,
    pub tracks: Vec<TrackItem>,
    /// Rows shown (indices into `tracks`) after the filter and sort.
    view: Vec<usize>,
    filter: String,
    sort: i32,
    /// Play the page as soon as its tracks are in ("play" on a tile).
    autoplay: bool,
    pub page_tiles: Vec<Tile>,
    pub home: Vec<Tile>,
    pub playlists: Vec<PlaylistSummary>,
    history: Vec<HistoryPage>,
    // The full artist list can still be arriving when a listener presses Play.
    growing_queue: Option<u64>,
    artist_lists: Rc<VecModel<TileData>>,
    artist_matches: Rc<VecModel<TileData>>,
    return_to: Option<crate::Page>,
    pub current: Option<PageRequest>,
    pub playing_uri: String,
    favorites: std::collections::HashSet<String>,
    pub pending_item: Option<TrackItem>,
    playing: TrackInfo,
    /// Playback time of the current track, for the history (counted by the 1 s clock).
    listened_ms: u32,
    started_at: u64,
    /// What the queue plays (for history, the sidebar marker and resume).
    context: Context,
    /// The context items as last started, for resume.
    context_items: tonearm_player::QueueContext,
    wave: Option<wave::Session>,
    wave_seq: u64,
    pub track_rows: Rc<VecModel<TrackData>>,
    pub tile_rows: Rc<VecModel<TileData>>,
    pub home_rows: Rc<VecModel<TileData>>,
    albums: Vec<Tile>,
    artists: Vec<Tile>,
    pins: Vec<Tile>,
    library_rows: Rc<VecModel<TileData>>,
    recent_rows: Rc<VecModel<TileData>>,
    pub playlist_rows: Rc<VecModel<PlaylistEntry>>,
    history_rows: Rc<VecModel<TrackData>>,
    stat_track_rows: Rc<VecModel<StatRow>>,
    history_items: Vec<Entry>,
    top_items: Vec<Entry>,
    pub reopen_login: bool,
    pub search: SearchState,
    /// Name of what the queue plays, for the deck caption.
    pub context_name: String,
    /// Last queue state, to hand the queue over to a Connect device.
    pub queue: QueueSnapshot,
    pub devices: Vec<tonearm_core::connect::Device>,
    store: Store,
    /// Last session's track, shown paused until play is pressed.
    resume: Option<Resume>,
    lyrics_uri: String,
    /// Per-track timing fixes (`None` until the lyrics are first shown).
    lyrics_offsets: Option<std::collections::HashMap<String, i32>>,
    /// The fix for the track on screen: positive shows the words later.
    lyrics_offset: i32,
    /// Timed lines of the shown lyrics (empty when not synced).
    lyrics: Vec<LyricLine>,
    /// Last reported position and when it came: the song clock between reports.
    pos_anchor: (u32, Option<std::time::Instant>),
    /// Lyrics already requested for this track (the answer is on its way).
    lyrics_asked: String,
    /// The player reported the track only partly; its details are on the way.
    meta_pending: bool,
    /// The theme's accent when it does not follow the cover.
    theme_accent: Option<Color>,
    theme_light: bool,
    /// Colour picked from the playing cover, kept for theme switches.
    cover_rgb: Option<[u8; 3]>,
    themes: Option<themes::Catalog>,
    /// When the active theme file last changed (custom themes reload on edit).
    theme_mtime: Option<std::time::SystemTime>,
    theme_check: u32,
    /// The playing track's cover already fell back to the metadata once.
    deck_retried: bool,
    /// Album and first artist of the playing track (the player bar links to them).
    playing_album: Option<String>,
    playing_artist: Option<String>,
    /// A click on the title (false) or artist (true) waits for the track's details.
    open_when_known: Option<bool>,
    palette: Vec<PaletteAction>,
    /// Seconds since the resume state was last written.
    since_save: u32,
    queue_rows: Rc<VecModel<QueueRow>>,
    /// Pages seen lately, newest last: shown at once when opened again.
    page_cache: Vec<CachedPage>,
    /// The page came from `page_cache`; its fresh tracks are collected here and swapped in
    /// once complete, only if they differ.
    refresh: Option<Vec<TrackItem>>,
    /// Header now on screen, so an identical fresh one does not redraw it.
    shown_header: Option<PageHeader>,
    /// Colour taken from the page's cover.
    page_rgb: Option<[u8; 3]>,
    smart_rules: Vec<smart::Rule>,
    smart_rows: Rc<VecModel<PlaylistEntry>>,
    /// A smart page waits for Liked Songs: their header and tracks are collected here.
    smart_fetch: Option<insights::SmartFetch>,
    /// Rule open in the editor (`None`: a new one).
    smart_editing: Option<String>,
    /// Tracks of the year summary, in the order shown (for playing them).
    wrapped_items: Vec<Entry>,
    wrapped_rows: insights::WrappedRows,
    /// "Now playing" already sent to Last.fm for this track.
    np_sent: String,
    smart_seq: u64,
    /// Signed in to Last.fm with scrobbling on.
    pub lastfm_on: bool,
}

/// Pages kept in memory and tracks across all of them: about a few MB at most.
const PAGE_CACHE: usize = 12;
const PAGE_CACHE_TRACKS: usize = 20_000;

/// A loaded page, kept to show it again without waiting for the network.
struct CachedPage {
    key: (i32, String),
    header: Option<PageHeader>,
    image_url: Option<String>,
    rgb: Option<[u8; 3]>,
    tracks: Vec<TrackItem>,
    tiles: Vec<Tile>,
    scroll: f32,
}

/// What the search page shows.
#[derive(Default)]
pub struct SearchState {
    query: String,
    /// Just the current session, separated per source. Never replay a file
    /// search against an online catalogue when returning to the search page.
    recent: [Vec<String>; 4],
    generation: u64,
    // More responses may reorder the list while a context menu is open.
    menu_item: Option<TrackItem>,
    results: SearchResults,
    best: Option<Tile>,
    loading_more: bool,
    tracks: Rc<VecModel<TrackData>>,
    albums: Rc<VecModel<TileData>>,
    artists: Rc<VecModel<TileData>>,
    playlists: Rc<VecModel<TileData>>,
}

thread_local! {
    static STATE: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

pub fn init(w: &AppWindow) {
    let st = UiState {
        store: if std::env::var_os("TONEARM_UI_PREVIEW").is_some() {
            Store::default()
        } else {
            Store::load()
        },
        ..UiState::default()
    };
    w.set_page_tracks(ModelRc::from(st.track_rows.clone()));
    w.set_page_tiles(ModelRc::from(st.tile_rows.clone()));
    w.set_artist_lists(ModelRc::from(st.artist_lists.clone()));
    w.set_artist_matches(ModelRc::from(st.artist_matches.clone()));
    w.set_home_tiles(ModelRc::from(st.home_rows.clone()));
    w.set_library_tiles(ModelRc::from(st.library_rows.clone()));
    w.set_recent_tiles(ModelRc::from(st.recent_rows.clone()));
    w.set_playlists(ModelRc::from(st.playlist_rows.clone()));
    w.set_search_tracks(ModelRc::from(st.search.tracks.clone()));
    w.set_search_albums(ModelRc::from(st.search.albums.clone()));
    w.set_search_artists(ModelRc::from(st.search.artists.clone()));
    w.set_search_playlists(ModelRc::from(st.search.playlists.clone()));
    w.set_history_tracks(ModelRc::from(st.history_rows.clone()));
    w.set_stats_tracks(ModelRc::from(st.stat_track_rows.clone()));
    let mut st = st;
    st.init_insights(w);
    STATE.with(|s| *s.borrow_mut() = Some(st));
}

/// Runs `f` with the UI state; returns the effects it produced.
pub fn with<R>(f: impl FnOnce(&mut UiState) -> R) -> R {
    STATE.with(|s| f(s.borrow_mut().as_mut().expect("ui state initialised")))
}

fn rgba(c: themes::Rgba) -> Color {
    Color::from_argb_u8(c[3], c[0], c[1], c[2])
}

fn kind_code(kind: CollectionKind) -> i32 {
    match kind {
        CollectionKind::Liked => 0,
        CollectionKind::Playlist => 1,
        CollectionKind::Album => 2,
        CollectionKind::Artist => 3,
    }
}

pub fn request_from(kind: i32, uri: String) -> PageRequest {
    if smart::id_of(&uri).is_some() {
        return PageRequest::Playlist(uri);
    }
    match kind {
        0 => PageRequest::Liked,
        2 => PageRequest::Album(uri),
        3 => PageRequest::Artist(uri),
        _ => PageRequest::Playlist(uri),
    }
}

fn request_uri(req: &PageRequest) -> (i32, String) {
    match req {
        PageRequest::Liked => (0, "liked".to_owned()),
        PageRequest::Playlist(u) => (1, u.clone()),
        PageRequest::Album(u) => (2, u.clone()),
        PageRequest::Artist(u) => (3, u.clone()),
    }
}

fn tile_data(t: &Tile) -> TileData {
    TileData {
        uri: t.uri.clone().into(),
        artwork: t.image_url.as_deref().unwrap_or_default().into(),
        kind: kind_code(t.kind),
        title: t.title.clone().into(),
        subtitle: t.subtitle.clone().into(),
        image: Image::default(),
        has_image: false,
    }
}

fn row_state(t: &TrackItem, playing: &str) -> RowState {
    if !t.playable {
        RowState::Unavailable
    } else if t.uri == playing {
        RowState::Playing
    } else {
        RowState::Normal
    }
}

fn track_data(code: String, t: &TrackItem, playing: &str) -> TrackData {
    TrackData {
        liked: false,
        provider: "".into(),
        artwork: t.image_url.as_deref().unwrap_or_default().into(),
        artist_uri: t.artist_uri.as_deref().unwrap_or_default().into(),
        album_uri: t.album_uri.as_deref().unwrap_or_default().into(),
        code: code.into(),
        title: t.title.clone().into(),
        artist: t.artists.clone().into(),
        album: t.album.clone().into(),
        duration: match t.duration_ms {
            0 => "—".into(),
            ms => format_duration(u64::from(ms.max(1000))).into(),
        },
        state: row_state(t, playing),
        image: Image::default(),
        has_image: false,
    }
}

fn entry_track(e: &Entry) -> TrackItem {
    TrackItem {
        uri: e.uri.clone(),
        title: e.title.clone(),
        artists: e.artists.clone(),
        artist_uri: e.artist_uri.clone(),
        album: e.album.clone(),
        album_uri: e.album_uri.clone(),
        duration_ms: e.duration_ms,
        playable: true,
        image_url: e.image_url.clone(),
        ..TrackItem::default()
    }
}

/// Case- and diacritics-light match used by the filter and the palette.
fn matches(hay: &str, needle_lower: &str) -> bool {
    hay.to_lowercase().replace('ё', "е").contains(needle_lower)
}

fn norm(q: &str) -> String {
    q.trim().to_lowercase().replace('ё', "е")
}

impl UiState {
    fn track_code(&self, index: usize, t: &TrackItem) -> String {
        match self.page_kind {
            Some(CollectionKind::Album) if t.track_number > 0 && self.sort == 0 => {
                t.track_number.to_string()
            }
            _ => (index + 1).to_string(),
        }
    }

    /// Recomputes which rows are shown (filter + sort) and refills the model.
    fn rebuild_view(&mut self, w: &AppWindow) {
        let needle = norm(&self.filter);
        let mut view: Vec<usize> = (0..self.tracks.len())
            .filter(|&i| {
                let t = &self.tracks[i];
                needle.is_empty()
                    || matches(&t.title, &needle)
                    || matches(&t.artists, &needle)
                    || matches(&t.album, &needle)
            })
            .collect();
        let key = |i: &usize| {
            let t = &self.tracks[*i];
            match self.sort {
                1 => t.title.to_lowercase(),
                2 => t.artists.to_lowercase(),
                3 => t.album.to_lowercase(),
                _ => String::new(),
            }
        };
        match self.sort {
            1..=3 => view.sort_by_cached_key(key),
            4 => view.sort_by_key(|&i| self.tracks[i].duration_ms),
            _ => {}
        }
        let rows: Vec<TrackData> = view
            .iter()
            .enumerate()
            .map(|(n, &i)| {
                let t = &self.tracks[i];
                let code = if self.sort == 0 && needle.is_empty() {
                    self.track_code(i, t)
                } else {
                    (n + 1).to_string()
                };
                let mut row = track_data(code, t, &self.playing_uri);
                row.liked = self.favorites.contains(&t.uri);
                row
            })
            .collect();
        self.track_rows.set_vec(rows);
        w.set_page_shown(i32::try_from(view.len()).unwrap_or(i32::MAX));
        self.view = view;
    }

    fn view_is_plain(&self) -> bool {
        self.filter.is_empty() && self.sort == 0
    }

    pub fn page_filter(&mut self, w: &AppWindow, text: &str) {
        self.filter = text.to_owned();
        self.rebuild_view(w);
    }

    pub fn page_sort(&mut self, w: &AppWindow, sort: i32) {
        self.sort = sort;
        self.rebuild_view(w);
    }

    /// Navigates to a page; the library loads it and answers with events.
    /// Keeps the page on screen (and where it is scrolled to) for a later visit.
    fn remember_page(&mut self, w: &AppWindow) {
        let Some(cur) = self.current.as_ref() else {
            return;
        };
        let key = request_uri(cur);
        if smart::id_of(&key.1).is_some() {
            return; // rebuilt on every visit
        }
        let complete = !w.get_page_loading() && w.get_page_error().is_empty();
        if !complete || self.refresh.is_some() {
            // Half loaded: keep only the scroll position of an older copy.
            if let Some(c) = self.page_cache.iter_mut().find(|c| c.key == key) {
                c.scroll = w.get_coll_scroll();
            }
            return;
        }
        let page = CachedPage {
            key,
            header: self.shown_header.clone(),
            image_url: self.page_image_url.clone(),
            rgb: self.page_rgb,
            tracks: self.tracks.clone(),
            tiles: self.page_tiles.clone(),
            scroll: w.get_coll_scroll(),
        };
        self.push_cache(page);
    }

    fn push_cache(&mut self, page: CachedPage) {
        self.page_cache.retain(|c| c.key != page.key);
        self.page_cache.push(page);
        while self.page_cache.len() > PAGE_CACHE
            || (self.page_cache.len() > 1
                && self
                    .page_cache
                    .iter()
                    .map(|c| c.tracks.len())
                    .sum::<usize>()
                    > PAGE_CACHE_TRACKS)
        {
            self.page_cache.remove(0);
        }
    }

    /// Puts a cached copy of the page on screen; fresh data replaces it when it differs.
    fn restore_page(&mut self, w: &AppWindow, key: &(i32, String)) -> Vec<Effect> {
        let Some(pos) = self.page_cache.iter().position(|c| c.key == *key) else {
            w.set_coll_scroll(0.0);
            return Vec::new();
        };
        let c = self.page_cache.remove(pos);
        let mut fx = Vec::new();
        // The fresh copy gets the next page id; covers already asked go to it.
        self.page_id = self.min_page_id;
        if let Some(h) = &c.header {
            fx.extend(self.set_header(w, h));
        }
        self.shown_header = c.header;
        if let Some(url) = c.image_url.clone()
            && fx.is_empty()
        {
            fx.push(Effect::Cover {
                url,
                size: 400,
                target: CoverTarget::Page(self.page_id),
            });
        }
        self.page_image_url = c.image_url;
        if let Some(rgb) = c.rgb {
            Theme::get(w).set_page_accent(self.tint(rgb));
            self.page_rgb = Some(rgb);
        }
        self.tracks = c.tracks;
        self.rebuild_view(w);
        fx.extend(self.set_page_tiles(w, &c.tiles));
        self.page_tiles = c.tiles;
        self.finish_tracks(w);
        w.set_page_loading(false);
        w.set_coll_scroll(c.scroll);
        self.refresh = Some(Vec::new());
        fx
    }

    pub fn filter_artist_cards(&self, w: &AppWindow, text: &str) {
        let q = norm(text);
        if text.is_empty() {
            self.artist_matches.set_vec(Vec::new());
            return;
        }
        let model = if w.get_artist_tab() == 1 {
            &self.tile_rows
        } else {
            &self.artist_lists
        };
        let filtered = (0..model.row_count_())
            .filter_map(|i| model.row(i))
            .filter(|t| matches(&t.title, &q) || matches(&t.subtitle, &q))
            .collect();
        update_rows(&self.artist_matches, filtered);
    }

    fn set_page_tiles(&self, w: &AppWindow, tiles: &[Tile]) -> Vec<Effect> {
        if w.get_independent() {
            // Cards are requested only for rows actually displayed by the grid.
            for (kind, model) in [
                (CollectionKind::Album, &self.tile_rows),
                (CollectionKind::Playlist, &self.artist_lists),
            ] {
                let rows = tiles
                    .iter()
                    .filter(|t| t.kind == kind)
                    .enumerate()
                    .map(|(i, t)| {
                        model
                            .row(i)
                            .filter(|r| {
                                r.uri.as_str() == t.uri
                                    && r.artwork.as_str()
                                        == t.image_url.as_deref().unwrap_or_default()
                                    && r.title.as_str() == t.title
                                    && r.subtitle.as_str() == t.subtitle
                            })
                            .unwrap_or_else(|| tile_data(t))
                    })
                    .collect();
                update_rows(model, rows);
            }
            self.filter_artist_cards(w, &w.get_artist_filter());
            return Vec::new();
        }
        self.tile_rows
            .set_vec(tiles.iter().map(tile_data).collect::<Vec<_>>());
        tiles
            .iter()
            .filter_map(|t| {
                t.image_url.as_ref().map(|u| Effect::Cover {
                    url: u.clone(),
                    size: 240,
                    target: CoverTarget::Search(t.uri.clone()),
                })
            })
            .collect()
    }

    /// Labels of a page whose tracks are all in.
    fn finish_tracks(&self, w: &AppWindow) {
        let total: u64 = self.tracks.iter().map(|t| u64::from(t.duration_ms)).sum();
        w.set_page_length_label(format_duration(total).into());
        w.set_page_tracks_label(crate::ru::count_of(self.tracks.len(), crate::ru::TRACKS).into());
    }

    pub fn open(&mut self, w: &AppWindow, req: PageRequest, push_history: bool) -> Vec<Effect> {
        if w.get_page() == crate::Page::Search {
            self.search.remember(w);
        }
        let tab = if w.get_page() == crate::Page::Collection && self.current.as_ref() == Some(&req)
        {
            w.get_artist_tab()
        } else {
            0
        };
        if w.get_page() == crate::Page::Collection {
            self.remember_page(w);
        }
        if push_history {
            if w.get_page() == crate::Page::Collection {
                if let Some(cur) = self.current.take()
                    && cur != req
                {
                    self.history.push(HistoryPage {
                        request: cur,
                        tab: w.get_artist_tab(),
                        card_filter: w.get_artist_filter(),
                        card_scroll: w.get_artist_scroll(),
                        track_filter: self.filter.clone(),
                        sort: self.sort,
                    });
                }
            } else {
                self.history.clear();
                self.return_to = Some(w.get_page());
            }
        }
        self.current = Some(req.clone());
        self.growing_queue = None;
        self.min_page_id = self.page_id + 1;
        self.page_kind = None;
        self.tracks.clear();
        self.view.clear();
        self.page_tiles.clear();
        self.track_rows.set_vec(Vec::new());
        self.tile_rows.set_vec(Vec::new());
        self.artist_lists.set_vec(Vec::new());
        self.artist_matches.set_vec(Vec::new());
        w.set_artist_filter("".into());
        w.set_artist_tab(tab);
        w.set_artist_scroll(0.0);
        self.filter.clear();
        self.sort = 0;
        self.autoplay = false;
        self.page_image_url = None;
        self.refresh = None;
        self.shown_header = None;
        self.page_rgb = None;
        w.set_page_filter("".into());
        w.set_page_sort(0);
        w.set_page_shown(0);
        let (kind, uri) = request_uri(&req);
        self.page_uri.clone_from(&uri);
        w.set_page_pinned(self.pins.iter().any(|t| t.uri == uri));
        self.page_title.clear();
        w.set_active_uri(uri.into());
        w.set_page_kind(kind);
        w.set_page_title("".into());
        w.set_page_byline("".into());
        w.set_page_year_label("".into());
        w.set_page_tracks_label("".into());
        w.set_page_length_label("".into());
        w.set_page_has_image(false);
        w.set_page_error("".into());
        w.set_page_loading(true);
        Theme::get(w).set_page_accent(if kind == 0 {
            Color::from_rgb_u8(0x5B, 0x3C, 0xF0)
        } else {
            DEFAULT_PAGE_ACCENT
        });
        w.set_page(crate::Page::Collection);
        self.smart_fetch = None;
        w.set_page_smart(false);
        w.set_page_empty_hint("".into());
        if let Some(id) = smart::id_of(&self.page_uri).map(str::to_owned) {
            return self.open_smart(w, &id);
        }
        let mut fx = self.restore_page(w, &(kind, self.page_uri.clone()));
        fx.push(Effect::Open(req));
        fx
    }

    /// The play button on a tile or card: play that collection (opening it to load its tracks).
    pub fn play_collection(&mut self, w: &AppWindow, kind: i32, uri: String) -> Vec<Effect> {
        self.cancel_wave_start();
        let req = request_from(kind, uri.clone());
        let (_, page_uri) = request_uri(&req);
        if self.page_uri == page_uri && !self.tracks.is_empty() {
            return self.play_page(false);
        }
        let mut fx = self.open(w, req, true);
        if self.tracks.is_empty() {
            self.autoplay = true;
        } else {
            // Shown from memory: play right away.
            fx.extend(self.play_page(false));
            self.mark_context(w);
        }
        fx
    }

    /// The catalog assigns an ID on receiving each Open, even if the request
    /// is cancelled before a header arrives. Reserve it at dispatch time.
    pub fn page_requested(&mut self) {
        self.page_id = self.min_page_id;
    }

    pub fn back(&mut self, w: &AppWindow) -> Vec<Effect> {
        match self.history.pop() {
            Some(prev) => {
                let fx = self.open(w, prev.request, false);
                if w.get_independent() && w.get_page_kind() == 3 {
                    w.set_artist_tab(prev.tab);
                    w.set_artist_filter(prev.card_filter.clone());
                    self.filter_artist_cards(w, &prev.card_filter);
                    w.set_artist_scroll(prev.card_scroll);
                    self.sort = prev.sort;
                    self.filter = prev.track_filter;
                    w.set_page_sort(self.sort);
                    w.set_page_filter(self.filter.clone().into());
                    if !self.view_is_plain() {
                        self.rebuild_view(w);
                    }
                }
                fx
            }
            None => {
                self.remember_page(w);
                self.current = None;
                self.autoplay = false;
                w.set_page(self.return_to.take().unwrap_or(crate::Page::Library));
                Vec::new()
            }
        }
    }

    fn page_context(&self) -> Context {
        Context {
            uri: self.page_uri.clone(),
            kind: self.page_kind.map_or(1, kind_code),
            title: self.page_title.clone(),
            image_url: self.page_image_url.clone(),
        }
    }

    fn start_context(
        &mut self,
        tracks: &[TrackItem],
        start: Option<usize>,
        name: &str,
        shuffle: Option<bool>,
        ctx: Context,
    ) -> Vec<Effect> {
        let fx = context(tracks, start, name, shuffle);
        self.activate(fx, ctx)
    }

    fn activate(&mut self, fx: Vec<Effect>, ctx: Context) -> Vec<Effect> {
        if let Some(Effect::Player(PlayerCommand::PlayContext { items, .. })) = fx.first() {
            self.growing_queue = None;
            self.wave = None;
            self.context_items.clone_from(items);
            self.context = ctx;
            self.resume = None;
        }
        fx
    }

    /// Queue the displayed order without cloning the underlying library.
    fn play_shown(&mut self, index: Option<usize>, shuffle: Option<bool>) -> Vec<Effect> {
        let shown = self.view.iter().map(|&i| &self.tracks[i]);
        let fx = context(shown, index, &self.page_title, shuffle);
        let fx = self.activate(fx, self.page_context());
        if !fx.is_empty() && self.view_is_plain() && self.page_uri.starts_with("music:artist:") {
            self.growing_queue = Some(self.page_id);
        }
        fx
    }

    fn extend_artist_queue(&mut self, done: bool) -> Option<Effect> {
        if self.growing_queue != Some(self.page_id) || self.context.uri != self.page_uri {
            return None;
        }
        let n = self.context_items.len();
        if done {
            self.growing_queue = None;
        }
        if n == 0 || self.tracks.len() <= n || (!done && self.tracks.len() < n * 2) {
            return None;
        }
        let items: tonearm_player::QueueContext = self
            .tracks
            .iter()
            .filter(|t| t.playable)
            .map(queue_item)
            .collect();
        let previous = std::mem::replace(&mut self.context_items, items.clone());
        Some(Effect::Player(PlayerCommand::ExtendContext {
            previous,
            items,
        }))
    }

    pub fn play_row(&mut self, w: &AppWindow, index: usize) -> Vec<Effect> {
        let fx = self.play_shown(Some(index), None);
        self.mark_context(w);
        fx
    }

    pub fn play_page(&mut self, shuffle: bool) -> Vec<Effect> {
        self.play_shown(None, Some(shuffle))
    }

    pub fn mark_context(&self, w: &AppWindow) {
        w.set_context_uri(self.context.uri.clone().into());
    }

    pub fn item_at(&self, source: i32, index: usize) -> Option<TrackItem> {
        match source {
            1 => self.search.results.tracks.get(index).cloned(),
            2 => self.history_items.get(index).map(entry_track),
            3 => self.search.menu_item.clone(),
            _ => self.tracks.get(*self.view.get(index)?).cloned(),
        }
    }

    pub fn show_groups(&self, w: &AppWindow, page: i32) -> Vec<Effect> {
        const SIZE: usize = 20;
        let groups = match w.get_library_tab() {
            1 => &self.albums,
            2 => &self.artists,
            3 => &self.pins,
            _ => {
                self.library_rows.set_vec(Vec::new());
                return Vec::new();
            }
        };
        let pages = groups.len().div_ceil(SIZE);
        let page = (page.max(0) as usize).min(pages.saturating_sub(1));
        w.set_library_page(page as i32);
        w.set_library_pages(pages as i32);
        let shown = &groups[page * SIZE..((page + 1) * SIZE).min(groups.len())];
        self.library_rows
            .set_vec(shown.iter().map(tile_data).collect::<Vec<_>>());
        shown
            .iter()
            .filter_map(|tile| {
                Some(Effect::Cover {
                    url: tile.image_url.clone()?,
                    size: 240,
                    target: CoverTarget::Search(tile.uri.clone()),
                })
            })
            .collect()
    }

    pub fn pin(&self, uri: &str) -> Option<tonearm_core::catalog::Action> {
        use tonearm_core::catalog::Action;
        if let Some(tile) = self.pins.iter().find(|t| t.uri == uri) {
            return Some(Action::Pin(tile.clone(), false));
        }
        let r = &self.search.results;
        let tile = r
            .artists
            .iter()
            .chain(&r.albums)
            .chain(&r.playlists)
            .chain(&self.page_tiles)
            .find(|t| t.uri == uri)
            .cloned()
            .or_else(|| {
                let header = self.shown_header.as_ref().filter(|h| h.uri == uri)?;
                Some(Tile {
                    uri: header.uri.clone(),
                    kind: header.kind,
                    title: header.title.clone(),
                    subtitle: header.byline.clone(),
                    image_url: header.image_url.clone(),
                })
            })?;
        Some(Action::Pin(tile, true))
    }

    pub fn options(&mut self, source: i32, index: usize) -> crate::RowOptions {
        let item = self.item_at(source, index);
        if source == 1 {
            self.search.menu_item.clone_from(&item);
        }
        item.map(|t| crate::RowOptions {
            liked: self.favorites.contains(&t.uri),
            artist: t.artist_uri.is_some(),
            album: t.album_uri.is_some(),
        })
        .unwrap_or_default()
    }

    pub fn clear_collection_cache(&mut self) {
        self.page_cache.retain(|p| !p.key.1.starts_with("mix:"));
        self.invalidate_files();
    }

    pub fn server_refreshed(&mut self, w: &AppWindow) -> Vec<Effect> {
        let mut fx = Vec::new();
        self.page_cache.retain(|p| !p.key.1.starts_with("nav:"));
        if w.get_page() == crate::Page::Search {
            return self.reset_search(w);
        }
        // A Navidrome page can have opened from the previous snapshot
        // during a refresh. Replace its rows without losing scroll or filters.
        if w.get_navidrome()
            && w.get_page() == crate::Page::Collection
            && let Some(req) = self.current.clone()
            && self.page_uri.starts_with("nav:")
            && !self.page_uri.starts_with("nav:playlist:")
        {
            self.min_page_id = self.page_id + 1;
            let replace =
                !self.tracks.is_empty() || (!w.get_page_loading() && w.get_page_error().is_empty());
            self.refresh = replace.then(Vec::new);
            w.set_page_error("".into());
            w.set_page_loading(!replace);
            fx.push(Effect::Open(req));
        }

        fx
    }

    pub fn invalidate_files(&mut self) {
        self.page_cache.retain(|p| {
            !p.key.1.starts_with("local:") && !p.key.1.starts_with("nav:") && p.key.1 != "liked"
        });
    }

    pub fn set_favorites(&mut self, w: &AppWindow, uris: Vec<String>) {
        let favorites: std::collections::HashSet<_> = uris.into_iter().collect();
        w.set_track_liked(favorites.contains(&self.playing_uri));
        if self.favorites == favorites {
            return;
        }
        let refresh = |rows: &VecModel<TrackData>, i: usize, t: &TrackItem| {
            let liked = favorites.contains(&t.uri);
            if self.favorites.contains(&t.uri) != liked
                && let Some(mut row) = rows.row(i)
            {
                row.liked = liked;
                rows.set_row(i, row);
            }
        };
        for (i, t) in self.search.results.tracks.iter().enumerate() {
            refresh(&self.search.tracks, i, t);
        }
        for (n, &i) in self.view.iter().enumerate() {
            refresh(&self.track_rows, n, &self.tracks[i]);
        }
        self.favorites = favorites;
    }

    fn favorite(item: TrackItem, saved: bool) -> Vec<Effect> {
        vec![Effect::Library(LibraryCommand::Catalog(
            tonearm_core::catalog::Action::Favorite(Box::new(item), saved),
        ))]
    }

    pub fn favorite_current(&self) -> Vec<Effect> {
        let t = &self.playing;
        if t.uri.is_empty() {
            return Vec::new();
        }
        let item = self
            .tracks
            .iter()
            .chain(&self.search.results.tracks)
            .find(|i| i.uri == t.uri)
            .cloned()
            .unwrap_or_else(|| TrackItem {
                uri: t.uri.clone(),
                title: t.title.clone(),
                artists: t.artists.clone(),
                album: t.album.clone(),
                artist_uri: self.playing_artist.clone(),
                album_uri: self.playing_album.clone(),
                duration_ms: t.duration_ms,
                image_url: t.cover_url.clone(),
                playable: true,
                ..Default::default()
            });
        Self::favorite(item, !self.favorites.contains(&t.uri))
    }

    /// Right-click menu: 0 add to queue, 1 go to artist, 2 go to album, 3 like, 4 radio,
    /// 5 play next.
    pub fn row_action(
        &mut self,
        w: &AppWindow,
        source: i32,
        index: usize,
        action: i32,
    ) -> Vec<Effect> {
        let Some(t) = self.item_at(source, index) else {
            return Vec::new();
        };
        match action {
            0 if t.playable => vec![Effect::Player(PlayerCommand::Enqueue(queue_item(&t)))],
            5 if t.playable => vec![Effect::Player(PlayerCommand::PlayNext(queue_item(&t)))],
            1 => t
                .artist_uri
                .map(|u| self.open(w, PageRequest::Artist(u), true))
                .unwrap_or_default(),
            2 => t
                .album_uri
                .map(|u| self.open(w, PageRequest::Album(u), true))
                .unwrap_or_default(),
            // On the «Любимые» page the same item removes the track.
            3 => {
                let saved = !self.favorites.contains(&t.uri);
                Self::favorite(t, saved)
            }
            4 => self.radio(w, &t.uri, &t.title),
            6 => {
                w.set_mix_title(t.title.clone().into());
                self.pending_item = Some(t);
                w.set_mix_dialog(2);
                Vec::new()
            }
            7 if self.page_uri.starts_with("mix:") => {
                vec![Effect::Library(LibraryCommand::Catalog(
                    tonearm_core::catalog::Action::Playlist(tonearm_core::catalog::Edit::Remove {
                        uri: self.page_uri.clone(),
                        track: t.uri,
                    }),
                ))]
            }

            _ => Vec::new(),
        }
    }

    fn radio(&mut self, w: &AppWindow, uri: &str, title: &str) -> Vec<Effect> {
        self.cancel_wave_start();
        if !w.get_independent() && !uri.starts_with("spotify:track:") {
            return Vec::new();
        }
        w.set_notice(format!("Собираем радио по «{title}»…").into());
        w.set_notice_is_error(false);
        vec![Effect::Library(LibraryCommand::Radio {
            uri: uri.to_owned(),
            title: title.to_owned(),
        })]
    }

    pub fn radio_current(&mut self, w: &AppWindow) -> Vec<Effect> {
        let (uri, title) = (self.playing.uri.clone(), self.playing.title.clone());
        self.radio(w, &uri, &title)
    }

    /// Plays from the history list (`index >= 0`) or the week's top tracks (`-1 - n`).
    pub fn history_play(&mut self, index: i32) -> Vec<Effect> {
        let (items, start, name) = if index >= 0 {
            (&self.history_items, index, "Недавно слушали")
        } else {
            (&self.top_items, -1 - index, "Топ недели")
        };
        let tracks: Vec<TrackItem> = items.iter().map(entry_track).collect();
        let start = usize::try_from(start).ok();
        self.start_context(&tracks, start, name, None, Context::default())
    }

    pub fn queue_move(from: i32, to: i32) -> Vec<Effect> {
        match (usize::try_from(from), usize::try_from(to)) {
            (Ok(from), Ok(to)) if from != to => {
                vec![Effect::Player(PlayerCommand::MoveInQueue { from, to })]
            }
            _ => Vec::new(),
        }
    }

    pub fn on_queue(&mut self, w: &AppWindow, q: &QueueSnapshot) {
        let rows: Vec<QueueRow> = q
            .upcoming
            .iter()
            .enumerate()
            .map(|(i, item)| QueueRow {
                code: format!("{}", i + 1).into(),
                title: if item.title.is_empty() {
                    item.uri.clone().into()
                } else {
                    item.title.clone().into()
                },
                artist: item.artists.clone().into(),
                manual: i < q.manual,
            })
            .collect();
        // Updated in place: a new model would drop a drag in progress and scroll to the top.
        sync_rows(&self.queue_rows, rows);
        w.set_queue_items(ModelRc::from(self.queue_rows.clone()));
        w.set_queue_context(q.context_name.clone().into());
        w.set_shuffle_on(q.shuffle);
        w.set_repeat_mode(match q.repeat {
            tonearm_player::RepeatMode::Off => 0,
            tonearm_player::RepeatMode::All => 1,
            tonearm_player::RepeatMode::One => 2,
        });
        if q.context_name != self.context_name && q.context_name != self.context.title {
            // A context we did not start (a link, Connect hand-back): no page to return to.
            self.context = Context {
                title: q.context_name.clone(),
                ..Context::default()
            };
            self.mark_context(w);
        }
        self.mark_context(w);
        self.context_name.clone_from(&q.context_name);
        self.queue = q.clone();
    }

    /// URIs to continue on another device: the current track, then what is queued here.
    pub fn handoff(&self) -> (Vec<String>, Option<u32>) {
        if self.playing_uri.is_empty() {
            return (Vec::new(), None);
        }
        let uris = std::iter::once(self.playing_uri.clone())
            .chain(self.queue.upcoming.iter().map(|q| q.uri.clone()))
            .collect();
        (uris, None)
    }

    pub fn on_devices(&mut self, w: &AppWindow, mut list: Vec<tonearm_core::connect::Device>) {
        // Our own Soloist is "this computer", not a remote device.
        list.retain(|d| d.name != tonearm_player::soloist::DEVICE_NAME);
        let rows: Vec<crate::DeviceRow> = list
            .iter()
            .map(|d| crate::DeviceRow {
                id: d.id.clone().into(),
                name: d.name.clone().into(),
                kind: d.kind.clone().into(),
                active: d.is_active,
            })
            .collect();
        w.set_devices(ModelRc::from(Rc::new(VecModel::from(rows))));
        self.devices = list;
    }

    pub fn device_name(&self, id: &str) -> String {
        self.devices
            .iter()
            .find(|d| d.id == id)
            .map_or_else(|| "устройство".into(), |d| d.name.clone())
    }

    fn set_playlists(&mut self, lists: Vec<PlaylistSummary>) -> Vec<Effect> {
        let old: Vec<PlaylistEntry> = (0..self.playlist_rows.row_count_())
            .filter_map(|i| self.playlist_rows.row(i))
            .collect();
        let mut fx = Vec::new();
        let rows: Vec<PlaylistEntry> = lists
            .iter()
            .map(|p| {
                let prev = old.iter().find(|o| o.uri.as_str() == p.uri && o.has_image);
                let same_cover = self
                    .playlists
                    .iter()
                    .any(|q| q.uri == p.uri && q.image_url == p.image_url);
                if (prev.is_none() || !same_cover)
                    && let Some(u) = &p.image_url
                {
                    fx.push(Effect::Cover {
                        url: u.clone(),
                        size: 96,
                        target: CoverTarget::Playlist(p.uri.clone()),
                    });
                }
                PlaylistEntry {
                    uri: p.uri.clone().into(),
                    name: p.name.clone().into(),
                    count: i32::try_from(p.track_count).unwrap_or(i32::MAX),
                    owner: String::new().into(),
                    image: prev
                        .filter(|_| same_cover)
                        .map(|o| o.image.clone())
                        .unwrap_or_default(),
                    has_image: prev.is_some() && same_cover,
                }
            })
            .collect();
        sync_rows(&self.playlist_rows, rows);
        self.playlists = lists;
        fx
    }

    pub fn on_library(&mut self, w: &AppWindow, ev: LibraryEvent) -> Vec<Effect> {
        let ev = match self.smart_liked(w, ev) {
            Ok(fx) => return fx,
            Err(ev) => *ev,
        };
        let mut fx = Vec::new();
        match ev {
            LibraryEvent::Pins(pins) => {
                self.pins = pins;
                w.set_pin_count(self.pins.len() as i32);
                w.set_search_pinned(
                    self.search
                        .best
                        .as_ref()
                        .is_some_and(|b| self.pins.iter().any(|t| t.uri == b.uri)),
                );
                w.set_page_pinned(self.pins.iter().any(|t| t.uri == self.page_uri));
                if w.get_library_tab() == 3 {
                    if self.pins.is_empty() {
                        w.set_library_tab(0);
                    }
                    fx.extend(self.show_groups(w, w.get_library_page()));
                }
            }
            LibraryEvent::LocalCollections { albums, artists } => {
                self.albums = albums;
                self.artists = artists;
                if w.get_library_tab() != 3 && self.albums.is_empty() && self.artists.is_empty() {
                    w.set_library_tab(0);
                }
                fx.extend(self.show_groups(w, 0));
            }
            LibraryEvent::SourcePlaylists(lists) => {
                w.set_source_playlists(ModelRc::new(VecModel::from(
                    lists
                        .into_iter()
                        .map(|p| PlaylistEntry {
                            uri: p.uri.into(),
                            name: p.name.into(),
                            count: p.track_count as i32,
                            ..Default::default()
                        })
                        .collect::<Vec<_>>(),
                )));
            }
            LibraryEvent::Playlists(lists) => {
                fx.extend(self.set_playlists(lists));
                if self.home.is_empty() && w.get_independent() && !w.get_navidrome() {
                    fx.extend(self.set_home(w, self.playlist_tiles()));
                }
                fx.extend(self.refresh_recent(w));
            }
            LibraryEvent::LikedCount(n) => w.set_liked_count(i32::try_from(n).unwrap_or(i32::MAX)),
            LibraryEvent::Home(tiles) if w.get_navidrome() || !tiles.is_empty() => {
                fx.extend(self.set_home(w, tiles))
            }
            LibraryEvent::Home(_) => {}
            LibraryEvent::PageHeader { page_id, header }
                if page_id >= self.min_page_id
                    && (!w.get_independent()
                        || (header.uri == self.page_uri
                            && w.get_page() == crate::Page::Collection)) =>
            {
                self.page_id = page_id;
                if self.shown_header.as_ref() != Some(&header)
                    || (w.get_navidrome() && !w.get_page_has_image() && header.image_url.is_some())
                {
                    fx.extend(self.set_header(w, &header));
                    self.shown_header = Some(header);
                }
            }
            LibraryEvent::PageImage { page_id, url }
                if page_id == self.page_id
                    && page_id >= self.min_page_id
                    && self.page_image_url.as_ref() != Some(&url) =>
            {
                self.page_image_url = Some(url.clone());
                fx.push(Effect::Cover {
                    url,
                    size: 400,
                    target: CoverTarget::Page(page_id),
                });
            }
            LibraryEvent::PageTracks {
                page_id,
                tracks,
                done,
            } if page_id == self.page_id
                && page_id >= self.min_page_id
                && self.refresh.is_some() =>
            {
                let fresh = self.refresh.get_or_insert_default();
                fresh.extend(tracks);
                if done {
                    let fresh = self.refresh.take().unwrap_or_default();
                    if fresh != self.tracks {
                        self.tracks = fresh;
                        self.rebuild_view(w);
                        self.finish_tracks(w);
                    }
                }
            }
            LibraryEvent::PageTracks {
                page_id,
                tracks,
                done,
            } if page_id == self.page_id && page_id >= self.min_page_id => {
                let start = self.tracks.len();
                self.tracks.extend(tracks);
                if self.view_is_plain() {
                    // One model change per batch. A directory can contain tens of
                    // thousands of tracks, only a handful of which are visible.
                    self.track_rows.extend((start..self.tracks.len()).map(|i| {
                        let t = &self.tracks[i];
                        let mut row = track_data(self.track_code(i, t), t, &self.playing_uri);
                        row.liked = self.favorites.contains(&t.uri);
                        row
                    }));
                    self.view.extend(start..self.tracks.len());
                    w.set_page_shown(i32::try_from(self.view.len()).unwrap_or(i32::MAX));
                } else {
                    self.rebuild_view(w);
                }
                if done {
                    w.set_page_loading(false);
                    self.finish_tracks(w);
                } else if w.get_independent() {
                    w.set_page_tracks_label(
                        crate::ru::count_of(self.tracks.len(), crate::ru::TRACKS).into(),
                    );
                }
                if (done || (w.get_independent() && !self.tracks.is_empty()))
                    && std::mem::take(&mut self.autoplay)
                {
                    fx.extend(self.play_page(false));
                    self.mark_context(w);
                }
                fx.extend(self.extend_artist_queue(done));
            }
            LibraryEvent::PageTiles { page_id, tiles }
                if page_id == self.page_id && page_id >= self.min_page_id =>
            {
                if tiles != self.page_tiles {
                    fx.extend(self.set_page_tiles(w, &tiles));
                    self.page_tiles = tiles;
                }
                if !w.get_independent() {
                    w.set_page_loading(false);
                }
            }
            LibraryEvent::PageError { page_id, .. }
                if page_id >= self.min_page_id && self.refresh.is_some() =>
            {
                // The copy from memory stays; it is only not refreshed.
                self.refresh = None;
            }
            LibraryEvent::PageError { page_id, message } if page_id >= self.min_page_id => {
                w.set_page_loading(false);
                w.set_page_error(message.into());
                self.autoplay = false;
            }
            LibraryEvent::Everywhere(page)
                if w.get_search_source() == 3 && page.id == self.search.generation =>
            {
                use tonearm_core::catalog::everywhere::Progress;
                let sources = [
                    ("Мои файлы", page.files),
                    ("YouTube Music", page.music),
                    ("Audius", page.audius),
                ];
                let pending = sources.iter().any(|(_, p)| *p == Progress::Pending);
                let failed = sources.iter().any(|(_, p)| *p == Progress::Failed);
                let info = sources
                    .iter()
                    .map(|(name, p)| match p {
                        Progress::Pending => format!("{name}…"),
                        Progress::Done => format!("{name} ✓"),
                        Progress::Failed => format!("{name} ×"),
                        Progress::Disabled => format!("{name} без yt-dlp или FFmpeg"),
                    })
                    .collect::<Vec<_>>()
                    .join("   ·   ");
                w.set_source_progress(info.into());
                w.set_retry_sources(failed && !pending && !page.results.is_empty());
                let empty = page.results.is_empty();
                fx.extend(self.on_search(w, None, 0, page.results));
                if pending {
                    w.set_search_hint("Ищем…".into());
                    if empty {
                        w.set_search_status("Ищем…".into());
                    }
                } else if empty && failed {
                    w.set_search_status("Нет совпадений в доступных источниках".into());
                    w.set_search_status_error(true);
                }
            }
            LibraryEvent::MusicSearch { query, result }
                if w.get_search_source() == 2 && query == self.search.query =>
            {
                match result {
                    Ok(results) => fx.extend(self.on_search(w, None, 0, results)),
                    Err(message) => {
                        w.set_search_hint("".into());
                        w.set_search_status(message.into());
                        w.set_search_status_error(true);
                    }
                }
            }
            LibraryEvent::LocalSearch {
                query,
                kind,
                offset,
                results,
            } if w.get_search_source() == 1 && query == self.search.query => {
                fx.extend(self.on_search(w, kind, offset, results))
            }
            LibraryEvent::Search {
                query,
                kind,
                offset,
                results,
            } if w.get_search_source() == 0 && query == self.search.query => {
                fx.extend(self.on_search(w, kind, offset, results))
            }
            LibraryEvent::SearchError { query, message }
                if w.get_search_source() == 0 && query == self.search.query =>
            {
                self.search.loading_more = false;
                w.set_search_loading_more(false);
                w.set_search_hint("".into());
                if self.search.results.is_empty() {
                    w.set_search_status(message.into());
                    w.set_search_status_error(true);
                } else {
                    w.set_notice(message.into());
                    w.set_notice_is_error(true);
                }
            }
            LibraryEvent::Saved { uri, saved } => {
                let n = w.get_liked_count();
                w.set_liked_count(if saved {
                    n.saturating_add(1)
                } else {
                    (n - 1).max(0)
                });
                self.page_cache.retain(|p| p.key.1 != "liked");
                if saved
                    && self.current == Some(PageRequest::Liked)
                    && w.get_page() == crate::Page::Collection
                {
                    self.current = None;
                    fx.extend(self.open(w, PageRequest::Liked, false));
                }
                if !saved
                    && self.current == Some(PageRequest::Liked)
                    && let Some(i) = self.tracks.iter().position(|t| t.uri == uri)
                {
                    self.tracks.remove(i);
                    self.rebuild_view(w);
                    self.finish_tracks(w);
                }
                w.set_notice(
                    if saved {
                        "Добавлено в «Любимые»"
                    } else {
                        "Убрано из «Любимых»"
                    }
                    .into(),
                );
                w.set_notice_is_error(false);
            }
            LibraryEvent::TrackMeta(item) if item.uri == self.playing_uri => {
                fx.extend(self.on_track_meta(w, &item, false));
            }
            LibraryEvent::PlaySelection(tracks) => {
                let name = "Открытые файлы";
                fx.extend(self.start_context(
                    &tracks,
                    Some(0),
                    name,
                    Some(false),
                    Context {
                        title: name.into(),
                        ..Default::default()
                    },
                ));
                self.mark_context(w);
                if tracks.len() > 1 {
                    w.set_queue_open(true);
                }
            }
            LibraryEvent::Wave { id, refill, tracks } => {
                fx.extend(self.wave_ready(w, id, refill, tracks));
            }
            LibraryEvent::Radio { title, tracks } => {
                w.set_notice(format!("Радио по «{title}»").into());
                w.set_notice_is_error(false);
                let ctx = Context {
                    title: format!("Радио: {title}"),
                    ..Context::default()
                };
                let name = ctx.title.clone();
                // The seed comes first; if it is the track playing now, it goes on from where
                // it is instead of starting over. Shuffle stays as the user set it.
                let seed_playing = tracks.first().is_some_and(|t| t.uri == self.playing_uri);
                let at = u32::try_from(w.get_position_ms()).unwrap_or(0);
                let mut start = self.start_context(&tracks, Some(0), &name, None, ctx);
                if seed_playing {
                    for e in &mut start {
                        if let Effect::Player(PlayerCommand::PlayContext { position_ms, .. }) = e {
                            *position_ms = at;
                        }
                    }
                }
                fx.extend(start);
                self.mark_context(w);
            }
            LibraryEvent::Lyrics { uri, lyrics } if uri == self.playing_uri => {
                self.lyrics_offset = self
                    .lyrics_offsets
                    .get_or_insert_with(crate::lyrics_offsets::load)
                    .get(&uri)
                    .copied()
                    .unwrap_or(0);
                w.set_lyrics_offset_label(crate::lyrics_offsets::label(self.lyrics_offset).into());
                self.lyrics_uri = uri;
                match lyrics {
                    Some(l) if l.instrumental => {
                        w.set_lyrics(ModelRc::default());
                        w.set_lyrics_status("Инструментальный трек, без слов".into());
                        w.set_lyrics_provider(l.provider.into());
                    }
                    Some(l) => {
                        w.set_lyrics(ModelRc::from(Rc::new(VecModel::from(lyric_rows(&l.lines)))));
                        w.set_lyrics_line(-1);
                        w.set_lyrics_word(-1);
                        self.lyrics = if l.synced {
                            l.lines.clone()
                        } else {
                            Vec::new()
                        };
                        w.set_lyrics_synced(l.synced);
                        w.set_lyrics_word_synced(l.word_synced);
                        let timed_words = self
                            .lyrics
                            .iter()
                            .any(|x| x.words.iter().any(|wd| wd.text != "•"));
                        let how = if !l.synced {
                            " · без синхронизации"
                        } else if l.word_synced {
                            " · по словам"
                        } else if timed_words {
                            " · слова по темпу песни"
                        } else {
                            ""
                        };
                        w.set_lyrics_provider(format!("{}{how}", l.provider).into());
                        w.set_lyrics_status("".into());
                    }
                    None => {
                        // Asked again when the overlay is reopened: maybe the network is back.
                        self.lyrics_uri.clear();
                        self.lyrics_asked.clear();
                        w.set_lyrics(ModelRc::default());
                        w.set_lyrics_status("Для этого трека текста нет".into());
                        w.set_lyrics_provider("".into());
                    }
                }
            }
            LibraryEvent::PlaylistChanged {
                uri,
                message,
                deleted,
            } => {
                self.page_cache.retain(|p| p.key.1 != uri);
                w.set_notice(message.into());
                w.set_notice_is_error(false);
                if w.get_page() == crate::Page::Collection
                    && self.page_kind == Some(CollectionKind::Artist)
                    && let Some(req) = self.current.clone()
                {
                    fx.extend(self.open(w, req, false));
                }
                if deleted {
                    self.history.retain(|p| request_uri(&p.request).1 != uri);
                    if self.page_uri == uri {
                        self.current = None;
                        self.page_uri.clear();
                        w.set_active_uri("".into());
                        w.set_page(crate::Page::Library);
                    }
                } else if w.get_page() == crate::Page::Collection && self.page_uri == uri {
                    self.current = None;
                    fx.extend(self.open(w, PageRequest::Playlist(uri), false));
                }
            }
            LibraryEvent::Error(m) => {
                w.set_notice(m.into());
                w.set_notice_is_error(true);
            }
            _ => {} // stale page events
        }
        fx
    }

    fn playlist_tiles(&self) -> Vec<Tile> {
        self.playlists
            .iter()
            .take(12)
            .map(|p| Tile {
                uri: p.uri.clone(),
                kind: CollectionKind::Playlist,
                title: p.name.clone(),
                subtitle: crate::ru::count(u64::from(p.track_count), crate::ru::TRACKS),
                image_url: p.image_url.clone(),
            })
            .collect()
    }

    fn set_home(&mut self, _w: &AppWindow, tiles: Vec<Tile>) -> Vec<Effect> {
        // Owners of internal playlists come as user ids: show the track count instead.
        let tiles: Vec<Tile> = tiles
            .into_iter()
            .map(|mut t| {
                if t.kind == CollectionKind::Playlist
                    && let Some(p) = self.playlists.iter().find(|p| p.uri == t.uri)
                {
                    t.subtitle = crate::ru::count(u64::from(p.track_count), crate::ru::TRACKS);
                }
                t
            })
            .collect();
        let old: Vec<TileData> = (0..self.home_rows.row_count_())
            .filter_map(|i| self.home_rows.row(i))
            .collect();
        let mut fx = Vec::new();
        let rows: Vec<TileData> = tiles
            .iter()
            .map(|t| {
                let same = self
                    .home
                    .iter()
                    .any(|h| h.uri == t.uri && h.image_url == t.image_url);
                if let Some(o) = old.iter().find(|o| o.uri.as_str() == t.uri && o.has_image)
                    && same
                {
                    let mut row = tile_data(t);
                    row.image = o.image.clone();
                    row.has_image = true;
                    return row;
                }
                if let Some(u) = &t.image_url {
                    fx.push(Effect::Cover {
                        url: u.clone(),
                        size: 320,
                        target: CoverTarget::Home(t.uri.clone()),
                    });
                }
                tile_data(t)
            })
            .collect();
        update_rows(&self.home_rows, rows);
        self.home = tiles;
        fx
    }

    /// "Недавно слушали" on the home page, from the local history.
    fn refresh_recent(&mut self, w: &AppWindow) -> Vec<Effect> {
        w.set_has_wave_history(self.store.entries.iter().any(|e| {
            e.uri.starts_with("audius:track:")
                || (w.get_music_available() && e.uri.starts_with("music:track:"))
        }));
        let contexts = self.store.recent_contexts(RECENT_TILES);
        let mut fx = Vec::new();
        let rows: Vec<TileData> = contexts
            .iter()
            .map(|c| {
                // Prefer the sidebar's current cover (playlists change covers).
                let url = self
                    .playlists
                    .iter()
                    .find(|p| p.uri == c.uri)
                    .and_then(|p| p.image_url.clone())
                    .or_else(|| c.image_url.clone());
                if let Some(u) = &url {
                    fx.push(Effect::Cover {
                        url: u.clone(),
                        size: 320,
                        target: CoverTarget::Recent(c.uri.clone()),
                    });
                }
                TileData {
                    uri: c.uri.clone().into(),
                    artwork: url.unwrap_or_default().into(),
                    kind: c.kind,
                    title: c.title.clone().into(),
                    subtitle: match c.kind {
                        0 => "Ваши любимые треки",
                        2 => "Альбом",
                        3 => "Исполнитель",
                        _ => "Плейлист",
                    }
                    .into(),
                    image: Image::default(),
                    has_image: false,
                }
            })
            .collect();
        self.recent_rows.set_vec(rows);
        fx
    }

    fn set_header(&mut self, w: &AppWindow, h: &PageHeader) -> Vec<Effect> {
        self.page_kind = Some(h.kind);
        self.page_title = h.title.clone();
        self.byline_uri = h.byline_uri.clone();
        self.page_image_url = h.image_url.clone();
        w.set_page_kind(kind_code(h.kind));
        w.set_page_title(h.title.clone().into());
        // Internal playlist owners come as user ids; long random ids read as noise.
        let byline =
            if !w.get_independent() && h.kind == CollectionKind::Playlist && h.byline.len() > 20 {
                String::new()
            } else {
                h.byline.clone()
            };
        w.set_page_byline(byline.into());
        w.set_page_year_label(h.year.map(|y| y.to_string()).unwrap_or_default().into());
        if let Some(n) = h.total_tracks {
            w.set_page_tracks_label(crate::ru::count(u64::from(n), crate::ru::TRACKS).into());
        }
        h.image_url
            .as_ref()
            .map(|u| {
                vec![Effect::Cover {
                    url: u.clone(),
                    size: 400,
                    target: CoverTarget::Page(self.page_id),
                }]
            })
            .unwrap_or_default()
    }

    /// A cover colour made to read on the theme: covers give light tints, light themes need
    /// darker ones.
    fn tint(&self, [r, g, b]: [u8; 3]) -> Color {
        let c = Color::from_rgb_u8(r, g, b);
        if self.theme_light { c.darker(0.45) } else { c }
    }

    /// Reads the built-in and user themes, lists them and applies `id`.
    pub fn load_themes(&mut self, w: &AppWindow, id: &str) {
        let catalog = themes::Catalog::load(themes::dir().as_deref());
        let cards: Vec<ThemeCard> = catalog
            .themes
            .iter()
            .map(|t| ThemeCard {
                id: t.id.clone().into(),
                name: t.name.clone().into(),
                bg: rgba(t.colors.get("bg")),
                surface: rgba(t.colors.get("surface-2")),
                text: rgba(t.colors.get("text-1")),
                muted: rgba(t.colors.get("text-3")),
                accent: rgba(t.colors.get("accent")),
                custom: t.is_custom(),
            })
            .collect();
        w.set_themes(ModelRc::from(Rc::new(VecModel::from(cards))));
        w.set_theme_errors(catalog.errors.join("; ").into());
        let theme = catalog.get(id).clone();
        w.set_theme_id(theme.id.clone().into());
        self.theme_mtime = themes::modified(&theme.id);
        self.apply_theme(w, &theme);
        self.themes = Some(catalog);
    }

    /// A theme was picked on the settings page.
    pub fn pick_theme(&mut self, w: &AppWindow, id: &str) {
        let Some(theme) = self.themes.as_ref().map(|c| c.get(id).clone()) else {
            return;
        };
        w.set_theme_id(theme.id.clone().into());
        self.theme_mtime = themes::modified(&theme.id);
        self.apply_theme(w, &theme);
    }

    /// "Создать из текущей": a copy in the themes folder, picked right away.
    pub fn new_theme(&mut self, w: &AppWindow) {
        let id = w.get_theme_id().to_string();
        let Some(current) = self.themes.as_ref().map(|c| c.get(&id).clone()) else {
            return;
        };
        match themes::save_copy(&current) {
            Ok(new_id) => {
                self.load_themes(w, &new_id);
                w.set_notice("Тема сохранена в папке тем: откройте файл и меняйте цвета".into());
                w.set_notice_is_error(false);
            }
            Err(e) => {
                w.set_notice(format!("Не удалось создать тему: {e}").into());
                w.set_notice_is_error(true);
            }
        }
    }

    /// Called every second: re-reads the active custom theme when its file changed.
    pub fn watch_theme(&mut self, w: &AppWindow) {
        self.theme_check += 1;
        if self.theme_check < 2 {
            return;
        }
        self.theme_check = 0;
        let id = w.get_theme_id().to_string();
        if !id.starts_with("file:") {
            return;
        }
        let now = themes::modified(&id);
        if now != self.theme_mtime {
            self.load_themes(w, &id);
        }
    }

    /// Puts the theme's colours on the window.
    pub fn apply_theme(&mut self, w: &AppWindow, t: &themes::ThemeDef) {
        let th = Theme::get(w);
        let c = |k: &str| rgba(t.colors.get(k));
        th.set_bg(c("bg"));
        th.set_sidebar(c("sidebar"));
        th.set_surface(c("surface"));
        th.set_surface_2(c("surface-2"));
        th.set_hover(c("hover"));
        th.set_pressed(c("pressed"));
        th.set_selected(c("selected"));
        th.set_line(c("line"));
        th.set_line_2(c("line-2"));
        th.set_text_1(c("text-1"));
        th.set_muted(c("text-2"));
        th.set_subtle(c("text-3"));
        th.set_danger(c("danger"));
        th.set_on_accent(c("on-accent"));
        th.set_light(t.light);
        self.theme_light = t.light;
        self.theme_accent = (!t.accent_from_cover).then(|| c("accent"));
        let accent = match (self.theme_accent, self.cover_rgb) {
            (Some(fixed), _) => fixed,
            (None, Some(rgb)) => self.tint(rgb),
            (None, None) => c("accent"),
        };
        th.set_accent(accent);
    }

    pub fn on_cover(&mut self, w: &AppWindow, target: &CoverTarget, cover: &Artwork) {
        let img = || cover.image.clone();
        let set_tiles = |model: &VecModel<TileData>, uri: &str| {
            for i in 0..model.row_count_() {
                if let Some(mut row) = model.row(i)
                    && row.uri.as_str() == uri
                    && row.artwork.as_str() == cover.url
                {
                    row.image = img();
                    row.has_image = true;
                    model.set_row(i, row);
                }
            }
        };
        let set_tracks = |model: &VecModel<TrackData>, uris: &[&str], uri: &str| {
            for (i, u) in uris.iter().enumerate() {
                if *u == uri
                    && let Some(mut row) = model.row(i)
                {
                    row.image = img();
                    row.has_image = true;
                    model.set_row(i, row);
                }
            }
        };
        match target {
            CoverTarget::Home(uri) => set_tiles(&self.home_rows, uri),
            CoverTarget::Recent(uri) => set_tiles(&self.recent_rows, uri),
            CoverTarget::Playlist(uri) => {
                for i in 0..self.playlist_rows.row_count_() {
                    if let Some(mut row) = self.playlist_rows.row(i)
                        && row.uri.as_str() == uri
                    {
                        row.image = img();
                        row.has_image = true;
                        self.playlist_rows.set_row(i, row);
                    }
                }
            }
            CoverTarget::Thumbnail(index) => {
                if let Some(mut row) = self.track_rows.row(*index)
                    && row.artwork.as_str() == cover.url
                    && !row.has_image
                {
                    row.has_image = true;
                    row.image = img();
                    self.track_rows.set_row(*index, row);
                }
            }
            CoverTarget::Page(id)
                if *id == self.page_id && self.page_image_url.as_deref() == Some(&cover.url) =>
            {
                w.set_page_image(img());
                w.set_page_has_image(true);
                self.page_rgb = Some(cover.accent);
                Theme::get(w).set_page_accent(self.tint(cover.accent));
            }
            CoverTarget::Search(uri) => {
                for model in [
                    &self.search.albums,
                    &self.search.artists,
                    &self.search.playlists,
                    &self.tile_rows,
                    &self.artist_lists,
                    &self.artist_matches,
                    &self.library_rows,
                ] {
                    set_tiles(model, uri);
                }
                let mut best = w.get_search_best();
                if best.uri.as_str() == uri && best.artwork.as_str() == cover.url {
                    best.image = img();
                    best.has_image = true;
                    w.set_search_best(best);
                }
            }
            CoverTarget::SearchTrack(i) => {
                if let Some(mut row) = self.search.tracks.row(*i)
                    && row.artwork.as_str() == cover.url
                    && !row.has_image
                {
                    row.image = img();
                    row.has_image = true;
                    self.search.tracks.set_row(*i, row);
                }
            }
            CoverTarget::History(url) => {
                let urls: Vec<&str> = self
                    .history_items
                    .iter()
                    .map(|t| t.image_url.as_deref().unwrap_or(""))
                    .collect();
                set_tracks(&self.history_rows, &urls, url);
                for i in 0..self.stat_track_rows.row_count_() {
                    if self.top_items.get(i).and_then(|e| e.image_url.as_deref()) == Some(url)
                        && let Some(mut row) = self.stat_track_rows.row(i)
                    {
                        row.image = img();
                        row.has_image = true;
                        self.stat_track_rows.set_row(i, row);
                    }
                }
            }
            CoverTarget::Wrapped(url) => self.wrapped_cover(url, &img()),
            CoverTarget::Sleeve(original)
                if w.get_track_has_image()
                    && w.get_track_art_url().as_str() == original
                    && self.playing.cover_url.as_ref() == Some(original)
                    && cover.image.size().width > w.get_track_image().size().width =>
            {
                // A late response may only upgrade the matching sleeve. Keep
                // the existing backdrop and accent, so playback never flashes.
                w.set_track_image(img());
            }
            CoverTarget::Deck(uri) if *uri == self.playing_uri => {
                w.set_track_art_url(cover.url.clone().into());
                w.set_track_image(img());
                w.set_track_backdrop(cover.backdrop.clone().unwrap_or_default());
                w.set_track_has_image(true);
                self.cover_rgb = Some(cover.accent);
                if self.theme_accent.is_none() {
                    Theme::get(w).set_accent(self.tint(cover.accent));
                }
            }
            _ => {}
        }
    }

    /// Fills what the player left out (Soloist often reports only the title) from the lists
    /// we showed, the queue and the history.
    fn fill_known(&self, track: &mut TrackInfo) {
        if let Some(t) = self
            .tracks
            .iter()
            .chain(&self.search.results.tracks)
            .find(|t| t.uri == track.uri)
        {
            merge_track(track, t);
            return;
        }
        if let Some(q) = self.context_items.iter().find(|q| q.uri == track.uri) {
            fill(&mut track.title, &q.title);
            fill(&mut track.artists, &q.artists);
            fill(&mut track.album, &q.album);
            if track.cover_url.is_none() {
                track.cover_url.clone_from(&q.cover_url);
            }
            if track.duration_ms == 0 {
                track.duration_ms = q.duration_ms;
            }
        }
        if let Some(e) = self.store.entries.iter().rev().find(|e| e.uri == track.uri) {
            fill(&mut track.title, &e.title);
            fill(&mut track.artists, &e.artists);
            fill(&mut track.album, &e.album);
            if track.duration_ms == 0 {
                track.duration_ms = e.duration_ms;
            }
            if track.cover_url.is_none() {
                track.cover_url.clone_from(&e.image_url);
            }
        }
    }

    /// Details of the playing track arrived from the metadata service.
    /// Album and first artist of a track from the lists we showed or the history.
    fn known_links(&self, uri: &str) -> (Option<String>, Option<String>) {
        if let Some(t) = self
            .tracks
            .iter()
            .chain(&self.search.results.tracks)
            .find(|t| t.uri == uri)
        {
            return (t.album_uri.clone(), t.artist_uri.clone());
        }
        if let Some(t) = self.context_items.iter().find(|t| t.uri == uri)
            && (t.album_uri.is_some() || t.artist_uri.is_some())
        {
            return (t.album_uri.clone(), t.artist_uri.clone());
        }
        let artist = self
            .store
            .entries
            .iter()
            .rev()
            .find(|e| e.uri == uri)
            .and_then(|e| e.artist_uri.clone());
        (None, artist)
    }

    /// A click on the title (album) or the artist in the player bar.
    pub fn open_playing(&mut self, w: &AppWindow, artist: bool) -> Vec<Effect> {
        let target = if artist
            || (w.get_independent()
                && self.playing_album.is_none()
                && self.playing_artist.is_some())
        {
            self.playing_artist.clone().map(PageRequest::Artist)
        } else {
            self.playing_album.clone().map(PageRequest::Album)
        };
        match target {
            Some(req) => self.open(w, req, true),
            None if self.playing_uri.starts_with("spotify:track:")
                || (w.get_independent() && !self.playing_uri.is_empty()) =>
            {
                self.open_when_known = Some(artist);
                if self.meta_pending {
                    Vec::new()
                } else {
                    self.meta_pending = true;
                    vec![Effect::Library(LibraryCommand::TrackMeta(
                        self.playing_uri.clone(),
                    ))]
                }
            }
            None => Vec::new(),
        }
    }

    /// The playing track's cover did not load: ask the metadata service for the album's, once.
    pub fn deck_cover_failed(&mut self, _w: &AppWindow, uri: &str, url: &str) -> Vec<Effect> {
        if uri != self.playing_uri || self.playing.cover_url.as_deref() != Some(url) {
            return Vec::new();
        }
        self.playing.cover_url = None;
        if self.deck_retried || self.meta_pending || !uri.starts_with("spotify:track:") {
            return Vec::new();
        }
        self.deck_retried = true;
        self.meta_pending = true;
        vec![Effect::Library(LibraryCommand::TrackMeta(uri.to_owned()))]
    }

    /// `still_pending`: a fuller report is expected (lyrics wait for it unless the track is
    /// complete now).
    fn on_track_meta(
        &mut self,
        w: &AppWindow,
        item: &TrackItem,
        still_pending: bool,
    ) -> Vec<Effect> {
        let mut fx = Vec::new();
        let had_cover = self.playing.cover_url.is_some();
        merge_track(&mut self.playing, item);
        if self.playing_album.is_none() {
            self.playing_album.clone_from(&item.album_uri);
        }
        if self.playing_artist.is_none() {
            self.playing_artist.clone_from(&item.artist_uri);
        }
        if let Some(artist) = self.open_when_known.take() {
            let known = if artist {
                &self.playing_artist
            } else {
                &self.playing_album
            };
            if known.is_some() || (w.get_independent() && self.playing_artist.is_some()) {
                fx.extend(self.open_playing(w, artist));
            }
        }
        let t = &self.playing;
        w.set_track_title(t.title.clone().into());
        w.set_track_artists(t.artists.clone().into());
        w.set_duration_ms(i32::try_from(t.duration_ms).unwrap_or(i32::MAX));
        if self.context.title.is_empty() {
            w.set_track_context(t.album.clone().into());
        }
        if !had_cover && let Some(u) = t.cover_url.clone() {
            fx.push(Effect::Cover {
                url: u,
                size: DECK_SIDE,
                target: CoverTarget::Deck(t.uri.clone()),
            });
        }
        let t = &self.playing;
        let complete = t.duration_ms > 0 && !t.artists.is_empty() && t.cover_url.is_some();
        self.meta_pending = still_pending && !complete;
        // Fetched ahead, so the lyrics are there the moment they are opened.
        fx.extend(self.lyrics_opened(w));
        fx.extend(self.now_playing());
        fx
    }

    /// The player starts a track from the top. For the track already in the deck (repeat-one,
    /// played again) that is a new listen: the previous one goes to the history and Last.fm, and
    /// the count starts over. Another track is handled by [`UiState::on_track`].
    pub fn on_started(&mut self, w: &AppWindow, uri: &str) -> Vec<Effect> {
        if uri.is_empty() || uri != self.playing_uri {
            return Vec::new();
        }
        let mut fx = self.finish_listen(w);
        self.listened_ms = 0;
        self.started_at = history::now();
        self.np_sent.clear(); // Last.fm "now playing" again for the new listen
        fx.extend(self.now_playing());
        fx
    }

    pub fn on_track(&mut self, w: &AppWindow, track: &TrackInfo) -> Vec<Effect> {
        // The same track again with more details (Soloist fills them in later): merge, keep
        // the listening time and the lyrics.
        if !track.uri.is_empty() && track.uri == self.playing_uri {
            let item = TrackItem {
                uri: track.uri.clone(),
                title: track.title.clone(),
                artists: track.artists.clone(),
                album: track.album.clone(),
                duration_ms: track.duration_ms,
                image_url: track.cover_url.clone(),
                ..TrackItem::default()
            };
            // A metadata request may still be on its way; it is harmless when it lands.
            let pending = self.meta_pending;
            let fx = self.on_track_meta(w, &item, pending);
            return fx;
        }
        let mut fx = self.finish_listen(w);
        self.deck_retried = false;
        self.open_when_known = None;
        let mut track = track.clone();
        self.fill_known(&mut track);
        let track = &track;
        (self.playing_album, self.playing_artist) = self.known_links(&track.uri);
        w.set_track_liked(self.favorites.contains(&track.uri));
        self.meta_pending = (w.get_independent() && self.playing_artist.is_none())
            || track.uri.starts_with("spotify:track:")
                && (track.duration_ms == 0
                    || track.artists.is_empty()
                    || track.cover_url.is_none()
                    || self.playing_album.is_none()
                    || self.playing_artist.is_none());
        let previous = std::mem::replace(&mut self.playing_uri, track.uri.clone());
        self.playing = track.clone();
        self.listened_ms = 0;
        self.started_at = history::now();
        self.resume = None;
        w.set_resume_pending(false);
        // Re-mark only rows whose state changes.
        for (n, &i) in self.view.iter().enumerate() {
            let t = &self.tracks[i];
            if (t.uri == previous || t.uri == track.uri)
                && let Some(mut row) = self.track_rows.row(n)
            {
                row.state = row_state(t, &self.playing_uri);
                self.track_rows.set_row(n, row);
            }
        }
        for (i, t) in self.search.results.tracks.iter().enumerate() {
            if (t.uri == previous || t.uri == track.uri)
                && let Some(mut row) = self.search.tracks.row(i)
            {
                row.state = row_state(t, &self.playing_uri);
                self.search.tracks.set_row(i, row);
            }
        }
        w.set_track_title(track.title.clone().into());
        w.set_track_artists(track.artists.clone().into());
        w.set_duration_ms(i32::try_from(track.duration_ms).unwrap_or(i32::MAX));
        w.set_track_context(
            if self.context.title.is_empty() {
                track.album.clone()
            } else {
                self.context.title.clone()
            }
            .into(),
        );
        w.set_track_has_image(false);
        if let Some(u) = track.cover_url.clone() {
            fx.push(Effect::Cover {
                url: u,
                size: DECK_SIDE,
                target: CoverTarget::Deck(track.uri.clone()),
            });
        }
        if self.meta_pending {
            fx.push(Effect::Library(LibraryCommand::TrackMeta(
                track.uri.clone(),
            )));
        }
        // Lyrics: reload for the new track if the panel is open, otherwise when it opens.
        self.lyrics_uri.clear();
        self.lyrics_asked.clear();
        self.lyrics.clear();
        w.set_lyrics(ModelRc::default());
        w.set_lyrics_line(-1);
        // Fetched ahead, so the lyrics are there the moment they are opened.
        fx.extend(self.lyrics_opened(w));
        fx.push(self.save_resume(0));
        fx.extend(self.now_playing());
        fx
    }

    /// Records the track that just ended in the history if it played long enough.
    fn finish_listen(&mut self, w: &AppWindow) -> Vec<Effect> {
        if self.playing.uri.is_empty() || self.listened_ms < history::COUNT_AFTER_MS {
            return Vec::new();
        }
        let t = &self.playing;
        let known = self
            .tracks
            .iter()
            .chain(&self.search.results.tracks)
            .find(|x| x.uri == t.uri);
        let entry = Entry {
            uri: t.uri.clone(),
            title: t.title.clone(),
            artists: t.artists.clone(),
            artist_uri: known
                .and_then(|k| k.artist_uri.clone())
                .or_else(|| self.playing_artist.clone()),
            album: t.album.clone(),
            album_uri: known
                .and_then(|k| k.album_uri.clone())
                .or_else(|| self.playing_album.clone()),
            image_url: t.cover_url.clone(),
            duration_ms: t.duration_ms,
            listened_ms: self.listened_ms,
            at: self.started_at,
            context: self.context.clone(),
        };
        let mut fx = insights::scrobble(&entry);
        fx.push(Effect::LogPlay(Box::new(entry.clone())));
        self.store.add(entry);
        self.listened_ms = 0;
        fx.extend(self.refresh_recent(w));
        fx
    }

    /// Called by the 1 s clock while the local player plays.
    pub fn tick(&mut self, w: &AppWindow, playing: bool) -> Vec<Effect> {
        let mut fx = Vec::new();
        if playing && !self.playing_uri.is_empty() {
            self.listened_ms = self.listened_ms.saturating_add(1000);
            self.since_save += 1;
            if self.since_save >= 15 {
                let pos = u32::try_from(w.get_position_ms()).unwrap_or(0);
                self.since_save = 0;
                if let Some(r) = &mut self.store.resume {
                    r.position_ms = pos;
                    fx.push(Effect::SaveResume(Box::new(r.clone())));
                }
            }
        }
        fx
    }

    /// The player reported (or the user set) a position.
    pub fn position_changed(&mut self, w: &AppWindow) {
        let pos = u32::try_from(w.get_position_ms()).unwrap_or(0);
        self.pos_anchor = (pos, Some(std::time::Instant::now()));
    }

    /// Lights the current lyrics line and word. Returns when the next one is due, `None` when
    /// nothing will change by itself (closed, paused, unsynced): the screen is redrawn only when
    /// a word or a line changes, never on a frame clock.
    pub fn lyrics_step(&mut self, w: &AppWindow) -> Option<std::time::Duration> {
        if self.lyrics.is_empty() || !w.get_lyrics_open() {
            return None;
        }
        let playing = w.get_play_view() == PlayView::Playing;
        let (base, at) = self.pos_anchor;
        let elapsed = at.filter(|_| playing).map_or(0, |t| {
            u32::try_from(t.elapsed().as_millis()).unwrap_or(u32::MAX)
        });
        // A little early: reading lags behind hearing. Then the user's fix for this track.
        let pos = base.saturating_add(elapsed).saturating_add(LYRICS_LEAD_MS);
        let pos = pos.saturating_add_signed(-self.lyrics_offset);
        let (line, word, next) = lyrics_at(&self.lyrics, pos);
        let to_i32 = |v: Option<usize>| v.and_then(|i| i32::try_from(i).ok()).unwrap_or(-1);
        if w.get_lyrics_line() != to_i32(line) {
            w.set_lyrics_line(to_i32(line));
        }
        if w.get_lyrics_word() != to_i32(word) {
            w.set_lyrics_word(to_i32(word));
        }
        let next = next?;
        playing.then(|| std::time::Duration::from_millis(u64::from(next - pos).clamp(15, 2000) + 5))
    }

    pub fn lyrics_opened(&mut self, w: &AppWindow) -> Vec<Effect> {
        if self.playing.uri.is_empty() {
            w.set_lyrics_status("Сначала включите трек".into());
            return Vec::new();
        }
        if self.lyrics_uri == self.playing.uri {
            return Vec::new();
        }
        w.set_lyrics_status("Загружаем текст…".into());
        if self.meta_pending {
            // Asked again once the artist and length are known: LRCLIB matches on them.
            return Vec::new();
        }
        if self.lyrics_asked == self.playing.uri {
            return Vec::new();
        }
        self.lyrics_asked.clone_from(&self.playing.uri);
        w.set_lyrics_provider("".into());
        vec![Effect::Library(LibraryCommand::Lyrics {
            uri: self.playing.uri.clone(),
            title: self.playing.title.clone(),
            artist: self.playing.artists.clone(),
            duration_ms: self.playing.duration_ms,
            words: w.get_lyrics_mode() == 1,
        })]
    }

    /// "Строки" / "Слова" switched: the lyrics are fetched again for the new mode.
    /// "−0,5 с / +0,5 с" in the lyrics header (`delta = 0`: back to the source's timing).
    pub fn lyrics_shift(&mut self, w: &AppWindow, delta: i32) {
        if self.lyrics_uri.is_empty() {
            return;
        }
        let target = if delta == 0 {
            0
        } else {
            self.lyrics_offset.saturating_add(delta)
        };
        let map = self
            .lyrics_offsets
            .get_or_insert_with(crate::lyrics_offsets::load);
        self.lyrics_offset = crate::lyrics_offsets::set(map, &self.lyrics_uri, target);
        w.set_lyrics_offset_label(crate::lyrics_offsets::label(self.lyrics_offset).into());
    }

    /// A click on a line seeks to where it is sung, with this track's fix applied.
    #[must_use]
    pub fn lyrics_seek_ms(&self, line_start: i32) -> Option<u32> {
        if line_start < 0 {
            return None; // a line without a time
        }
        let at = i64::from(line_start) + i64::from(self.lyrics_offset);
        Some(u32::try_from(at.max(0)).unwrap_or(0))
    }

    pub fn lyrics_mode_changed(&mut self, w: &AppWindow) -> Vec<Effect> {
        self.lyrics_uri.clear();
        self.lyrics_asked.clear();
        self.lyrics.clear();
        w.set_lyrics(ModelRc::default());
        w.set_lyrics_line(-1);
        w.set_lyrics_word(-1);
        self.lyrics_opened(w)
    }

    /// Snapshot for "continue where you left off"; written off the UI thread.
    fn save_resume(&mut self, position_ms: u32) -> Effect {
        self.since_save = 0;
        let t = &self.playing;
        let items = self.context_items.clone();
        let start = self
            .queue
            .wave
            .as_ref()
            .filter(|cursor| self.wave.is_some_and(|session| session.id == cursor.id))
            .map(|cursor| cursor.index)
            .filter(|&i| items.get(i).is_some_and(|q| q.uri == t.uri))
            .or_else(|| items.iter().position(|q| q.uri == t.uri))
            .unwrap_or(0);
        if !t.uri.is_empty() {
            self.store.resume = Some(Resume {
                wave: self
                    .wave
                    .filter(|session| session.active)
                    .map(|session| session.discover),
                uri: t.uri.clone(),
                title: t.title.clone(),
                artists: t.artists.clone(),
                album: t.album.clone(),
                cover_url: t.cover_url.clone(),
                duration_ms: t.duration_ms,
                position_ms,
                items,
                start,
                context: self.context.clone(),
            });
        }
        Effect::Save(Box::new(Store {
            entries: self.store.entries.clone(),
            resume: self.store.resume.clone(),
        }))
    }

    /// Final save on exit, with the exact position.
    pub fn save_now(&mut self, w: &AppWindow) -> Option<Store> {
        let pos = u32::try_from(w.get_position_ms()).unwrap_or(0);
        if self.resume.is_some() {
            // Nothing played this session: keep last session's state as it was.
            return Some(std::mem::take(&mut self.store));
        }
        for fx in self.finish_listen(w) {
            match fx {
                Effect::LogPlay(e) => {
                    if let Some(log) = history::PlayLog::open() {
                        let _ = log.append(&e);
                    }
                }
                // The Last.fm task is stopping: queue it on disk, it goes out next start.
                Effect::LastFm(tonearm_core::lastfm::LastFmCommand::Scrobble(s))
                    if self.lastfm_on =>
                {
                    tonearm_core::lastfm::Queue::load(tonearm_core::lastfm::queue_path()).push(s);
                }
                _ => {}
            }
        }
        match self.save_resume(pos) {
            Effect::Save(s) => Some(*s),
            _ => None,
        }
    }

    /// Shows last session's track paused (after login); play continues it.
    pub fn show_resume(&mut self, w: &AppWindow) -> Vec<Effect> {
        let Some(r) = self.store.resume.clone() else {
            return Vec::new();
        };
        if r.uri.is_empty() || !self.playing_uri.is_empty() {
            return Vec::new();
        }
        w.set_track_title(r.title.clone().into());
        w.set_track_artists(r.artists.clone().into());
        w.set_duration_ms(i32::try_from(r.duration_ms).unwrap_or(i32::MAX));
        w.set_position_ms(i32::try_from(r.position_ms).unwrap_or(0));
        w.set_play_view(PlayView::Paused);
        w.set_resume_pending(true);
        if let Some(discover) = r.wave {
            w.set_discover_more(discover);
        }
        self.context = r.context.clone();
        self.mark_context(w);
        self.playing = TrackInfo {
            uri: r.uri.clone(),
            title: r.title.clone(),
            artists: r.artists.clone(),
            album: r.album.clone(),
            duration_ms: r.duration_ms,
            cover_url: r.cover_url.clone(),
        };
        self.playing_uri = r.uri.clone();
        w.set_track_liked(self.favorites.contains(&r.uri));
        let fx = r
            .cover_url
            .clone()
            .map(|u| Effect::Cover {
                url: u,
                size: DECK_SIDE,
                target: CoverTarget::Deck(r.uri.clone()),
            })
            .into_iter()
            .collect();
        self.resume = Some(r);
        fx
    }

    /// Play pressed while last session's track is shown: start its queue there, then jump to
    /// the saved position. `None` = nothing to resume, toggle as usual.
    pub fn take_resume(&mut self) -> Option<Vec<Effect>> {
        let r = self.resume.take()?;
        let mut items = r.items;
        let mut start = r.start;
        if !items.get(start).is_some_and(|q| q.uri == r.uri) {
            if let Some(i) = items.iter().position(|q| q.uri == r.uri) {
                start = i;
            } else {
                items = vec![QueueItem {
                    uri: r.uri.clone(),
                    title: r.title.clone(),
                    artists: r.artists.clone(),
                    album: r.album.clone(),
                    duration_ms: r.duration_ms,
                    cover_url: r.cover_url.clone(),
                    ..Default::default()
                }]
                .into();
                start = 0;
            }
        }
        if items[start].cover_url.is_none() && r.cover_url.is_some() {
            std::sync::Arc::make_mut(&mut items)[start].cover_url = r.cover_url;
        }
        self.context_items.clone_from(&items);
        self.wave = r.wave.map(|discover| {
            self.wave_seq = self.wave_seq.wrapping_add(1);
            wave::Session::active(self.wave_seq, discover)
        });
        self.playing_uri.clear();
        // One command: the track starts at the saved position, not first from its beginning.
        Some(vec![Effect::Player(PlayerCommand::PlayContext {
            wave: self.wave.map(|session| session.id),
            items,
            start,
            name: r.context.title.clone(),
            shuffle: None,
            position_ms: r.position_ms,
        })])
    }

    pub fn stats_opened(&mut self, w: &AppWindow) -> Vec<Effect> {
        let st = self.store.stats(history::now());
        w.set_stats_minutes(st.minutes.to_string().into());
        w.set_stats_plays(st.plays.to_string().into());
        w.set_stats_artists_count(st.artists.to_string().into());
        let mut fx = Vec::new();
        let max_t = st.top_tracks.first().map_or(1, |t| t.1.max(1));
        #[allow(clippy::cast_precision_loss)]
        let rows: Vec<StatRow> = st
            .top_tracks
            .iter()
            .map(|(e, n, _)| StatRow {
                title: e.title.clone().into(),
                subtitle: e.artists.clone().into(),
                value: plays_label(*n).into(),
                share: *n as f32 / max_t as f32,
                uri: e.uri.clone().into(),
                image: Image::default(),
                has_image: false,
            })
            .collect();
        self.stat_track_rows.set_vec(rows);
        self.top_items = st.top_tracks.iter().map(|t| t.0.clone()).collect();
        let max_a = st.top_artists.first().map_or(1, |a| a.2.max(1));
        #[allow(clippy::cast_precision_loss)]
        let artists: Vec<StatRow> = st
            .top_artists
            .iter()
            .map(|(name, uri, n, min)| StatRow {
                title: name.clone().into(),
                subtitle: format!("{min} мин").into(),
                value: plays_label(*n).into(),
                share: *n as f32 / max_a as f32,
                uri: uri.clone().unwrap_or_default().into(),
                image: Image::default(),
                has_image: false,
            })
            .collect();
        w.set_stats_artists(ModelRc::from(Rc::new(VecModel::from(artists))));
        self.history_items = self.store.recent_tracks(HISTORY_ROWS);
        let rows: Vec<TrackData> = self
            .history_items
            .iter()
            .enumerate()
            .map(|(i, e)| track_data((i + 1).to_string(), &entry_track(e), &self.playing_uri))
            .collect();
        self.history_rows.set_vec(rows);
        let mut urls: Vec<String> = self
            .history_items
            .iter()
            .chain(&self.top_items)
            .filter_map(|e| e.image_url.clone())
            .collect();
        urls.sort();
        urls.dedup();
        fx.extend(urls.into_iter().map(|u| Effect::Cover {
            url: u.clone(),
            size: 96,
            target: CoverTarget::History(u),
        }));
        fx
    }

    /// Sample listening history for the UI preview.
    #[cfg(debug_assertions)]
    pub fn preview_history(&mut self, w: &AppWindow) -> Vec<Effect> {
        let now = history::now();
        let tracks = [
            (
                "Огни над рекой",
                "Северный Ветер",
                "p0",
                "Ночные маршруты",
                9,
            ),
            ("Тёплый асфальт", "Лиса Мороз", "p1", "Утренний кофе", 7),
            ("Half Light", "Kite Harbor", "p2", "Фокус без слов", 6),
            ("Шум прибоя", "Тихий Порт", "p3", "Дорога на север", 4),
            ("Северное сияние", "Мира Лес", "p0", "Ночные маршруты", 3),
            ("Signal Lost", "Neon Fjord", "p2", "Фокус без слов", 2),
        ];
        let mut at = now - 6 * 24 * 3600;
        for round in 0..9 {
            for (i, (t, a, ctx, title, n)) in tracks.iter().enumerate() {
                if round < *n {
                    at += 1800;
                    self.store.add(Entry {
                        uri: format!("spotify:track:h{i}"),
                        title: (*t).into(),
                        artists: (*a).into(),
                        album: (*title).into(),
                        image_url: Some(format!("preview:{a}")),
                        duration_ms: 200_000,
                        listened_ms: 190_000,
                        at,
                        context: Context {
                            uri: format!("spotify:playlist:{}", &ctx[1..]),
                            kind: 1,
                            title: (*title).into(),
                            image_url: Some(format!("preview:{ctx}")),
                        },
                        ..Entry::default()
                    });
                }
            }
        }
        self.refresh_recent(w)
    }

    // ───── quick jump palette ─────

    pub fn palette_edited(&mut self, w: &AppWindow, text: &str) {
        let q = norm(text);
        let mut rows: Vec<PaletteRow> = Vec::new();
        let mut actions: Vec<PaletteAction> = Vec::new();
        let mut push = |row: PaletteRow, a: PaletteAction| {
            rows.push(row);
            actions.push(a);
        };
        let row = |kind: i32, icon: &str, title: &str, subtitle: &str| PaletteRow {
            kind,
            icon: icon.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            uri: "".into(),
        };
        let pages = [
            ("home", "Главная", crate::Page::Home),
            ("search", "Поиск", crate::Page::Search),
            ("library", "Медиатека", crate::Page::Library),
            ("stats", "Статистика", crate::Page::Stats),
            ("sparkle", "Итоги года", crate::Page::Wrapped),
            ("settings", "Настройки", crate::Page::Settings),
        ];
        let has_track = !self.playing.uri.is_empty();
        let commands: Vec<(&str, String, PaletteAction)> = [
            has_track.then(|| {
                (
                    "radio",
                    format!("Радио по треку «{}»", self.playing.title),
                    PaletteAction::Radio,
                )
            }),
            has_track.then(|| ("lyrics", "Текст песни".to_owned(), PaletteAction::Lyrics)),
            has_track.then(|| {
                let title = if w.get_listening() {
                    "Свернуть плеер"
                } else {
                    "Развернуть плеер"
                };
                ("expand", title.to_owned(), PaletteAction::Listening)
            }),
            Some((
                "drop",
                if w.get_liquid_glass() {
                    "Отключить Liquid Glass"
                } else {
                    "Включить Liquid Glass"
                }
                .to_owned(),
                PaletteAction::Glass,
            )),
            Some((
                "mini",
                if w.get_mini_open() {
                    "Закрыть мини-плеер"
                } else {
                    "Мини-плеер"
                }
                .to_owned(),
                PaletteAction::Mini,
            )),
            (!self.tracks.is_empty() && w.get_page() == crate::Page::Collection).then(|| {
                (
                    "shuffle",
                    format!("Перемешать «{}»", self.page_title),
                    PaletteAction::Shuffle,
                )
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        if q.is_empty() {
            // Recent pages first, then the main pages and commands.
            for c in self.store.recent_contexts(4) {
                let icon = if c.kind == 0 { "heart-fill" } else { "library" };
                push(
                    row(if c.kind == 0 { 5 } else { 1 }, icon, &c.title, "Недавно"),
                    PaletteAction::Open(request_from(c.kind, c.uri.clone())),
                );
            }
            for (icon, title, page) in pages {
                push(row(0, icon, title, "Страница"), PaletteAction::Page(page));
            }
            for (icon, title, a) in commands {
                push(row(6, icon, &title, "Команда"), a);
            }
        } else {
            if matches("любимые треки liked", &q) {
                push(
                    row(5, "heart-fill", "Любимые треки", "Плейлист"),
                    PaletteAction::Open(PageRequest::Liked),
                );
            }
            for r in &self.smart_rules {
                if matches(&r.name, &q) {
                    push(
                        row(1, "sparkle", &r.name, "Умный плейлист"),
                        PaletteAction::Open(PageRequest::Playlist(smart::uri(&r.id))),
                    );
                }
            }
            for p in &self.playlists {
                if matches(&p.name, &q) {
                    push(
                        row(
                            1,
                            "library",
                            &p.name,
                            &format!(
                                "Плейлист · {}",
                                crate::ru::count(u64::from(p.track_count), crate::ru::TRACKS)
                            ),
                        ),
                        PaletteAction::Open(PageRequest::Playlist(p.uri.clone())),
                    );
                }
            }
            for c in self.store.recent_contexts(30) {
                if c.kind == 2 && matches(&c.title, &q) {
                    push(
                        row(2, "library", &c.title, "Альбом"),
                        PaletteAction::Open(PageRequest::Album(c.uri.clone())),
                    );
                }
            }
            for (icon, title, page) in pages {
                if matches(title, &q) {
                    push(row(0, icon, title, "Страница"), PaletteAction::Page(page));
                }
            }
            for (icon, title, a) in commands {
                if matches(&title, &q)
                    || (matches!(a, PaletteAction::Glass)
                        && matches("стекло оформление классический", &q))
                {
                    push(row(6, icon, &title, "Команда"), a);
                }
            }
            push(
                row(
                    4,
                    "search",
                    &format!("Искать «{}»", text.trim()),
                    if !w.get_independent() {
                        "Поиск по Spotify"
                    } else if w.get_navidrome() {
                        "Поиск в Navidrome"
                    } else if w.get_search_source() == 1 {
                        "Мои файлы"
                    } else if w.get_search_source() == 2 {
                        "Поиск в YouTube Music"
                    } else {
                        "Поиск на Audius"
                    },
                ),
                PaletteAction::Search(text.trim().to_owned()),
            );
        }
        rows.truncate(9);
        actions.truncate(9);
        w.set_palette_items(ModelRc::from(Rc::new(VecModel::from(rows))));
        self.palette = actions;
    }

    pub fn palette_activate(&mut self, w: &AppWindow, index: usize) -> Vec<Effect> {
        let Some(action) = self.palette.get(index).cloned() else {
            return Vec::new();
        };
        if matches!(
            action,
            PaletteAction::Page(_) | PaletteAction::Open(_) | PaletteAction::Search(_)
        ) {
            // The page can already be selected underneath the artwork.
            w.set_listening(false);
            w.set_lyrics_open(false);
        }
        match action {
            PaletteAction::Page(p) => {
                w.set_page(p);
                Vec::new()
            }
            PaletteAction::Open(req) => self.open(w, req, true),
            PaletteAction::Search(q) => {
                w.set_page(crate::Page::Search);
                w.set_search_query(q.clone().into());
                self.search_edited(w, &q)
            }
            PaletteAction::Radio => self.radio_current(w),
            PaletteAction::Lyrics => {
                w.set_lyrics_open(true);
                self.lyrics_opened(w)
            }
            PaletteAction::Shuffle => self.play_page(true),
            PaletteAction::Mini | PaletteAction::Glass | PaletteAction::Listening => {
                // Window callbacks can borrow the UI state. Release it first.
                let weak = w.as_weak();
                slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                    if let Some(w) = weak.upgrade() {
                        match action {
                            PaletteAction::Glass => w.invoke_select_style(!w.get_liquid_glass()),
                            PaletteAction::Listening => w.invoke_show_listening(),
                            _ => w.invoke_toggle_mini(),
                        }
                    }
                });
                Vec::new()
            }
        }
    }
}

fn plays_label(n: usize) -> String {
    crate::ru::count_of(n, crate::ru::TIMES)
}

fn queue_item(t: &TrackItem) -> QueueItem {
    QueueItem {
        uri: t.uri.clone(),
        title: t.title.clone(),
        artists: t.artists.clone(),
        album: t.album.clone(),
        album_uri: t.album_uri.clone(),
        artist_uri: t.artist_uri.clone(),
        duration_ms: t.duration_ms,
        cover_url: t.image_url.clone(),
    }
}

/// Playable tracks as a queue context starting at row `start` (first playable if `None`).
fn context<'a>(
    tracks: impl IntoIterator<Item = &'a TrackItem>,
    start: Option<usize>,
    name: &str,
    shuffle: Option<bool>,
) -> Vec<Effect> {
    let tracks = tracks.into_iter();
    let mut selected = None;
    let mut items = Vec::with_capacity(tracks.size_hint().0);
    for (i, t) in tracks.enumerate() {
        if !t.playable {
            continue;
        }
        if start == Some(i) {
            selected = Some(items.len());
        }
        items.push(queue_item(t));
    }
    if items.is_empty() || (start.is_some() && selected.is_none()) {
        return Vec::new();
    }
    let start = selected.unwrap_or(0);
    let items = items.into();
    vec![Effect::Player(PlayerCommand::PlayContext {
        wave: None,
        items,
        start,
        name: name.to_owned(),
        shuffle,
        position_ms: 0,
    })]
}

fn provider(uri: &str) -> &'static str {
    if uri.starts_with("spotify:") {
        "Spotify"
    } else if uri.starts_with("import:") {
        "Импорт"
    } else if uri.starts_with("nav:") {
        "Navidrome"
    } else if uri.starts_with("music:") {
        "YouTube Music"
    } else if uri.starts_with("audius:") {
        "Audius"
    } else {
        "Мои файлы"
    }
}

fn search_row(index: usize, t: &TrackItem, playing: &str) -> TrackData {
    track_data((index + 1).to_string(), t, playing)
}

fn tab_kind(tab: i32) -> Option<SearchKind> {
    usize::try_from(tab - 1)
        .ok()
        .and_then(|i| SearchKind::ALL.get(i).copied())
}

/// What a pasted link points at.
pub enum LinkTarget {
    Play(String),
    Open(PageRequest),
}

pub fn link_target(text: &str) -> Option<LinkTarget> {
    let (kind, uri) = tonearm_player::uri::parse_link(text).ok()?;
    Some(match kind.as_str() {
        "track" | "episode" => LinkTarget::Play(uri),
        "album" => LinkTarget::Open(PageRequest::Album(uri)),
        "artist" => LinkTarget::Open(PageRequest::Artist(uri)),
        "playlist" => LinkTarget::Open(PageRequest::Playlist(uri)),
        _ => return None,
    })
}

// Do not label the first song's album as the top match for an arbitrary query.
// A song query should show the songs directly. Artist and album queries get
// one horizontal, actionable entry above them.
fn prominent(results: &SearchResults, query: &str) -> Option<Tile> {
    let q = norm(query);
    let primary = results
        .artists
        .iter()
        .chain(&results.albums)
        .chain(&results.playlists)
        .find(|t| norm(&t.title) == q);
    if let Some(t) = primary {
        return Some(t.clone());
    }
    if results.tracks.first().is_some_and(|t| norm(&t.title) == q) {
        return None;
    }
    if results.tracks.is_empty() {
        return results
            .artists
            .first()
            .or_else(|| results.albums.first())
            .or_else(|| results.playlists.first())
            .cloned();
    }
    let artist = results.artists.first()?;
    let name = norm(&artist.title);
    let matches = results
        .tracks
        .iter()
        .take(6)
        .filter(|t| t.artist_uri.as_ref() == Some(&artist.uri))
        .count();
    (name.starts_with(&q) || (matches >= 3 && q.split_whitespace().count() == 1))
        .then(|| artist.clone())
}

const SEARCH_IDLE: &str = "Найдите трек, альбом, исполнителя или вставьте ссылку";

fn remember_query(items: &mut Vec<String>, query: &str) {
    let query = query.trim();
    if query.is_empty()
        || query.chars().count() > 96
        || query.contains(['/', '\\', '?', '='])
        || query.chars().any(char::is_control)
    {
        return;
    }
    let key = norm(query);
    items.retain(|q| norm(q) != key);
    items.insert(0, query.to_owned());
    items.truncate(5);
}

impl SearchState {
    // Capture the source together with the text. A queued file search must
    // never turn into an online request if the user switches filters.
    fn request(&self, w: &AppWindow, kind: Option<SearchKind>, offset: u32) -> Effect {
        use tonearm_core::catalog::Action;
        let query = self.query.clone();
        let cmd = match w.get_search_source() {
            1 => LibraryCommand::Catalog(Action::SearchFiles {
                query,
                kind,
                offset,
            }),
            2 => LibraryCommand::Catalog(Action::SearchMusic(query)),
            3 => LibraryCommand::Catalog(Action::SearchAll {
                id: self.generation,
                query,
                stream_music: w.get_music_available(),
            }),
            _ => LibraryCommand::Search {
                query,
                kind,
                offset,
            },
        };
        Effect::Search(cmd)
    }

    pub fn busy(&mut self, w: &AppWindow) {
        self.loading_more = false;
        w.set_search_loading_more(false);
        w.set_search_hint("".into());
        let message = "Медиатека занята. Повторите поиск.";
        if self.results.is_empty() {
            w.set_search_status(message.into());
            w.set_search_status_error(true);
        } else {
            w.set_notice(message.into());
            w.set_notice_is_error(true);
        }
    }

    fn recent(&mut self, w: &AppWindow) -> &mut Vec<String> {
        &mut self.recent[w.get_search_source().clamp(0, 3) as usize]
    }

    fn remember(&mut self, w: &AppWindow) {
        if w.get_independent() && !self.results.is_empty() && !w.get_search_status_error() {
            let query = self.query.clone();
            remember_query(self.recent(w), &query);
        }
    }

    fn show_recent(&mut self, w: &AppWindow) {
        let rows: Vec<slint::SharedString> =
            self.recent(w).iter().map(|q| q.as_str().into()).collect();
        w.set_recent_queries(ModelRc::new(VecModel::from(rows)));
    }
}

impl UiState {
    pub fn forget_query(&mut self, w: &AppWindow, index: i32) {
        let items = self.search.recent(w);
        if index == -1 {
            items.clear();
        } else if let Ok(i) = usize::try_from(index)
            && i < items.len()
        {
            items.remove(i);
        }
        self.search.show_recent(w);
    }

    pub fn reset_search(&mut self, w: &AppWindow) -> Vec<Effect> {
        self.search.generation = self.search.generation.wrapping_add(1);
        w.set_source_progress("".into());
        self.search.show_recent(w);
        self.search.query.clear();
        self.search.best = None;
        self.set_search_results(w, SearchResults::default());
        w.set_search_tab(0);
        w.set_search_status_error(false);
        w.set_search_hint("".into());
        w.set_search_status(
            if w.get_search_source() == 1 {
                "Поиск по добавленным файлам"
            } else {
                "Введите название трека или имя исполнителя"
            }
            .into(),
        );
        self.search_edited(w, &w.get_search_query())
    }

    /// The query changed (typing). Links are not searched: Enter opens them.
    pub fn search_edited(&mut self, w: &AppWindow, text: &str) -> Vec<Effect> {
        let query = text.trim().to_owned();
        if !w.get_independent() && link_target(&query).is_some() {
            self.search.query.clear();
            w.set_search_hint("Enter: открыть ссылку".into());
            return Vec::new();
        }
        if query == self.search.query {
            return Vec::new();
        }
        if query.is_empty() && w.get_independent() {
            self.search.remember(w);
            self.search.show_recent(w);
            w.set_search_tab(0);
        }
        if w.get_independent() && !self.search.results.is_empty() {
            self.search.best = None;
            self.set_search_results(w, SearchResults::default());
        }
        self.search.generation = self.search.generation.wrapping_add(1);
        w.set_source_progress("".into());
        self.search.query.clone_from(&query);
        self.search.loading_more = false;
        w.set_search_loading_more(false);
        if query.is_empty() {
            self.set_search_results(w, SearchResults::default());
            w.set_search_hint("".into());
            w.set_search_status(
                if !w.get_independent() {
                    SEARCH_IDLE
                } else if w.get_search_source() == 1 {
                    "Поиск по добавленным файлам"
                } else {
                    "Введите название трека или имя исполнителя"
                }
                .into(),
            );
            w.set_search_status_error(false);
            if w.get_independent() {
                return vec![Effect::Library(LibraryCommand::Catalog(
                    tonearm_core::catalog::Action::CancelSearch,
                ))];
            }
            return Vec::new();
        }
        if self.search.results.is_empty() {
            w.set_search_status("Ищем…".into());
            w.set_search_status_error(false);
        }
        w.set_search_hint("Ищем…".into());
        vec![self.search.request(w, None, 0)]
    }

    /// Enter: open a pasted link.
    pub fn search_accepted(&mut self, w: &AppWindow, text: &str) -> Vec<Effect> {
        if w.get_independent() {
            if text.trim() != self.search.query || w.get_search_status_error() {
                return self.reset_search(w);
            }
            let r = &self.search.results;
            let target = match w.get_search_tab() {
                2 => r.albums.first(),
                3 => r.artists.first(),
                4 => r.playlists.first(),
                _ if !r.tracks.is_empty() => return self.search_play(w, 0),
                _ => r
                    .albums
                    .first()
                    .or_else(|| r.artists.first())
                    .or_else(|| r.playlists.first()),
            };
            return target
                .map(|t| request_from(kind_code(t.kind), t.uri.clone()))
                .map(|req| self.open(w, req, true))
                .unwrap_or_default();
        }
        match link_target(text) {
            Some(LinkTarget::Play(uri)) => vec![Effect::Player(PlayerCommand::Load(uri))],
            Some(LinkTarget::Open(req)) => self.open(w, req, true),
            None => Vec::new(),
        }
    }

    pub fn search_tab_changed(&self, w: &AppWindow, tab: i32) {
        w.set_search_more(tab_kind(tab).is_some_and(|k| self.search.results.more[k.index()]));
    }

    pub fn search_load_more(&mut self, w: &AppWindow) -> Vec<Effect> {
        let Some(kind) = tab_kind(w.get_search_tab()) else {
            return Vec::new();
        };
        if self.search.loading_more || self.search.query.is_empty() {
            return Vec::new();
        }
        let r = &self.search.results;
        let loaded = match kind {
            SearchKind::Track => r.tracks.len(),
            SearchKind::Album => r.albums.len(),
            SearchKind::Artist => r.artists.len(),
            SearchKind::Playlist => r.playlists.len(),
        };
        self.search.loading_more = true;
        w.set_search_loading_more(true);
        vec![
            self.search
                .request(w, Some(kind), u32::try_from(loaded).unwrap_or(u32::MAX)),
        ]
    }

    pub fn search_play(&mut self, w: &AppWindow, index: usize) -> Vec<Effect> {
        if index < self.search.results.tracks.len() {
            self.search.remember(w);
        }
        let name = format!("Поиск: {}", self.search.query);
        let fx = context(&self.search.results.tracks, Some(index), &name, None);
        self.activate(fx, Context::default())
    }

    fn on_search(
        &mut self,
        w: &AppWindow,
        kind: Option<SearchKind>,
        offset: u32,
        mut page: SearchResults,
    ) -> Vec<Effect> {
        w.set_search_hint("".into());
        self.search.loading_more = false;
        w.set_search_loading_more(false);
        let results = if offset == 0 {
            page
        } else {
            let mut all = std::mem::take(&mut self.search.results);
            if let Some(k) = kind {
                for (i, flag) in page.more.iter_mut().enumerate() {
                    if i != k.index() {
                        *flag = all.more[i];
                    }
                }
            }
            all.extend(page);
            all
        };
        if results.is_empty() {
            w.set_search_status("Ничего не нашлось".into());
            w.set_search_status_error(false);
        } else {
            w.set_search_status("".into());
        }
        if offset == 0 {
            self.search.best = if w.get_independent() {
                prominent(&results, &self.search.query)
            } else {
                results.best(&self.search.query)
            };
            w.set_search_pinned(
                self.search
                    .best
                    .as_ref()
                    .is_some_and(|b| self.pins.iter().any(|t| t.uri == b.uri)),
            );
        }
        self.set_search_results(w, results);
        // The overview only constructs a handful of rows. These and the
        // virtualized list request their own covers as they appear.
        self.search
            .best
            .iter()
            .filter_map(|t| {
                t.image_url.as_ref().map(|url| Effect::Cover {
                    url: url.clone(),
                    size: 240,
                    target: CoverTarget::Search(t.uri.clone()),
                })
            })
            .collect()
    }

    fn set_search_results(&mut self, w: &AppWindow, r: SearchResults) {
        let s = &self.search;
        // Keep thumbnails that are already loaded.
        let old_tracks: Vec<TrackData> = (0..s.tracks.row_count_())
            .filter_map(|i| s.tracks.row(i))
            .collect();
        s.tracks.set_vec(
            r.tracks
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let mut row = search_row(i, t, &self.playing_uri);
                    if w.get_search_source() == 3 {
                        row.provider = provider(&t.uri).into();
                    }
                    row.liked = self.favorites.contains(&t.uri);
                    if let Some(old) = old_tracks
                        .get(i)
                        .filter(|o| o.has_image && o.artwork == row.artwork)
                    {
                        row.image = old.image.clone();
                        row.has_image = true;
                    }
                    row
                })
                .collect::<Vec<_>>(),
        );
        let keep = |model: &VecModel<TileData>, tiles: &[Tile]| {
            let old: Vec<TileData> = (0..model.row_count_())
                .filter_map(|i| model.row(i))
                .collect();
            let rows: Vec<TileData> = tiles
                .iter()
                .map(|t| {
                    old.iter()
                        .find(|o| {
                            o.uri.as_str() == t.uri
                                && o.artwork.as_str() == t.image_url.as_deref().unwrap_or_default()
                                && o.has_image
                        })
                        .cloned()
                        .unwrap_or_else(|| {
                            let mut row = tile_data(t);
                            if w.get_search_source() == 3 {
                                row.subtitle = if t.subtitle.is_empty() {
                                    provider(&t.uri).into()
                                } else {
                                    format!("{} · {}", provider(&t.uri), t.subtitle).into()
                                };
                            }
                            row
                        })
                })
                .collect();
            model.set_vec(rows);
        };
        keep(&s.albums, &r.albums);
        keep(&s.artists, &r.artists);
        keep(&s.playlists, &r.playlists);
        match &s.best {
            Some(b) => {
                w.set_best_provider(provider(&b.uri).into());
                let current = w.get_search_best();
                if current.uri.as_str() != b.uri
                    || current.artwork.as_str() != b.image_url.as_deref().unwrap_or_default()
                {
                    w.set_search_best(tile_data(b));
                }
                w.set_search_has_best(true);
            }
            None => w.set_search_has_best(false),
        }
        let count = |n: usize, more: bool| {
            if n == 0 {
                String::new()
            } else {
                format!(" {n}{}", if more { "+" } else { "" })
            }
        };
        let labels: Vec<slint::SharedString> = [
            "Всё".to_owned(),
            format!("Треки{}", count(r.tracks.len(), r.more[0])),
            format!("Альбомы{}", count(r.albums.len(), r.more[1])),
            format!("Исполнители{}", count(r.artists.len(), r.more[2])),
            format!("Плейлисты{}", count(r.playlists.len(), r.more[3])),
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        w.set_search_tab_labels(ModelRc::from(Rc::new(VecModel::from(labels))));
        w.set_search_more(tab_kind(w.get_search_tab()).is_some_and(|k| r.more[k.index()]));
        self.search.results = r;
    }
}

pub fn play_view(state: PlaybackState) -> PlayView {
    match state {
        PlaybackState::Stopped => PlayView::Stopped,
        PlaybackState::Loading => PlayView::Loading,
        PlaybackState::Playing => PlayView::Playing,
        PlaybackState::Paused => PlayView::Paused,
    }
}

/// Small helpers on `VecModel` without importing the `Model` trait everywhere.
trait VecModelExt<T> {
    fn row_count_(&self) -> usize;
    fn row(&self, i: usize) -> Option<T>;
    fn set_row(&self, i: usize, v: T);
}

impl<T: Clone + 'static> VecModelExt<T> for VecModel<T> {
    fn row_count_(&self) -> usize {
        slint::Model::row_count(self)
    }
    fn row(&self, i: usize) -> Option<T> {
        slint::Model::row_data(self, i)
    }
    fn set_row(&self, i: usize, v: T) {
        slint::Model::set_row_data(self, i, v);
    }
}

/// Replaces a list's rows in place: changed rows are set, extra ones added or removed at the
/// end, so the list keeps its scroll position and the items under the mouse.
fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    use slint::Model as _;
    let new_len = rows.len();
    for (i, row) in rows.into_iter().enumerate() {
        if i < model.row_count() {
            if model.row_data(i).as_ref() != Some(&row) {
                model.set_row_data(i, row);
            }
        } else {
            model.push(row);
        }
    }
    while model.row_count() > new_len {
        model.remove(model.row_count() - 1);
    }
}

/// Replaces a list's rows, touching only the ones that changed when the length is the same:
/// a reset would re-create every tile and replay its entrance animation.
fn update_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    use slint::Model as _;
    if model.row_count() != rows.len() {
        model.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

fn fill(field: &mut String, value: &str) {
    if field.is_empty() && !value.is_empty() {
        value.clone_into(field);
    }
}

/// Copies the fields the player left empty from a fuller track.
fn merge_track(track: &mut TrackInfo, from: &TrackItem) {
    fill(&mut track.title, &from.title);
    fill(&mut track.artists, &from.artists);
    fill(&mut track.album, &from.album);
    if track.duration_ms == 0 {
        track.duration_ms = from.duration_ms;
    }
    if track.cover_url.is_none() {
        track.cover_url.clone_from(&from.image_url);
    }
}

const LYRICS_LEAD_MS: u32 = 150;

/// The line and word sung at `pos`, and when the next word or line starts.
fn lyrics_at(lines: &[LyricLine], pos: u32) -> (Option<usize>, Option<usize>, Option<u32>) {
    let line = current_line(lines, pos);
    let words = line.map_or(&[][..], |i| lines[i].words.as_slice());
    let word = words.partition_point(|w| w.start_ms <= pos).checked_sub(1);
    let next_word = words.iter().map(|w| w.start_ms).find(|&s| s > pos);
    let next_line = lines[line.map_or(0, |i| i + 1)..]
        .iter()
        .filter_map(|l| l.start_ms)
        .find(|&s| s > pos);
    let next = match (next_word, next_line) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    (line, word, next)
}

/// Lyrics lines for the overlay; times in ms of the song (`-1`: not synced).
fn lyric_rows(lines: &[LyricLine]) -> Vec<LyricRow> {
    let ms = |v: u32| i32::try_from(v).unwrap_or(i32::MAX);
    let starts: Vec<i32> = lines.iter().map(|l| l.start_ms.map_or(-1, ms)).collect();
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let start = starts[i];
            let next = starts[i + 1..]
                .iter()
                .copied()
                .find(|&s| s > start)
                .unwrap_or(i32::MAX);
            let words: Vec<LyricWord> = line
                .words
                .iter()
                .map(|w| LyricWord {
                    text: w.text.trim().into(),
                    start: ms(w.start_ms),
                    end: ms(w.end_ms),
                })
                .collect();
            LyricRow {
                text: line.text.clone().into(),
                start,
                next,
                words: ModelRc::from(Rc::new(VecModel::from(words))),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn recent_queries_are_short_deduplicated_and_skip_links() {
        let mut items = Vec::new();
        for q in [
            "Трек",
            "Рок",
            "Поп",
            "Хаски",
            "Альбом",
            "Озёра",
            "  ХАСКИ  ",
        ] {
            remember_query(&mut items, q);
        }
        assert_eq!(items, ["ХАСКИ", "Озёра", "Альбом", "Поп", "Рок"]);
        let kept = items.clone();
        for q in [
            " ",
            "https://example.net/watch",
            "a?b",
            "/tmp/file",
            "D:\\song.mp3",
            &"ю".repeat(100),
        ] {
            remember_query(&mut items, q);
        }
        assert_eq!(items, kept);
    }

    #[test]
    fn sync_rows_updates_in_place() {
        use slint::Model as _;
        let m = slint::VecModel::from(vec![1, 2, 3, 4]);
        super::sync_rows(&m, vec![2, 3, 4]);
        assert_eq!(m.iter().collect::<Vec<_>>(), [2, 3, 4]);
        super::sync_rows(&m, vec![2, 9, 4, 5, 6]);
        assert_eq!(m.iter().collect::<Vec<_>>(), [2, 9, 4, 5, 6]);
        super::sync_rows(&m, Vec::new());
        assert_eq!(m.row_count(), 0);
    }

    #[test]
    fn lyrics_position_lights_words() {
        use tonearm_core::library::lyrics::LyricWord;
        let word = |s, e| LyricWord {
            start_ms: s,
            end_ms: e,
            text: "x".into(),
        };
        let lines = vec![
            super::LyricLine {
                start_ms: Some(1000),
                text: "a b".into(),
                words: vec![word(1000, 1500), word(1500, 2000)],
            },
            super::LyricLine {
                start_ms: Some(3000),
                text: "c".into(),
                words: vec![word(3000, 3500)],
            },
        ];
        assert_eq!(super::lyrics_at(&lines, 500), (None, None, Some(1000)));
        assert_eq!(
            super::lyrics_at(&lines, 1200),
            (Some(0), Some(0), Some(1500))
        );
        assert_eq!(
            super::lyrics_at(&lines, 2500),
            (Some(0), Some(1), Some(3000))
        );
        assert_eq!(super::lyrics_at(&lines, 9000), (Some(1), Some(0), None));
    }

    use super::*;

    #[test]
    fn playback_uses_the_selected_occurrence_and_skips_unavailable_rows() {
        let playable = TrackItem {
            uri: "file:///repeat.mp3".into(),
            playable: true,
            ..Default::default()
        };
        let tracks = [playable.clone(), TrackItem::default(), playable];
        assert!(context(&tracks, Some(1), "list", None).is_empty());
        assert!(context(&tracks, Some(4), "list", None).is_empty());
        let effects = context(&tracks, Some(2), "list", None);
        let [Effect::Player(PlayerCommand::PlayContext { items, start, .. })] = &effects[..] else {
            panic!("expected a queue");
        };
        assert_eq!((*start, items.len()), (1, 2));
    }

    #[test]
    fn wave_resume_keeps_mode_and_the_playing_occurrence() {
        let t = QueueItem {
            uri: "file:///song.mp3".into(),
            ..Default::default()
        };
        let mut st = UiState {
            wave: Some(wave::Session::active(7, true)),
            context_items: vec![t.clone(), t.clone()].into(),
            ..Default::default()
        };
        st.playing.uri.clone_from(&t.uri);
        st.queue.wave = Some(tonearm_player::WaveCursor {
            id: 7,
            index: 1,
            items: st.context_items.clone(),
        });
        st.save_resume(8000);
        let mut restored = UiState {
            resume: st.store.resume,
            ..Default::default()
        };
        let effects = restored.take_resume().unwrap();
        assert!(matches!(
            effects.as_slice(),
            [Effect::Player(PlayerCommand::PlayContext {
                wave: Some(_),
                start: 1,
                position_ms: 8000,
                ..
            })]
        ));
        assert!(restored.wave.unwrap().discover);
    }

    #[test]
    fn saving_large_playlists_reuses_the_queue() {
        let mut state = UiState::default();
        let tracks: Vec<_> = (0..10_000)
            .map(|i| TrackItem {
                uri: format!("file:///Music/Album/Song-{i}.flac"),
                title: format!("Запись {i}"),
                artists: "Исполнитель".into(),
                album: "Альбом".into(),
                playable: true,
                ..Default::default()
            })
            .collect();
        let start = std::time::Instant::now();
        let effects = state.start_context(&tracks, Some(9_000), "list", None, Context::default());
        let queued = start.elapsed();
        let [Effect::Player(PlayerCommand::PlayContext { items, .. })] = &effects[..] else {
            panic!("expected a queue");
        };
        assert!(std::sync::Arc::ptr_eq(items, &state.context_items));
        state.playing.uri.clone_from(&items[9000].uri);
        let start = std::time::Instant::now();
        let Effect::Save(snapshot) = state.save_resume(15_000) else {
            panic!("expected save")
        };
        let saved = start.elapsed();
        let resume = snapshot.resume.unwrap();
        assert_eq!(resume.start, 9_000);
        assert!(std::sync::Arc::ptr_eq(items, &resume.items));
        if std::env::var_os("TONEARM_FRAME_TIMES").is_some() {
            eprintln!("10k tracks, queue {queued:?}, resume snapshot {saved:?}");
        }
    }

    #[test]
    fn plays_are_declined() {
        assert_eq!(plays_label(1), "1 раз");
        assert_eq!(plays_label(3), "3 раза");
        assert_eq!(plays_label(12), "12 раз");
        assert_eq!(plays_label(22), "22 раза");
    }

    #[test]
    fn filter_ignores_case_and_yo() {
        assert!(matches("Ёлка", &norm("елк")));
        assert!(matches("Night Ferry", &norm("FERRY")));
        assert!(!matches("Day", &norm("night")));
    }
}
