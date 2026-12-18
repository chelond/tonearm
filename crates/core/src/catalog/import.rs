//! Read only music metadata. Never extract archives, open embedded URLs or
//! interpret imported fields as local paths, command arguments or credentials.
use super::{Library, folded, playlists::Playlist};
use crate::library::{CollectionKind, Tile, TrackItem};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::PathBuf,
};

type Result<T> = std::result::Result<T, String>;
const MAX_BYTES: u64 = 48 * 1024 * 1024;
const MAX_TRACKS: usize = 100_000;
const LIMIT: &str = "Слишком большой импорт. Разделите его на несколько файлов.";
const BAD: &str = "Не удалось прочитать выгрузку. Выберите ZIP или JSON Spotify либо CSV с названием и исполнителем.";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Batch {
    pub(crate) favorites: Vec<TrackItem>,
    lists: Vec<List>,
    pins: Vec<Tile>,
    pub(crate) skipped: usize,
    size: usize,
    unnamed_ids: HashMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct List {
    name: String,
    origin: String,
    tracks: Vec<TrackItem>,
}

fn normalized(s: &str) -> String {
    folded(&s.split_whitespace().collect::<Vec<_>>().join(" "))
}

pub(super) fn key(parts: &[&str]) -> String {
    let text = parts
        .iter()
        .map(|s| normalized(s))
        .collect::<Vec<_>>()
        .join("\0");
    let hash = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    format!(
        "{:032x}",
        u128::from_be_bytes(hash.as_ref()[..16].try_into().unwrap())
    )
}

fn spotify_uri(raw: &str, kind: &str) -> Option<String> {
    let raw = raw.trim();
    let id = raw
        .strip_prefix(&format!("spotify:{kind}:"))
        .or_else(|| raw.strip_prefix(&format!("https://open.spotify.com/{kind}/")))?
        .split(['?', '#'])
        .next()?;
    (id.len() == 22 && id.bytes().all(|c| c.is_ascii_alphanumeric()))
        .then(|| format!("spotify:{kind}:{id}"))
}

fn field<'a>(v: &'a Value, names: &[&str]) -> &'a str {
    names
        .iter()
        .find_map(|k| v[*k].as_str())
        .unwrap_or_default()
        .trim()
}

fn song(title: &str, artists: &str, album: &str, uri: &str, ms: u32) -> Option<TrackItem> {
    let (title, artists, album) = (title.trim(), artists.trim(), album.trim());
    if title.is_empty()
        || artists.is_empty()
        || [title, artists, album]
            .iter()
            .any(|x| x.len() > 1024 || x.chars().any(char::is_control))
    {
        return None;
    }
    let uri = spotify_uri(uri, "track")
        .unwrap_or_else(|| format!("import:track:{}", key(&[artists, title, album])));
    Some(TrackItem {
        uri,
        title: title.into(),
        artists: artists.into(),
        album: album.into(),
        duration_ms: ms,
        playable: true,
        ..Default::default()
    })
}

impl Batch {
    pub(crate) fn list(
        &mut self,
        origin: String,
        name: &str,
        tracks: Vec<TrackItem>,
    ) -> Result<()> {
        self.size += tracks.len();
        if self.size + self.favorites.len() > MAX_TRACKS || self.lists.len() >= 2000 {
            return Err(LIMIT.into());
        }
        let name = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(80)
            .collect::<String>();
        if name.is_empty() || tracks.is_empty() {
            self.skipped += 1;
            return Ok(());
        }
        self.lists.push(List {
            name,
            origin,
            tracks,
        });
        Ok(())
    }

    fn json(&mut self, text: &str) -> Result<()> {
        let v: Value = serde_json::from_str(text).map_err(|_| BAD)?;
        let parse = |v: &Value| {
            song(
                field(v, &["trackName", "track", "title"]),
                field(v, &["artistName", "artist"]),
                field(v, &["albumName", "album"]),
                field(v, &["trackUri", "uri"]),
                v["durationMs"]
                    .as_u64()
                    .and_then(|n| n.try_into().ok())
                    .unwrap_or(0),
            )
        };
        for t in v["tracks"].as_array().into_iter().flatten() {
            if let Some(t) = parse(t) {
                self.favorites.push(t);
            } else {
                self.skipped += 1;
            }
        }
        for list in v["playlists"].as_array().into_iter().flatten() {
            let name = field(list, &["name"]);
            let mut tracks = vec![];
            for row in list["items"].as_array().into_iter().flatten() {
                if let Some(t) = parse(&row["track"]) {
                    tracks.push(t);
                } else {
                    self.skipped += 1;
                }
            }
            let origin = spotify_uri(field(list, &["uri", "playlistUri"]), "playlist")
                .unwrap_or_else(|| {
                    // Account exports can omit the playlist ID. Keep same-name
                    // lists distinct while retaining stable keys on re-import.
                    let base = format!("spotify:list:{}", key(&[name]));
                    let n = self.unnamed_ids.entry(base.clone()).or_default();
                    *n += 1;
                    if *n == 1 { base } else { format!("{base}:{n}") }
                });
            self.list(origin, name, tracks)?;
        }
        for (array, prefix, kind) in [
            ("albums", "album", CollectionKind::Album),
            ("artists", "artist", CollectionKind::Artist),
        ] {
            for item in v[array].as_array().into_iter().flatten() {
                let name = field(item, &["name", prefix]);
                if let Some(uri) = spotify_uri(field(item, &["uri"]), prefix)
                    && !name.is_empty()
                    && name.len() <= 1024
                {
                    self.pins.push(Tile {
                        uri,
                        kind,
                        title: name.to_string(),
                        subtitle: if kind == CollectionKind::Album {
                            field(item, &["artist"]).into()
                        } else {
                            "Spotify".into()
                        },
                        image_url: None,
                    });
                } else {
                    self.skipped += 1;
                }
            }
        }
        Ok(())
    }

    fn csv(&mut self, text: &str, filename: &str) -> Result<()> {
        let header = text.lines().next().ok_or(BAD)?;
        let sep = [',', ';', '\t']
            .into_iter()
            .max_by_key(|s| header.matches(*s).count())
            .unwrap();
        let mut rows = Csv {
            text: text.chars().peekable(),
            sep,
        };
        let columns = rows
            .next_row()?
            .ok_or(BAD)?
            .into_iter()
            .map(|v| normalized(&v))
            .collect::<Vec<_>>();
        let col = |names: &[&str]| columns.iter().position(|v| names.contains(&v.as_str()));
        let title = col(&[
            "track name",
            "name",
            "track",
            "title",
            "song",
            "track title",
            "название",
            "трек",
        ])
        .ok_or("В CSV нет столбца Title или Track Name.")?;
        let artist = col(&[
            "artist name(s)",
            "artist name",
            "artist(s)",
            "artist",
            "artists",
            "исполнитель",
            "исполнители",
        ])
        .ok_or("В CSV нет столбца Artist.")?;
        let album = col(&["album name", "album", "альбом"]);
        let uri = col(&["track uri", "spotify uri", "uri", "track url"]);
        let playlist = col(&["playlist name", "playlist", "плейлист"]);
        let duration = col(&["duration (ms)", "duration_ms", "duration ms"]);
        let mut lists = Vec::<(String, Vec<TrackItem>)>::new();
        let mut positions = HashMap::<String, usize>::new();
        let mut count = 0;
        while let Some(row) = rows.next_row()? {
            if row.iter().all(|s| s.trim().is_empty()) {
                continue;
            }
            let get = |i: Option<usize>| i.and_then(|i| row.get(i)).map(|s| s.trim()).unwrap_or("");
            let name = match get(playlist) {
                "" => filename,
                s => s,
            };
            if name.len() > 1024 || lists.len() > 2000 || count >= MAX_TRACKS {
                return Err(LIMIT.into());
            }
            let Some(t) = song(
                get(Some(title)),
                get(Some(artist)),
                get(album),
                get(uri),
                get(duration).parse().unwrap_or_default(),
            ) else {
                self.skipped += 1;
                continue;
            };
            let idx = *positions.entry(name.into()).or_insert_with(|| {
                lists.push((name.into(), vec![]));
                lists.len() - 1
            });
            lists[idx].1.push(t);
            count += 1;
        }
        for (name, tracks) in lists {
            self.list(format!("csv:{}", key(&[&name])), &name, tracks)?;
        }
        Ok(())
    }

    fn read(&mut self, input: impl Read, name: &str, left: &mut u64) -> Result<()> {
        let mut data = Vec::new();
        input
            .take(*left + 1)
            .read_to_end(&mut data)
            .map_err(|_| BAD)?;
        *left = left.checked_sub(data.len() as u64).ok_or(LIMIT)?;
        let text = std::str::from_utf8(&data)
            .map_err(|_| "Нужен файл в кодировке UTF-8.")?
            .trim_start_matches('\u{feff}');
        if name.to_ascii_lowercase().ends_with(".csv") {
            self.csv(text, &name[..name.len() - 4])?;
        } else {
            self.json(text)?;
        }
        if self.favorites.len() + self.size + self.pins.len() > MAX_TRACKS {
            return Err(LIMIT.into());
        }
        Ok(())
    }
}

struct Csv<'a> {
    text: std::iter::Peekable<std::str::Chars<'a>>,
    sep: char,
}
impl Csv<'_> {
    fn next_row(&mut self) -> Result<Option<Vec<String>>> {
        if self.text.peek().is_none() {
            return Ok(None);
        }
        let mut row = vec![];
        let mut cell = String::new();
        let mut quoted = false;
        while let Some(ch) = self.text.next() {
            if ch == '"' {
                if quoted && self.text.peek() == Some(&'"') {
                    self.text.next();
                    cell.push('"');
                } else if quoted || cell.is_empty() {
                    quoted = !quoted;
                } else {
                    cell.push(ch);
                }
            } else if !quoted && ch == self.sep {
                if row.len() >= 512 {
                    return Err(LIMIT.into());
                }
                row.push(std::mem::take(&mut cell));
            } else if !quoted && matches!(ch, '\n' | '\r') {
                if ch == '\r' && self.text.peek() == Some(&'\n') {
                    self.text.next();
                }
                break;
            } else {
                cell.push(ch);
            }
        }
        if quoted {
            return Err("В CSV не закрыты кавычки.".into());
        }
        row.push(cell);
        Ok(Some(row))
    }
}

pub fn files(paths: Vec<PathBuf>) -> Result<Batch> {
    if paths.len() > 256 {
        return Err(LIMIT.into());
    }
    let mut batch = Batch::default();
    let mut left = MAX_BYTES;
    for path in paths {
        let name = path.file_name().and_then(|s| s.to_str()).ok_or(BAD)?;
        if !path.is_file() {
            return Err("Выберите файл выгрузки.".into());
        }
        let f = std::fs::File::open(&path).map_err(|_| "Не удалось открыть выбранный файл.")?;
        if name.to_ascii_lowercase().ends_with(".zip") {
            let mut zip = zip::ZipArchive::new(f).map_err(|_| BAD)?;
            if zip.len() > 5000 {
                return Err(LIMIT.into());
            }
            for i in 0..zip.len() {
                let entry = zip.by_index(i).map_err(|_| BAD)?;
                let leaf = entry
                    .name()
                    .map_err(|_| BAD)?
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if leaf.ends_with(".json")
                    && (leaf.starts_with("playlist")
                        || leaf == "yourlibrary.json"
                        || leaf == "your_library.json")
                {
                    batch.read(entry, &leaf, &mut left)?;
                }
            }
        } else {
            batch.read(f, name, &mut left)?;
        }
    }
    Ok(batch)
}

// Exact provider IDs win. A recording with only metadata can later be
// upgraded to its real ID, without replacing an existing playlist or name.
fn append(rows: &mut Vec<TrackItem>, tracks: Vec<TrackItem>) -> usize {
    let n = rows.len();
    let mut ids: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(i, t)| (t.uri.clone(), i))
        .collect();
    let mut metadata: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(i, t)| (key(&[&t.artists, &t.title, &t.album]), i))
        .collect();
    for t in tracks {
        if t.uri.is_empty() || t.title.trim().is_empty() {
            continue;
        }
        let k = key(&[&t.artists, &t.title, &t.album]);
        let same_recording = || {
            let &i = metadata.get(&k)?;
            let old = &rows[i];
            // Distinct IDs from the same provider can be different editions.
            // Never merge a local file into a streaming entry by metadata alone.
            (old.uri.split(':').next() != t.uri.split(':').next()
                && !old.uri.starts_with("file:")
                && !t.uri.starts_with("file:")
                && (old.duration_ms == 0
                    || t.duration_ms == 0
                    || old.duration_ms.abs_diff(t.duration_ms) <= 3000))
                .then_some(i)
        };
        if let Some(i) = ids.get(&t.uri).copied().or_else(same_recording) {
            let old = &mut rows[i];
            if old.uri.starts_with("import:") && !t.uri.starts_with("import:") {
                ids.remove(&old.uri);
                old.uri.clone_from(&t.uri);
                ids.insert(t.uri.clone(), i);
            }
            if old.duration_ms == 0 {
                old.duration_ms = t.duration_ms;
            }
            if old.image_url.is_none() {
                old.image_url = t.image_url;
            }
            continue;
        }
        ids.insert(t.uri.clone(), rows.len());
        metadata.insert(k, rows.len());
        rows.push(t);
    }
    rows.len() - n
}

impl Library {
    pub(super) fn merge(&mut self, batch: Batch) -> Result<String> {
        if batch.favorites.len() + batch.size + batch.pins.len() > MAX_TRACKS {
            return Err(LIMIT.into());
        }
        if batch.favorites.is_empty() && batch.lists.is_empty() && batch.pins.is_empty() {
            return Err("Не найдено треков или плейлистов. Выберите YourLibrary.json, Playlist1.json, ZIP Spotify или CSV.".into());
        }
        let liked = append(&mut self.favorites, batch.favorites);
        let mut tracks = 0;
        let mut added = 0;
        let mut pins: HashSet<_> = self.pins.iter().map(|t| t.uri.clone()).collect();
        let n = self.pins.len();
        self.pins.extend(
            batch
                .pins
                .into_iter()
                .filter(|t| pins.insert(t.uri.clone())),
        );
        for list in batch.lists {
            let index = self
                .lists
                .iter()
                .position(|l| l.origin.as_deref() == Some(&list.origin));
            let idx = if let Some(i) = index {
                i
            } else {
                self.last_id = self.last_id.checked_add(1).ok_or(LIMIT)?;
                self.lists.push(Playlist {
                    uri: format!("mix:{}", self.last_id),
                    name: list.name,
                    origin: Some(list.origin),
                    tracks: vec![],
                });
                added += 1;
                self.lists.len() - 1
            };
            tracks += append(&mut self.lists[idx].tracks, list.tracks);
        }
        let pinned = self.pins.len() - n;
        let mut message = if liked + tracks + added + pinned == 0 {
            "Медиатека уже актуальна.".into()
        } else {
            format!(
                "В любимые +{liked} · Плейлисты +{added} · Треки в них +{tracks} · Сохранённое +{pinned}"
            )
        };
        if batch.skipped > 0 {
            message.push_str(&format!(" · Пропущено {}", batch.skipped));
        }
        Ok(message)
    }
}

// Fold saved recordings into the same album/artist browser as local files.
// These links point at the local snapshot, never at another provider's API.
impl Library {
    pub(super) fn shelf(&self) -> Vec<TrackItem> {
        let mut seen = HashSet::new();
        self.favorites
            .iter()
            .chain(self.lists.iter().flat_map(|l| &l.tracks))
            .filter(|t| !t.uri.starts_with("file:") && seen.insert(&t.uri))
            .cloned()
            .map(|mut t| {
                shelf_links(&mut t);
                t
            })
            .collect()
    }
}

pub(super) fn shelf_links(t: &mut TrackItem) {
    if t.uri.starts_with("file:") {
        return;
    }
    t.artist_uri =
        (!t.artists.is_empty()).then(|| format!("local:artist:shared-{}", key(&[&t.artists])));
    t.album_uri = (!t.album.is_empty())
        .then(|| format!("local:album:shared-{}", key(&[&t.artists, &t.album])));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    const ID: &str = "spotify:track:0123456789ABCDEFGHIJKL";
    const TRACKS: &str = r#"{"tracks":[{"track":"Туман","artist":"Луна","album":"Море","uri":"spotify:track:0123456789ABCDEFGHIJKL"}],"artists":[{"name":"Луна","uri":"spotify:artist:0123456789ABCDEFGHIJKL"}]}"#;
    const LISTS: &str = r#"{"playlists":[{"name":"Утро","items":[{"track":{"trackName":"Туман","artistName":"Луна","albumName":"Море","trackUri":"spotify:track:0123456789ABCDEFGHIJKL"}},{"episode":{"name":"подкаст"}}]}]}"#;
    #[test]
    fn spotify_zip_only_reads_music_and_preserves_local_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.zip");
        let mut archive = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (file, contents) in [
            ("Spotify Account Data/YourLibrary.json", TRACKS),
            ("Spotify Account Data/Playlist1.json", LISTS),
            ("Userdata.json", "unrelated private data"),
            ("StreamingHistory_music_0.json", "invalid"),
        ] {
            archive
                .start_file(file, zip::write::SimpleFileOptions::default())
                .unwrap();
            archive.write_all(contents.as_bytes()).unwrap();
        }
        archive.finish().unwrap();
        let batch = files(vec![path]).unwrap();
        assert_eq!(batch.skipped, 1);
        let mut db = Library::default();
        db.merge(batch.clone()).unwrap();
        assert_eq!(db.favorites[0].uri, ID);
        assert_eq!(db.pins.len(), 1);
        db.lists[0].name = "Мой список".into();
        db.lists[0].tracks.push(TrackItem {
            uri: "file:///a.mp3".into(),
            ..Default::default()
        });
        let data = dir.path().join("collection.json");
        db.save(&data).unwrap();
        let mut db = Library::load(&data).unwrap();
        db.merge(batch).unwrap();
        assert_eq!(db.favorites.len(), 1);
        assert_eq!(db.lists.len(), 1);
        assert_eq!(db.lists[0].name, "Мой список");
        assert_eq!(db.lists[0].tracks.len(), 2);
        assert_eq!(db.shelf().len(), 1);
    }
    #[test]
    fn csv_supports_bom_quoted_fields_multiple_lists_and_never_opens_paths() {
        let csv = "\u{feff}Title;Artist;Playlist;URI;Duration (ms)\r\n\"Song; \"\"One\"\"\";Ada;Mix;file:///secret.mp3;13000\r\nNext;Artist;Other;https://open.spotify.com/track/0123456789ABCDEFGHIJKL?x=y;0";
        let mut b = Batch::default();
        let mut left = MAX_BYTES;
        b.read(csv.as_bytes(), "demo.csv", &mut left).unwrap();
        assert_eq!(b.lists.len(), 2);
        let t = &b.lists[0].tracks[0];
        assert_eq!(t.title, "Song; \"One\"");
        assert!(t.uri.starts_with("import:track:"));
        assert_eq!(t.duration_ms, 13000);
        assert_eq!(b.lists[1].tracks[0].uri, ID);
        assert!(b.csv("Title,Artist\n\"bad,quoted", "test").is_err());
    }
    #[test]
    fn preserve_distinct_editions_and_same_name_playlists() {
        let a = song("Маяк", "Свет", "Берег", ID, 190_000).unwrap();
        let other_id = "spotify:track:1123456789ABCDEFGHIJKL";
        let b = song("Маяк", "Свет", "Берег", other_id, 190_000).unwrap();
        let mut tracks = vec![a.clone()];
        assert_eq!(append(&mut tracks, vec![a.clone(), b]), 1);
        let mut long = a;
        long.uri = "nav:track:live".into();
        long.duration_ms = 270_000;
        assert_eq!(append(&mut tracks, vec![long]), 1);
        let mut db = Library::default();
        for _ in 0..2 {
            let mut batch = Batch::default();
            batch.json(LISTS).unwrap();
            batch.json(&LISTS.replace(ID, other_id)).unwrap();
            db.merge(batch).unwrap();
        }
        assert_eq!(db.lists.len(), 2);
        assert_eq!(db.lists[0].tracks[0].uri, ID);
        assert_eq!(db.lists[1].tracks[0].uri, other_id);
    }

    #[test]
    fn failed_import_is_bounded_and_does_not_replace_an_existing_collection() {
        let mut b = Batch::default();
        assert!(
            b.read(TRACKS.as_bytes(), "YourLibrary.json", &mut 16)
                .is_err()
        );
        let mut db = Library::default();
        db.favorites.push(song("Keep", "Me", "", "", 0).unwrap());
        assert!(db.merge(b).is_err());
        assert_eq!(db.favorites[0].title, "Keep");
    }
}
