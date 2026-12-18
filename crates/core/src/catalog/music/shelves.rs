//! Interpret only the music shelves of a browse result. Related artists,
//! recommendations below an album, video carousels and menus are not tracks.
use super::id;
use super::parse::{artwork, browse, entity, field, first, is_clip, list, track};
use crate::library::{CollectionKind, Tile, TrackItem};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Link {
    pub key: String,
    pub params: Option<String>,
}

impl Link {
    pub fn new(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            params: None,
        }
    }

    fn from_endpoint(endpoint: &Value) -> Option<Self> {
        let v = &endpoint["browseEndpoint"];
        let key = field(v, "browseId").filter(|s| id(s))?;
        Some(Self {
            key: key.into(),
            params: field(v, "params").map(str::to_owned),
        })
    }

    pub fn body(&self) -> Value {
        let mut body = json!({"browseId": self.key});
        if let Some(params) = &self.params {
            body["params"] = json!(params);
        }
        body
    }
}

#[derive(Default, Debug)]
pub(super) struct Shelf {
    pub tracks: Vec<TrackItem>,
    pub incomplete: bool,
    pub recognized: bool,
    pub tiles: Vec<Tile>,
    pub songs: Option<Link>,
    pub groups: Vec<Link>,
    pub next: Option<Continuation>,
    pub artist_uri: Option<String>,
    pub year: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Continuation {
    pub token: String,
    pub legacy: bool,
}

fn token(v: &Value, key: &str, legacy: bool) -> Option<Continuation> {
    let value = v.get(key)?.as_str()?;
    (!value.is_empty() && value.len() <= 16_384 && !value.chars().any(char::is_control)).then(
        || Continuation {
            token: value.into(),
            legacy,
        },
    )
}

fn continuation(v: &Value) -> Option<Continuation> {
    let command = &v["continuationItemRenderer"]["continuationEndpoint"];
    token(&command["continuationCommand"], "token", false).or_else(|| {
        list(&command["commandExecutorCommand"]["commands"])
            .find_map(|c| token(&c["continuationCommand"], "token", false))
    })
}

fn link(shelf: &Value, head: &Value) -> Option<Link> {
    [
        &head["title"]["runs"][0]["navigationEndpoint"],
        &head["moreContentButton"]["buttonRenderer"]["navigationEndpoint"],
        &shelf["bottomEndpoint"],
        &shelf["bottomButton"]["buttonRenderer"]["navigationEndpoint"],
        &shelf["navigationEndpoint"],
    ]
    .into_iter()
    .find_map(Link::from_endpoint)
}

fn year(v: &Value) -> Option<u32> {
    list(&v["runs"])
        .filter_map(|r| field(r, "text")?.parse().ok())
        .find(|year| (1900..=2200).contains(year))
}

fn header(data: &Value, tile: &mut Tile, shelf: &mut Shelf) {
    // Both modern two-column albums and legacy single-column pages occur.
    for obj in [data.get("header"), data.get("contents")]
        .into_iter()
        .flatten()
    {
        let Some(v) = first_header(obj) else { continue };
        if let Some(title) = first(&v["title"]) {
            tile.title = title.into();
        }
        // Search results often have a portrait, while the artist header has
        // a landscape banner. Keep the portrait unless only a placeholder exists.
        if (tile.kind != CollectionKind::Artist
            || tile
                .image_url
                .as_deref()
                .is_none_or(|u| u.starts_with("sleeve:")))
            && let Some(url) = artwork(v)
        {
            tile.image_url = Some(url);
        }
        if tile.kind != CollectionKind::Artist {
            shelf.year = year(&v["subtitle"]).or_else(|| year(&v["secondSubtitle"]));
            if let Some((key, name)) = list(&v["straplineTextOne"]["runs"])
                .chain(list(&v["subtitle"]["runs"]))
                .filter_map(|r| Some((browse(r)?, field(r, "text")?)))
                .find(|(k, _)| k.starts_with("UC"))
            {
                shelf.artist_uri = Some(format!("music:artist:{key}"));
                tile.subtitle = name.to_owned();
            }
        }
        break;
    }
}

fn first_header(v: &Value) -> Option<&Value> {
    match v {
        Value::Array(values) => values.iter().find_map(first_header),
        Value::Object(map) => map.iter().find_map(|(name, child)| match name.as_str() {
            "musicDetailHeaderRenderer"
            | "musicResponsiveHeaderRenderer"
            | "musicImmersiveHeaderRenderer"
            | "musicVisualHeaderRenderer"
            | "musicHeaderRenderer" => Some(child),
            "musicShelfRenderer"
            | "musicPlaylistShelfRenderer"
            | "musicCarouselShelfRenderer"
            | "musicResponsiveListItemRenderer"
            | "menu"
            | "buttons" => None,
            _ => first_header(child),
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Profile,
    Songs,
    Groups,
}

pub(super) fn read(data: &Value, scope: Scope, tile: &mut Tile) -> Shelf {
    let mut shelf = Shelf::default();
    if scope == Scope::Profile || (scope == Scope::Songs && tile.kind != CollectionKind::Artist) {
        header(data, tile, &mut shelf);
    }
    walk(data, scope, tile, &mut shelf);
    shelf
}

fn walk(data: &Value, scope: Scope, tile: &Tile, result: &mut Shelf) {
    match data {
        Value::Array(values) => {
            for v in values {
                walk(v, scope, tile, result);
            }
        }
        Value::Object(map) => {
            for (kind, v) in map {
                match kind.as_str() {
                    "musicShelfRenderer"
                    | "musicPlaylistShelfRenderer"
                    | "musicShelfContinuation"
                    | "musicPlaylistShelfContinuation"
                    | "musicCarouselShelfRenderer"
                    | "musicImmersiveCarouselShelfRenderer"
                    | "gridRenderer"
                    | "gridContinuation"
                    | "appendContinuationItemsAction"
                    | "reloadContinuationItemsCommand" => section(kind, v, scope, tile, result),
                    "contents"
                    | "singleColumnBrowseResultsRenderer"
                    | "twoColumnBrowseResultsRenderer"
                    | "secondaryContents"
                    | "tabs"
                    | "tabRenderer"
                    | "content"
                    | "sectionListRenderer"
                    | "itemSectionRenderer"
                    | "continuationContents"
                    | "sectionListContinuation"
                    | "onResponseReceivedActions"
                    | "onResponseReceivedEndpoints"
                    | "onResponseReceivedCommands" => {
                        walk(v, scope, tile, result);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn section(kind: &str, v: &Value, scope: Scope, tile: &Tile, result: &mut Shelf) {
    let carousel = kind.contains("Carousel");
    let grid = kind.starts_with("grid");
    // Albums and playlists can have recommendation carousels after their songs.
    if scope == Scope::Songs && (carousel || grid) {
        return;
    }
    let head = if carousel {
        &v["header"]["musicCarouselShelfBasicHeaderRenderer"]
    } else {
        v
    };
    let label = first(&head["title"]).unwrap_or("").to_lowercase();
    let named = |terms: &[&str]| terms.iter().any(|w| label.contains(w));
    if scope == Scope::Profile
        && named(&[
            "видео",
            "клип",
            "video",
            "подкаст",
            "podcast",
            "похожие исполнители",
            "fans might also like",
        ])
    {
        return;
    }
    result.recognized = true;
    let song_section = named(&["песн", "треки", "треков", "song", "tracks"]);
    let group_section = named(&[
        "альбом",
        "сингл",
        "релиз",
        "плейлист",
        "подборк",
        "album",
        "single",
        "playlist",
        "release",
    ]);
    let mut release = false;
    let mut playlist = false;
    let mut has_songs = false;
    let rows = list(&v["contents"])
        .chain(list(&v["items"]))
        .chain(list(&v["continuationItems"]));
    for row in rows {
        if let Some(c) = continuation(row) {
            result.next = Some(c);
            continue;
        }
        let Some(item) = row
            .get("musicResponsiveListItemRenderer")
            .or_else(|| row.get("musicTwoRowItemRenderer"))
        else {
            continue;
        };
        if scope != Scope::Songs
            && let Some(mut group) = entity(item)
        {
            match group.kind {
                CollectionKind::Album => {
                    release = true;
                    // Strip unrelated video, podcast or artist shelves even if
                    // they happen to contain a playable overlay.
                    let description = first(&item["subtitle"]).unwrap_or("").to_lowercase();
                    let subtype = if label.contains("сингл")
                        || label.contains("single")
                        || description.contains("сингл")
                        || description.contains("single")
                        || description == "ep"
                    {
                        "Сингл / EP"
                    } else {
                        "Альбом"
                    };
                    if let Some(n) = year(&item["subtitle"]) {
                        group.subtitle = format!("{subtype} · {n}");
                    } else if group.subtitle == "Альбом" {
                        group.subtitle = subtype.into();
                    }
                }
                CollectionKind::Playlist => {
                    playlist = true;
                    if group.subtitle == "Плейлист" {
                        group.subtitle = "YouTube Music".into();
                    }
                }
                _ => continue,
            }
            result.tiles.push(group);
            continue;
        }
        if scope == Scope::Groups
            || (scope == Scope::Profile && (carousel || grid) && !song_section)
            || (tile.kind == CollectionKind::Artist && is_clip(item))
        {
            continue;
        }
        if let Some(mut t) = track(item, Some(tile)) {
            if tile.kind == CollectionKind::Album && t.artist_uri.is_none() {
                t.artist_uri.clone_from(&result.artist_uri);
            }
            result.tracks.push(t);
            has_songs = true;
        }
    }
    if scope == Scope::Profile
        && let Some(target) = link(v, head)
    {
        if release || playlist || group_section {
            if !result.groups.contains(&target) {
                result.groups.push(target);
            }
        } else if result.songs.is_none() && (has_songs || song_section) {
            result.songs = Some(target);
        }
    }
    if result.next.is_none() {
        result.next = list(&v["continuations"])
            .find_map(|c| token(&c["nextContinuationData"], "continuation", true));
    }
}
