//! Stable search ranking shared by the public catalogs. Preserve the service's
//! popularity order within a tier, especially for artist-only queries.
use crate::library::{SearchResults, TrackItem};
use std::collections::HashSet;

fn words(s: &str) -> String {
    super::folded(s)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build these once when scanning files, off the UI and async worker threads.
/// Searching a large collection should not reformat every tag on every key.
#[derive(Default)]
pub(super) struct LocalIndex(Vec<Names>);

struct Names {
    title: String,
    artist: String,
    album: String,
}

impl LocalIndex {
    pub fn new(tracks: &[TrackItem]) -> Self {
        Self(
            tracks
                .iter()
                .map(|track| Names {
                    title: words(&track.title),
                    artist: words(&track.artists),
                    album: words(&track.album),
                })
                .collect(),
        )
    }

    pub fn matches(&self, query: &str) -> impl Iterator<Item = usize> {
        let q = words(query);
        let tokens: Vec<_> = q.split_whitespace().collect();
        // Keep the original album/disc/track ordering within each relevance
        // tier. Page the ordered results so an exact hit can never be hidden
        // behind the first 48 partial matches.
        let mut tiers: [Vec<usize>; 5] = Default::default();
        if !tokens.is_empty() {
            for (i, t) in self.0.iter().enumerate() {
                let tier = if t.artist == q || t.title == q {
                    0
                } else if t.album == q {
                    1
                } else if t.artist.starts_with(&q) || t.title.starts_with(&q) {
                    2
                } else if tokens
                    .iter()
                    .all(|word| t.title.contains(word) || t.artist.contains(word))
                {
                    3
                } else if tokens.iter().all(|word| {
                    t.title.contains(word) || t.artist.contains(word) || t.album.contains(word)
                }) {
                    4
                } else {
                    continue;
                };
                tiers[tier].push(i);
            }
        }
        tiers.into_iter().flatten()
    }
}

fn version(title: &str, query: &str) -> bool {
    const VERSIONS: &[&str] = &[
        "remix",
        "rmx",
        "кавер",
        "ремикс",
        "cover",
        "karaoke",
        "караоке",
        "slowed",
        "reverb",
        "nightcore",
        "sped up",
        "instrumental",
        "инструментал",
        "mashup",
        "mash up",
        "bootleg",
        "tribute",
        "перевод",
        "live",
        "acoustic",
    ];
    let contains = |text: &str, term: &str| {
        text.match_indices(term).any(|(i, _)| {
            (i == 0 || text[..i].ends_with(' '))
                && (i + term.len() == text.len() || text[i + term.len()..].starts_with(' '))
        })
    };
    VERSIONS
        .iter()
        .any(|k| contains(title, k) && !contains(query, k))
}

fn score(t: &TrackItem, q: &str, artist_id: Option<&str>) -> i32 {
    let title = words(&t.title);
    let artist = words(&t.artists);
    let both = format!("{artist} {title}");
    let reversed = format!("{title} {artist}");
    let mut value = if artist_id.is_some() && artist_id == t.artist_uri.as_deref() {
        1650
    } else if q == both || q == reversed {
        1600
    } else if q == title {
        1500
    } else if q == artist {
        1400
    } else if title.starts_with(q) || artist.starts_with(q) {
        950
    } else if both.contains(q) || reversed.contains(q) {
        850
    } else if q.split_whitespace().all(|w| both.contains(w)) {
        800
    } else if words(&t.album).contains(q) {
        400
    } else {
        0
    };
    if version(&title, q) {
        value -= 450;
    }
    if (1..25_000).contains(&t.duration_ms) && q != title {
        value -= 100;
    }
    value
}

// Prefer the local copy for close matches. Preserve separate files, unknown
// durations and labelled versions. The single-source filters expose all copies.
pub(super) fn combined(results: &mut SearchResults, query: &str) {
    let q = words(query);
    let mut seen = std::collections::HashMap::<_, Vec<(&str, u32)>>::new();
    results.tracks.retain(|t| {
        if t.duration_ms == 0 || t.title.trim().is_empty() || t.artists.trim().is_empty() {
            return true;
        }
        let source = if t.uri.starts_with("file:") {
            "file"
        } else if t.uri.starts_with("music:") {
            "music"
        } else {
            "audius"
        };
        let key = (
            super::folded(t.artists.trim()),
            super::folded(t.title.trim()),
        );
        let matches = seen.entry(key).or_default();
        if matches
            .iter()
            .any(|&(s, d)| s != source && d.abs_diff(t.duration_ms) <= 2000)
        {
            return false;
        }
        matches.push((source, t.duration_ms));
        true
    });
    results
        .tracks
        .sort_by_cached_key(|t| std::cmp::Reverse(score(t, &q, None)));
    for tiles in [
        &mut results.artists,
        &mut results.albums,
        &mut results.playlists,
    ] {
        tiles.sort_by_cached_key(|t| {
            let title = words(&t.title);
            (title != q, !title.starts_with(&q), !title.contains(&q))
        });
    }
}

pub(super) fn rank(results: &mut SearchResults, query: &str, strict: bool) {
    let q = words(query);
    if q.is_empty() {
        return;
    }
    let mut seen = HashSet::new();
    let mut ids = HashSet::new();
    let artist_id = results
        .artists
        .iter()
        .find(|a| words(&a.title) == q)
        .map(|a| a.uri.as_str());
    let tracks = &mut results.tracks;
    tracks.sort_by_cached_key(|t| std::cmp::Reverse(score(t, &q, artist_id)));
    // A provider can correct spelling or localise an artist name. Keep such
    // results when there are no literal matches in its music catalog.
    if strict && tracks.iter().any(|t| score(t, &q, artist_id) >= 300) {
        tracks.retain(|t| score(t, &q, artist_id) > 0);
    }
    tracks
        .retain(|t| ids.insert(t.uri.clone()) && seen.insert((words(&t.artists), words(&t.title))));
    for tiles in [
        &mut results.artists,
        &mut results.albums,
        &mut results.playlists,
    ] {
        tiles.sort_by_cached_key(|t| {
            let name = words(&t.title);
            (name != q, !name.starts_with(&q), !name.contains(&q))
        });
        tiles.retain(|tile| ids.insert(tile.uri.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn song(title: &str, artist: &str) -> TrackItem {
        TrackItem {
            title: title.into(),
            artists: artist.into(),
            uri: format!("{artist}/{title}"),
            ..TrackItem::default()
        }
    }
    #[test]
    fn artist_query_prioritises_the_artist_and_excludes_irrelevant_hits() {
        let mut r = SearchResults {
            tracks: vec![
                song("Хаски – Седьмое октября Svansy Remix", "coming soon"),
                song("Хаски - Иуда", "автор загрузки"),
                song("правильный перевод", "другой канал"),
                song("Божья коровка", "Хаски"),
                song("Бог войны", "Хаски"),
                song("БОГ ВОЙНЫ", "Хаски"),
            ],
            ..Default::default()
        };
        rank(&mut r, " хаски ", true);
        assert_eq!(r.tracks[0].title, "Божья коровка");
        assert_eq!(r.tracks[1].title, "Бог войны");
        assert_eq!(r.tracks.len(), 4);
        assert!(r.tracks.last().unwrap().title.ends_with("Remix"));
        rank(&mut r, "ХАСКИ — Бог войны", true);
        assert_eq!(r.tracks[0].title, "Бог войны");
    }
    #[test]
    fn an_artist_match_includes_collaborations_and_preserves_provider_order() {
        use crate::library::{CollectionKind, Tile};
        let mut a = song("Alive", "Один, Два");
        a.artist_uri = Some("music:artist:UC1".into());
        let mut b = song("Небо", "Один");
        b.artist_uri.clone_from(&a.artist_uri);
        let mut results = SearchResults {
            tracks: vec![song("Один", "Другой"), a, b],
            artists: vec![Tile {
                uri: "music:artist:UC1".into(),
                kind: CollectionKind::Artist,
                title: "Один".into(),
                subtitle: String::new(),
                image_url: None,
            }],
            ..Default::default()
        };
        rank(&mut results, "один", false);
        assert_eq!(results.tracks[0].title, "Alive");
        assert_eq!(results.tracks[1].title, "Небо");
        assert!(version("song sped up", "song"));
        assert!(!version("recover", "song"));
    }
    #[test]
    fn respects_explicit_versions_and_provider_spelling_corrections() {
        let mut r = SearchResults {
            tracks: vec![song("Озёра", "Свет"), song("Озёра (Remix)", "Свет")],
            ..Default::default()
        };
        rank(&mut r, "озера remix", false);
        assert_eq!(r.tracks[0].title, "Озёра (Remix)");
        rank(&mut r, "Озера Свет", true);
        assert_eq!(r.tracks[0].title, "Озёра");
        rank(&mut r, "ozera", false);
        assert_eq!(r.tracks.len(), 2);
    }
}
