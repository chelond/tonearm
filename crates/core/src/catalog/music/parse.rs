//! Read only music shelves. Ignore unrelated videos, messages, ads and menus.
//! No URLs from a catalog response are accepted as playable media.
use super::{id, video_id};
use crate::library::{CollectionKind, SearchResults, Tile, TrackItem};
use serde_json::Value;
use std::collections::HashSet;

pub(super) fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 2048)
}

pub(super) fn first(v: &Value) -> Option<&str> {
    field(&v["runs"][0], "text").or_else(|| field(v, "simpleText"))
}

pub(super) fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn column(row: &Value, n: usize) -> &Value {
    &row["flexColumns"][n]["musicResponsiveListItemFlexColumnRenderer"]["text"]
}

fn title(row: &Value) -> &Value {
    if !column(row, 0).is_null() {
        column(row, 0)
    } else {
        &row["title"]
    }
}

pub(super) fn browse(r: &Value) -> Option<&str> {
    field(&r["navigationEndpoint"]["browseEndpoint"], "browseId").filter(|s| id(s))
}

pub(super) fn artwork(row: &Value) -> Option<String> {
    let v = &row["thumbnail"];
    let thumb = &v["musicThumbnailRenderer"]["thumbnail"]["thumbnails"];
    list(thumb)
        .chain(list(&v["thumbnails"]))
        .chain(list(
            &v["croppedSquareThumbnailRenderer"]["thumbnail"]["thumbnails"],
        ))
        .chain(list(
            &row["thumbnailRenderer"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"],
        ))
        .filter_map(|t| {
            let url = field(t, "url")?;
            crate::covers::music_host(url).then_some((t["width"].as_u64().unwrap_or_default(), url))
        })
        .min_by_key(|(w, _)| w.abs_diff(400))
        .map(|(_, url)| url.to_owned())
}

fn duration(s: &str) -> Option<u32> {
    let nums: Vec<_> = s.split(':').collect();
    if !(2..=3).contains(&nums.len()) {
        return None;
    }
    nums.iter()
        .try_fold(0_u32, |v, s| {
            let n = s.parse::<u32>().ok()?;
            (n < 1000).then_some(v.checked_mul(60)?.checked_add(n)?)
        })?
        .checked_mul(1000)
}

fn category(browse_id: &str) -> Option<CollectionKind> {
    if browse_id.starts_with("UC") {
        Some(CollectionKind::Artist)
    } else if browse_id.starts_with("MPRE") {
        Some(CollectionKind::Album)
    } else if browse_id.starts_with("VL") {
        Some(CollectionKind::Playlist)
    } else {
        None
    }
}

pub(super) fn entity(row: &Value) -> Option<Tile> {
    let name = title(row);
    let derived;
    let key = match browse(row).or_else(|| browse(&name["runs"][0])) {
        Some(id) => id,
        None => {
            // A few public playlist cards have a watch-playlist action only.
            let p = field(
                &row["navigationEndpoint"]["watchPlaylistEndpoint"],
                "playlistId",
            )?;
            if !id(p) || p.starts_with("RDAM") || p.starts_with("RDEM") {
                return None;
            }
            derived = format!("VL{}", p.strip_prefix("VL").unwrap_or(p));
            &derived
        }
    };
    let kind = category(key)?;
    let (label, prefix) = match kind {
        CollectionKind::Artist => ("Исполнитель", "artist"),
        CollectionKind::Album => ("Альбом", "album"),
        CollectionKind::Playlist => ("Плейлист", "playlist"),
        _ => return None,
    };
    let byline = list(&column(row, 1)["runs"])
        .chain(list(&row["subtitle"]["runs"]))
        .find_map(|r| {
            browse(r)
                .filter(|v| v.starts_with("UC"))
                .and_then(|_| field(r, "text"))
        });
    Some(Tile {
        uri: format!("music:{prefix}:{key}"),
        kind,
        title: first(name)?.into(),
        subtitle: byline.unwrap_or(label).into(),
        image_url: artwork(row).or_else(|| Some(format!("sleeve:{key}"))),
    })
}

pub(super) fn track(row: &Value, fallback: Option<&Tile>) -> Option<TrackItem> {
    let name = title(row);
    let watch = &name["runs"][0]["navigationEndpoint"]["watchEndpoint"];
    let play = &row["overlay"]["musicItemThumbnailOverlayRenderer"]["content"]["musicPlayButtonRenderer"]
        ["playNavigationEndpoint"]["watchEndpoint"];
    let key = field(&row["playlistItemData"], "videoId")
        .or_else(|| field(row, "videoId"))
        .or_else(|| field(watch, "videoId"))
        .or_else(|| field(play, "videoId"))
        .or_else(|| field(&row["navigationEndpoint"]["watchEndpoint"], "videoId"))
        .filter(|s| video_id(s))?;
    if row["isPlayable"] == false
        || row["musicItemRendererDisplayPolicy"] == "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT"
    {
        return None;
    }
    let mut artists = Vec::new();
    let mut artist_uri = None;
    let mut album = None;
    let mut album_uri = None;
    let mut length = None;
    let mut byline = None;
    for meta in [
        column(row, 1),
        column(row, 2),
        column(row, 3),
        &row["subtitle"],
        &row["longBylineText"],
        &row["lengthText"],
        &row["fixedColumns"][0]["musicResponsiveListItemFixedColumnRenderer"]["text"],
    ] {
        if let Some(ms) = field(meta, "simpleText").and_then(duration) {
            length = Some(ms);
        }
        for run in list(&meta["runs"]) {
            let Some(text) = field(run, "text") else {
                continue;
            };
            if let Some(ms) = duration(text) {
                length = Some(ms);
                continue;
            }
            if let Some(link) = browse(run) {
                match category(link) {
                    Some(CollectionKind::Artist) => {
                        artist_uri.get_or_insert_with(|| format!("music:artist:{link}"));
                        if !artists.contains(&text) {
                            artists.push(text);
                        }
                    }
                    Some(CollectionKind::Album) => {
                        album = Some(text);
                        album_uri = Some(format!("music:album:{link}"));
                    }
                    _ => {}
                }
            } else if byline.is_none()
                && text.chars().any(char::is_alphabetic)
                && !matches!(text, "Song" | "Video" | "Песня" | "Трек" | "Видео")
            {
                byline = Some(text);
            }
        }
    }
    if let Some(parent) = fallback {
        if parent.kind == CollectionKind::Album {
            album = Some(&parent.title);
            album_uri = Some(parent.uri.clone());
            if artists.is_empty() && byline.is_none() && parent.subtitle != "Альбом" {
                byline = Some(&parent.subtitle);
            }
        }
        if artists.is_empty() && parent.kind == CollectionKind::Artist {
            let credit = byline.get_or_insert(&parent.title);
            if super::super::folded(credit) == super::super::folded(&parent.title) {
                artist_uri = Some(parent.uri.clone());
            }
        }
    }
    let artists = if artists.is_empty() {
        byline
            .or_else(|| first(&row["shortBylineText"]))?
            .to_owned()
    } else {
        artists.join(", ")
    };
    let cover = artwork(row)
        .or_else(|| fallback.and_then(|tile| tile.image_url.clone()))
        .or_else(|| Some(format!("sleeve:{key}")));
    Some(TrackItem {
        uri: format!("music:track:{key}"),
        title: first(name)?.to_owned(),
        artists,
        artist_uri,
        album: album.unwrap_or("YouTube Music").to_owned(),
        album_uri,
        duration_ms: length.unwrap_or_default(),
        playable: true,
        explicit: list(&row["badges"])
            .any(|b| b["musicInlineBadgeRenderer"]["icon"]["iconType"] == "MUSIC_EXPLICIT_BADGE"),
        image_url: cover,
        ..TrackItem::default()
    })
}

fn visit(v: &Value, f: &mut impl FnMut(&str, &Value)) {
    match v {
        Value::Array(a) => {
            for v in a {
                visit(v, f)
            }
        }
        Value::Object(o) => {
            for (key, value) in o {
                match key.as_str() {
                    "musicResponsiveListItemRenderer"
                    | "musicTwoRowItemRenderer"
                    | "musicCardShelfRenderer"
                    | "playlistPanelVideoRenderer"
                    | "musicDetailHeaderRenderer"
                    | "musicResponsiveHeaderRenderer"
                    | "musicImmersiveHeaderRenderer"
                    | "musicVisualHeaderRenderer"
                    | "musicHeaderRenderer" => {
                        f(key, value);
                        if let Some(items) = value.get("contents") {
                            visit(items, f);
                        }
                    }
                    "menu" | "trackingParams" | "responseContext" | "adPlacements"
                    | "accessibility" => (),
                    _ => visit(value, f),
                }
            }
        }
        _ => (),
    }
}

pub(super) fn is_clip(row: &Value) -> bool {
    let name = &title(row)["runs"][0];
    let button =
        &row["overlay"]["musicItemThumbnailOverlayRenderer"]["content"]["musicPlayButtonRenderer"];
    for target in [
        &row["navigationEndpoint"],
        &name["navigationEndpoint"],
        &button["playNavigationEndpoint"],
    ] {
        let kind = &target["watchEndpoint"]["watchEndpointMusicSupportedConfigs"]["watchEndpointMusicConfig"]
            ["musicVideoType"];
        if matches!(
            kind.as_str(),
            Some(
                "MUSIC_VIDEO_TYPE_OMV"
                    | "MUSIC_VIDEO_TYPE_UGC"
                    | "MUSIC_VIDEO_TYPE_PODCAST_EPISODE"
            )
        ) {
            return true;
        }
    }
    [column(row, 1), &row["subtitle"]].iter().any(|v| {
        matches!(
            first(v),
            Some("Video" | "Видео" | "Клип" | "Podcast" | "Подкаст")
        )
    })
}

pub(super) fn search(data: &Value, songs: bool) -> SearchResults {
    let mut r = SearchResults::default();
    let mut ids = HashSet::new();
    visit(data, &mut |_, row| {
        if songs
            && !is_clip(row)
            && let Some(t) = track(row, None)
        {
            if ids.insert(t.uri.clone()) {
                r.tracks.push(t);
            }
        } else if !songs
            && let Some(t) = entity(row)
            && ids.insert(t.uri.clone())
        {
            match t.kind {
                CollectionKind::Artist => r.artists.push(t),
                CollectionKind::Album => r.albums.push(t),
                CollectionKind::Playlist => r.playlists.push(t),
                CollectionKind::Liked => {}
            }
        }
    });
    r
}

pub(super) fn radio(data: &Value) -> Vec<TrackItem> {
    let mut tracks = Vec::new();
    let mut ids = HashSet::new();
    visit(data, &mut |key, row| {
        if key == "playlistPanelVideoRenderer"
            && let Some(t) = track(row, None)
            && ids.insert(t.uri.clone())
        {
            tracks.push(t);
        }
    });
    tracks
}
