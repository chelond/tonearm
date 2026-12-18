//! An offline mix. No history, file names or artist names leave the device.
use super::folded;
use crate::library::TrackItem;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

const LIMIT: usize = 40;
type Candidate<'a> = ((bool, std::cmp::Reverse<usize>, u32), String, &'a TrackItem);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// Newest distinct plays first.
    pub recent: Vec<TrackItem>,
    pub current: String,
    /// The tail of the playing queue, newest last. Prefer fresh tracks,
    /// then reuse the oldest entries first in very small libraries.
    pub avoid: Vec<String>,
    pub seed: u64,
    pub discover: bool,
    pub stream_music: bool,
}

impl Request {
    pub(super) fn build(&self, files: &[TrackItem], favorites: &[TrackItem]) -> Vec<TrackItem> {
        let liked: HashSet<_> = favorites.iter().map(|t| t.uri.as_str()).collect();
        let heard: HashSet<_> = self.recent.iter().map(|t| t.uri.as_str()).collect();
        let recency: HashMap<_, _> = self
            .avoid
            .iter()
            .enumerate()
            .map(|(i, uri)| (uri.as_str(), i + 1))
            .collect();
        let mut affinity = HashMap::new();
        for t in favorites.iter().chain(&self.recent) {
            if !t.artists.is_empty() {
                *affinity.entry(folded(&t.artists)).or_insert(0_u32) += 1;
            }
        }
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        // Only the current scan can supply local tracks. A stale history item
        // must never bring back a removed folder or a missing file.
        let online = favorites.iter().chain(&self.recent).filter(|t| {
            t.uri.starts_with("audius:track:")
                || (self.stream_music && t.uri.starts_with("music:track:"))
        });
        for t in files.iter().chain(online) {
            if !t.playable || !seen.insert(t.uri.as_str()) {
                continue;
            }
            let artist = folded(&t.artists);
            let mut h = DefaultHasher::new();
            (self.seed, &t.uri).hash(&mut h);
            let known = heard.contains(t.uri.as_str());
            let mut score = (h.finish() % 100) as u32;
            score += affinity.get(&artist).copied().unwrap_or(0).min(5) * 12;
            if self.discover {
                if !known {
                    score += 200;
                }
            } else {
                if liked.contains(t.uri.as_str()) {
                    score += 75;
                }
                if known {
                    score += 25;
                }
            }
            let age = recency.get(t.uri.as_str()).copied().unwrap_or(0);
            let priority = (t.uri != self.current, std::cmp::Reverse(age), score);
            candidates.push((priority, artist, t));
        }
        // Keep a small reserve to avoid back-to-back songs by one artist.
        let order = |a: &Candidate<'_>, b: &Candidate<'_>| b.0.cmp(&a.0);
        if candidates.len() > LIMIT * 3 {
            candidates.select_nth_unstable_by(LIMIT * 3, order);
            candidates.truncate(LIMIT * 3);
        }
        candidates.sort_by(order);
        let mut mix = Vec::new();
        let mut last = String::new();
        while !candidates.is_empty() && mix.len() < LIMIT {
            let i = candidates
                .iter()
                .position(|(rank, artist, _)| {
                    rank.0 && rank.1 == candidates[0].0.1 && *artist != last
                })
                .unwrap_or(0);
            let (_, artist, t) = candidates.remove(i);
            last = artist;
            mix.push(t.clone());
        }
        mix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn track(uri: &str, artist: &str) -> TrackItem {
        TrackItem {
            uri: uri.into(),
            artists: artist.into(),
            playable: true,
            ..Default::default()
        }
    }

    #[test]
    fn discovery_uses_the_live_scan_and_preserves_playable_favorites() {
        let a = track("file:a", "A");
        let b = track("file:b", "A");
        let c = track("audius:track:c", "B");
        let request = Request {
            recent: vec![a.clone(), track("file:gone", "C"), c.clone()],
            current: c.uri.clone(),
            avoid: vec![],
            seed: 1,
            discover: true,
            stream_music: false,
        };
        let mix = request.build(
            &[a.clone(), b.clone()],
            &[a, c, track("music:track:x", "X")],
        );
        assert_eq!(mix.len(), 3);
        assert_eq!(mix[0].uri, b.uri);
        assert_eq!(mix[2].uri, request.current);
    }

    #[test]
    fn mix_is_bounded_and_varies_artists_and_order() {
        let files = (0..100)
            .map(|i| track(&format!("file:{i}"), if i % 2 == 0 { "A" } else { "B" }))
            .collect::<Vec<_>>();
        let mut r = Request {
            recent: vec![],
            current: String::new(),
            avoid: vec![],
            seed: 0,
            discover: false,
            stream_music: true,
        };
        let mix = r.build(&files, &[]);
        assert_eq!(mix.len(), LIMIT);
        assert!(mix.windows(2).all(|p| p[0].artists != p[1].artists));
        r.seed += 1;
        assert_ne!(mix, r.build(&files, &[]));
        r.avoid = mix.iter().map(|t| t.uri.clone()).collect();
        let next = r.build(&files, &[]);
        assert!(next.iter().all(|t| !r.avoid.contains(&t.uri)));
    }
}
