//! File discovery runs on a blocking worker. No writes in music directories.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use symphonia::core::{
    io::MediaSourceStream,
    meta::{MetadataRevision, StandardTagKey as Key},
    probe::Hint,
};
use url::Url;

use crate::library::TrackItem;

/// Additional local formats use the matching FFmpeg demuxer. Explicit formats
/// prevent a renamed playlist from opening network streams or unrelated files.
pub fn external_format(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "m4a" => Some("mov"),
        "aac" => Some("aac"),
        "wav" => Some("wav"),
        "opus" => Some("ogg"),
        "aiff" | "aif" => Some("aiff"),
        _ => None,
    }
}

fn supported(path: &Path) -> bool {
    external_format(path).is_some()
        || path.extension().and_then(|x| x.to_str()).is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "mp3" | "flac" | "ogg" | "oga"
            )
        })
}

pub fn path(uri: &str) -> Option<PathBuf> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "file" || url.host().is_some() {
        return None;
    }
    let file = url.to_file_path().ok()?;
    supported(&file).then_some(file)
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Tags {
    title: String,
    artist: String,
    album: String,
    disc: u32,
    number: u32,
    duration_ms: u32,
    #[serde(skip)]
    picture: Option<Vec<u8>>,
    embedded: bool,
}

impl Tags {
    fn read(&mut self, rev: &MetadataRevision, picture: bool) {
        for tag in rev.tags() {
            let text = tag.value.to_string();
            let text = text.trim();
            if text.is_empty() || text.len() > 1024 {
                continue;
            }
            let number = || {
                text.split('/')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .unwrap_or(0)
            };
            match tag.std_key {
                Some(Key::TrackTitle) => self.title = text.into(),
                Some(Key::Artist) => self.artist = text.into(),
                Some(Key::AlbumArtist) if self.artist.is_empty() => self.artist = text.into(),
                Some(Key::Album) => self.album = text.into(),
                Some(Key::TrackNumber) => self.number = number(),
                Some(Key::DiscNumber) => self.disc = number(),
                _ => {}
            }
        }
        if let Some(v) = rev
            .visuals()
            .iter()
            .find(|v| v.data.len() <= crate::net::MAX_IMAGE)
        {
            self.embedded = true;
            if picture {
                self.picture = Some(v.data.to_vec());
            }
        }
    }
}

fn probe_external(path: &Path, format: &str) -> Option<Tags> {
    use super::helpers;
    helpers::ffmpeg()?;
    let mut cmd = std::process::Command::new(helpers::ffprobe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let output=cmd.args([
        "-v","error","-protocol_whitelist","file","-f",format,
        "-select_streams","a:0","-show_entries",
        "format=duration:stream=codec_name:format_tags=title,artist,album,disc,track:stream_tags=title,artist,album,disc,track",
        "-of","json","-i",
    ]).arg(path).output().ok()?;
    if !output.status.success() || output.stdout.len() > 128 * 1024 {
        return None;
    }
    let data: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let stream = &data["streams"][0];
    stream["codec_name"].as_str()?;
    let text = |key: &str| {
        [&data["format"]["tags"], &stream["tags"]]
            .into_iter()
            .find_map(|info| {
                info.as_object()?
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))?
                    .1
                    .as_str()
            })
            .filter(|s| s.len() <= 1024)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };
    let number = |key: &str| {
        text(key)
            .split('/')
            .next()
            .unwrap_or("")
            .parse()
            .unwrap_or_default()
    };
    let seconds: f64 = data["format"]["duration"].as_str()?.parse().ok()?;
    if !seconds.is_finite() || seconds <= 0. {
        return None;
    }
    Some(Tags {
        title: text("title"),
        artist: text("artist"),
        album: text("album"),
        number: number("track"),
        disc: number("disc"),
        duration_ms: (seconds * 1000.).round() as u32,
        ..Tags::default()
    })
}

fn probe(file: &Path, picture: bool) -> Option<Tags> {
    let input = File::open(file).ok()?;
    if !input.metadata().ok()?.is_file() {
        return None;
    }
    let mut hint = Hint::new();
    hint.with_extension(file.extension()?.to_str()?);
    let stream = MediaSourceStream::new(Box::new(input), Default::default());
    let mut media = symphonia::default::get_probe()
        .format(&hint, stream, &Default::default(), &Default::default())
        .ok()?;
    let mut tags = Tags::default();
    let params = &media.format.default_track()?.codec_params;
    // Ogg is a container. Reject e.g. Opus if this build has no decoder for it.
    symphonia::default::get_codecs().get_codec(params.codec)?;
    if let (Some(base), Some(frames)) = (params.time_base, params.n_frames) {
        let t = base.calc_time(frames);
        tags.duration_ms = u32::try_from(t.seconds.saturating_mul(1000))
            .ok()?
            .saturating_add((t.frac * 1000.0).round() as u32);
    }
    if let Some(log) = media.metadata.get()
        && let Some(meta) = log.current()
    {
        tags.read(meta, picture);
    }
    if let Some(meta) = media.format.metadata().current() {
        tags.read(meta, picture);
    }
    Some(tags)
}

fn read_small(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let f = File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    f.take((limit + 1) as u64).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

pub(crate) fn sidecar(uri: &str) -> Option<String> {
    let file = path(uri)?.with_extension("lrc");
    String::from_utf8(read_small(&file, 512 * 1024)?).ok()
}

const COVERS: &[&str] = &[
    "cover.jpg",
    "cover.png",
    "folder.jpg",
    "front.jpg",
    "Cover.jpg",
    "Folder.jpg",
    "cover.webp",
];

pub(crate) fn artwork(uri: &str) -> Option<Vec<u8>> {
    if let Some(u) = uri.strip_prefix("embedded:") {
        return probe(&path(u)?, true)?.picture;
    }
    let url = Url::parse(uri.strip_prefix("folder:")?).ok()?;
    if url.scheme() != "file" || url.host().is_some() {
        return None;
    }
    let image = url.to_file_path().ok()?;
    COVERS
        .contains(&image.file_name()?.to_str()?)
        .then_some(())?;
    read_small(&image, crate::net::MAX_IMAGE)
}

#[derive(Serialize, Deserialize)]
struct Entry {
    length: u64,
    modified: std::time::SystemTime,
    tags: Tags,
}

type Index = HashMap<PathBuf, Entry>;

fn load_tags(path: &Path) -> Option<Tags> {
    if let Some(format) = external_format(path) {
        probe_external(path, format)
    } else {
        probe(path, false)
    }
}

/// Files explicitly opened by a file manager. Preserve the selection order,
/// ignore directories and never add anything to the user's import roots.
pub(super) fn selected(paths: Vec<PathBuf>) -> Vec<TrackItem> {
    paths
        .into_iter()
        .filter_map(|path| {
            let path = path.canonicalize().ok()?;
            if !supported(&path) || !path.is_file() {
                return None;
            }
            track(&path, load_tags(&path)?)
        })
        .collect()
}

fn indexed_track(
    path: &Path,
    old: &mut Index,
    current: &mut Index,
    changed: &mut bool,
) -> Option<TrackItem> {
    let metadata = path.metadata().ok()?;
    let length = metadata.len();
    let Ok(modified) = metadata.modified() else {
        return track(path, load_tags(path)?);
    };
    let entry = if let Some(hit) = old
        .remove(path)
        .filter(|e| e.length == length && e.modified == modified)
    {
        hit
    } else {
        *changed = true;
        Entry {
            length,
            modified,
            tags: load_tags(path)?,
        }
    };
    let item = track(path, entry.tags.clone());
    if path.to_str().is_some() {
        current.insert(path.to_owned(), entry);
    }
    item
}

fn track(file: &Path, tags: Tags) -> Option<TrackItem> {
    let uri = Url::from_file_path(file).ok()?.to_string();
    let stem = file.file_stem()?.to_string_lossy();
    let (artist, title) = stem
        .split_once(" - ")
        .unwrap_or(("Неизвестный исполнитель", &stem));
    let artists = if tags.artist.is_empty() {
        artist.to_owned()
    } else {
        tags.artist
    };
    let title = if tags.title.is_empty() {
        title.to_owned()
    } else {
        tags.title
    };
    let dir = file.parent()?;
    let album = if tags.album.is_empty() {
        dir.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    } else {
        tags.album
    };
    let image_url = if tags.embedded {
        Some(format!("embedded:{uri}"))
    } else {
        COVERS
            .iter()
            .map(|name| dir.join(name))
            .find(|p| p.is_file())
            .and_then(|p| Url::from_file_path(p).ok())
            .map(|url| format!("folder:{url}"))
    };
    let image_url = image_url.or_else(|| Some(format!("sleeve:{album}")));
    Some(TrackItem {
        uri,
        title,
        album_uri: Some(format!(
            "local:album:{}:{album}",
            Url::from_directory_path(dir).ok()?
        )),
        artist_uri: Some(format!("local:artist:{artists}")),
        artists,
        album,
        image_url,
        duration_ms: tags.duration_ms,
        disc_number: tags.disc,
        track_number: tags.number,
        playable: true,
        explicit: false,
    })
}

#[derive(Default)]
pub(super) struct Scan {
    pub tracks: Vec<TrackItem>,
    pub keys: super::rank::LocalIndex,
    pub skipped: usize,
}

#[cfg(test)]
pub(super) fn scan(roots: Vec<PathBuf>) -> Scan {
    indexed_scan(roots, None)
}

/// Only persist tags. Paths, availability, sidecars and adjacent album art are
/// checked on every scan, including when a previously unplugged disk returns.
pub(super) fn indexed_scan(roots: Vec<PathBuf>, cache: Option<&Path>) -> Scan {
    let mut previous: Index = cache
        .and_then(|file| read_small(file, 64 * 1024 * 1024))
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut index = Index::new();
    let mut changed = false;
    let mut out = Scan::default();
    let mut seen = HashSet::new();
    let mut todo = roots;
    while let Some(file) = todo.pop() {
        let Ok(file) = file.canonicalize() else {
            out.skipped += 1;
            continue;
        };
        if !seen.insert(file.clone()) {
            continue;
        }
        if file.is_dir() {
            let Ok(entries) = file.read_dir() else {
                out.skipped += 1;
                continue;
            };
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if let Ok(ty) = entry.file_type()
                    && (ty.is_dir() || (ty.is_file() && supported(&entry.path())))
                {
                    todo.push(entry.path());
                }
            }
        } else if supported(&file) && file.is_file() {
            match indexed_track(&file, &mut previous, &mut index, &mut changed) {
                Some(t) => out.tracks.push(t),
                None => out.skipped += 1,
            }
        } else {
            out.skipped += 1;
        }
    }
    if (changed || !previous.is_empty())
        && let Some(cache) = cache
        && let Ok(json) = serde_json::to_vec(&index)
        && json.len() <= 64 * 1024 * 1024
    {
        let _ = crate::fsutil::write_atomic(cache, &json, crate::fsutil::Access::Private);
    }
    out.tracks.sort_by_cached_key(|t| {
        (
            t.album.to_lowercase(),
            t.disc_number,
            t.track_number,
            t.title.to_lowercase(),
            t.uri.clone(),
        )
    });
    out.keys = super::rank::LocalIndex::new(&out.tracks);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_is_ordered_and_does_not_expand_directories() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/audio");
        let tracks = selected(vec![
            dir.join("short.mp3"),
            dir.clone(),
            dir.join("README.md"),
            dir.join("short.flac"),
        ]);
        assert_eq!(tracks.len(), 2);
        assert!(tracks[0].uri.ends_with("short.mp3"));
        assert!(tracks[1].uri.ends_with("short.flac"));
    }

    #[test]
    fn rejects_foreign_and_non_music_paths() {
        assert!(path("https://example.org/song.mp3").is_none());
        assert!(path("file://remote/share/song.mp3").is_none());
        assert!(path("file:///etc/passwd").is_none());
        assert!(artwork("folder:file:///etc/passwd").is_none());
    }
    #[test]
    fn optional_codecs_use_a_fixed_local_demuxer() {
        assert_eq!(external_format(Path::new("disk/WAVE.WAV")), Some("wav"));
        assert_eq!(external_format(Path::new("look.m3u8")), None);
        let (Some(ffmpeg), Some(_)) = (
            super::super::helpers::ffmpeg(),
            super::super::helpers::ffprobe(),
        ) else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        for ext in ["wav", "m4a", "aac", "opus", "aiff"] {
            let path = tmp.path().join(format!("Исполнитель - Музыка.{ext}"));
            let ok = std::process::Command::new(ffmpeg)
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=550:duration=0.25",
                ])
                .arg(&path)
                .output()
                .unwrap();
            if !ok.status.success() {
                continue;
            } // Some FFmpeg builds ship only decoders.
            let song = load_tags(&path)
                .and_then(|tags| track(&path, tags))
                .unwrap_or_else(|| panic!("failed to probe {ext}"));
            assert_eq!(song.title, "Музыка");
            assert_eq!(song.artists, "Исполнитель");
            assert!((200..=400).contains(&song.duration_ms));
        }
    }

    #[test]
    fn reuses_unchanged_tags_and_detects_modified_files_and_folder_art() {
        let tmp = tempfile::tempdir().unwrap();
        let music = tmp.path().join("music");
        std::fs::create_dir(&music).unwrap();
        let file = music.join("song.mp3");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/audio/short.mp3"),
            &file,
        )
        .unwrap();
        let cache = tmp.path().join("tags.json");
        let run = || indexed_scan(vec![music.clone()], Some(&cache));
        let initial = run();
        let mut saved: Index = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        assert_eq!(saved.len(), 1);
        assert!(
            initial.tracks[0]
                .image_url
                .as_ref()
                .unwrap()
                .starts_with("sleeve:")
        );
        saved.values_mut().next().unwrap().tags.title = "cached".into();
        std::fs::write(&cache, serde_json::to_vec(&saved).unwrap()).unwrap();
        std::fs::write(music.join("cover.jpg"), b"art").unwrap();
        let again = run();
        assert_eq!(again.tracks[0].title, "cached");
        assert!(
            again.tracks[0]
                .image_url
                .as_ref()
                .unwrap()
                .starts_with("folder:")
        );
        std::fs::write(&file, b"broken").unwrap();
        assert!(run().tracks.is_empty());
        std::fs::write(&cache, b"{broken").unwrap();
        assert_eq!(run().skipped, 1);
    }

    #[test]
    fn bad_tracks_do_not_break_directory_walk() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("broken.MP3"), b"broken").unwrap();
        std::fs::write(tmp.path().join("book.txt"), b"ignore").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path(), tmp.path().join("loop")).unwrap();
        let scanned = scan(vec![tmp.path().into(), tmp.path().into()]);
        assert_eq!(scanned.skipped, 1);
        assert!(scanned.tracks.is_empty());
    }
}
