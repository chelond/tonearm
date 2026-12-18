//! An alternative public recording for an online track that failed to start.
//! Never send local metadata, paths, links or provider identifiers as search text.
use super::{audius, folded, helpers, music};
use crate::library::{SearchKind, TrackItem};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Provider {
    Audius,
    Music,
}

impl Provider {
    fn other(uri: &str) -> Option<Self> {
        if music::track_id(uri).is_some() {
            Some(Self::Audius)
        } else if audius::stream_url(uri).is_some() {
            Some(Self::Music)
        } else {
            None
        }
    }
}

fn clean(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty()
        && s.len() <= 256
        && !s.contains(['/', '\\'])
        && !s.chars().any(char::is_control)
        && !s.starts_with("file:")
}

fn same_recording(t: &TrackItem, title: &str, artist: &str, duration: u32) -> bool {
    t.playable
        && !t.explicit
        && t.duration_ms > 0
        && duration > 0
        && duration.abs_diff(t.duration_ms) <= 2000
        && folded(t.title.trim()) == folded(title.trim())
        && folded(t.artists.trim()) == folded(artist.trim())
}

pub(crate) fn query(title: &str, artist: &str) -> Option<String> {
    (clean(title) && clean(artist)).then(|| format!("{artist} {title}"))
}

// Only resolve a recording on playback. Never fall back to the first search
// hit, a different artist, or a substantially different length.
pub(crate) fn matching<'a>(
    tracks: &'a [TrackItem],
    title: &str,
    artist: &str,
    duration: u32,
) -> Option<&'a TrackItem> {
    let normalize = |s: &str| folded(&s.split_whitespace().collect::<Vec<_>>().join(" "));
    let (title, artist) = (normalize(title), normalize(artist));
    if title.is_empty() || artist.is_empty() {
        return None;
    }
    tracks
        .iter()
        .filter(|t| {
            t.playable
                && (duration == 0 || t.duration_ms == 0 || duration.abs_diff(t.duration_ms) <= 3000)
                && normalize(&t.title) == title
                && normalize(&t.artists) == artist
        })
        .min_by_key(|t| {
            let delta = if duration == 0 {
                0
            } else {
                duration.abs_diff(t.duration_ms)
            };
            (t.duration_ms == 0, delta)
        })
}

pub async fn public_recording(title: &str, artist: &str, duration: u32) -> Option<TrackItem> {
    let q = query(title, artist)?;
    let seek = async {
        if helpers::can_stream_music()
            && let Ok(results) = music::Music::new().search(&q).await
            && let Some(track) = matching(&results.tracks, title, artist, duration)
        {
            return Some(track.clone());
        }
        let results = audius::Api::new()
            .search(&q, Some(SearchKind::Track), 0)
            .await
            .ok()?;
        matching(&results.tracks, title, artist, duration).cloned()
    };
    tokio::time::timeout(Duration::from_secs(10), seek)
        .await
        .ok()
        .flatten()
}

pub async fn find(
    uri: &str,
    title: &str,
    artist: &str,
    duration: u32,
) -> Option<(Provider, String)> {
    let other = Provider::other(uri)?;
    if duration == 0 || !clean(title) || !clean(artist) {
        return None;
    }
    let query = format!("{artist} {title}");
    let search = async {
        match other {
            Provider::Audius => audius::Api::new()
                .search(&query, Some(SearchKind::Track), 0)
                .await
                .ok(),
            Provider::Music if helpers::can_stream_music() => {
                music::Music::new().search(&query).await.ok()
            }
            Provider::Music => None,
        }
    };
    let results = tokio::time::timeout(Duration::from_secs(6), search)
        .await
        .ok()??;
    results
        .tracks
        .into_iter()
        .filter(|t| same_recording(t, title, artist, duration))
        .min_by_key(|t| t.duration_ms.abs_diff(duration))
        .map(|t| (other, t.uri))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_public_ids_and_plain_metadata_are_eligible() {
        assert_eq!(Provider::other("file:///private/song.mp3"), None);
        assert_eq!(Provider::other("music:track:../x"), None);
        assert_eq!(Provider::other("audius:track:abc"), Some(Provider::Music));
        assert_eq!(
            Provider::other("music:track:abcdefghijk"),
            Some(Provider::Audius)
        );
        for text in [
            "",
            "/tmp/file.flac",
            "https://example.com",
            "C:\\music",
            "x\ny",
        ] {
            assert!(!clean(text));
        }
    }

    #[test]
    fn cross_catalog_matching_prefers_duration_or_provider_ranking() {
        let track = |duration_ms| TrackItem {
            title: "Тёмный   лес".into(),
            artists: "Свет".into(),
            playable: true,
            duration_ms,
            ..Default::default()
        };
        let rows = [track(190_000), track(188_000), track(100_000)];
        let best = |ms| matching(&rows, "Темный лес", "свет", ms);
        assert_eq!(best(187_000), Some(&rows[1]));
        assert_eq!(best(0), Some(&rows[0]));
        assert_eq!(best(180_000), None);
        assert_eq!(matching(&rows, "Темный лес", "Другой", 190_000), None);
    }

    #[test]
    fn reject_other_artists_versions_and_uncertain_durations() {
        let mut t = TrackItem {
            title: "Озёра".into(),
            artists: "Свет".into(),
            duration_ms: 181_000,
            playable: true,
            ..Default::default()
        };
        assert!(same_recording(&t, "озера", "СВЕТ", 180_000));
        assert!(!same_recording(&t, "Озёра live", "Свет", 180_000));
        assert!(!same_recording(&t, "Озёра", "Луна", 180_000));
        assert!(!same_recording(&t, "Озёра", "Свет", 175_000));
        assert!(!same_recording(&t, "Озёра", "Свет", 0));
        t.explicit = true;
        assert!(!same_recording(&t, "Озёра", "Свет", 180_000));
    }
}
