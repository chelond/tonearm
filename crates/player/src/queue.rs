//! Play queue: a context (playlist, album, search results…) in play order, plus tracks the user
//! queued by hand, which play before the context continues. Pure logic, no I/O.

use std::collections::VecDeque;

use rand::Rng;
use rand::seq::SliceRandom;

use crate::RepeatMode;

/// Immutable metadata shared between the player, UI and resume snapshots.
/// Shuffling changes the index order, never these records.
pub type QueueContext = std::sync::Arc<[QueueItem]>;

/// Stable identifiers and display data only. Temporary streams stay in the decoder.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct QueueItem {
    pub uri: String,
    pub title: String,
    pub artists: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_uri: Option<String>,
    pub duration_ms: u32,
    /// Album cover, so the player bar can show it the moment the track is picked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
}

/// Actual play order of a bounded wave, including the current position.
/// A URI alone cannot identify the current occurrence in a small library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveCursor {
    pub id: u64,
    pub items: QueueContext,
    pub index: usize,
}

/// What the UI shows about the queue.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueueSnapshot {
    pub wave: Option<WaveCursor>,
    /// "Ночные маршруты", "Поиск: ночь"…
    pub context_name: String,
    /// The hand-queued tracks first, then the rest of the context.
    pub upcoming: Vec<QueueItem>,
    /// How many of `upcoming` were queued by hand.
    pub manual: usize,
    pub shuffle: bool,
    pub repeat: RepeatMode,
}

#[derive(Debug, Default)]
pub struct Queue {
    context: QueueContext,
    context_name: String,
    /// Play order: indices into `context` (identity, or shuffled).
    order: Vec<usize>,
    /// Position in `order` of the current (or last) context track.
    pos: Option<usize>,
    manual: VecDeque<QueueItem>,
    /// Set while a hand-queued track plays; the context position stays where it was.
    playing_manual: Option<QueueItem>,
    shuffle: bool,
    repeat: RepeatMode,
}

impl Queue {
    /// Starts a new context at `start`. Hand-queued tracks are kept.
    pub fn set_context(&mut self, items: impl Into<QueueContext>, start: usize, name: String) {
        self.set_context_with(items.into(), start, name, &mut rand::rng());
    }

    fn set_context_with(
        &mut self,
        items: QueueContext,
        start: usize,
        name: String,
        rng: &mut impl Rng,
    ) {
        let start = start.min(items.len().saturating_sub(1));
        self.context = items;
        self.context_name = name;
        self.playing_manual = None;
        self.order = (0..self.context.len()).collect();
        self.pos = (!self.context.is_empty()).then_some(start);
        if self.shuffle {
            self.reshuffle(rng);
        }
    }

    /// Extend only the exact context which started playback. Preserve the
    /// current song, skips, manual queue, and changes made during loading.
    pub(crate) fn extend_context(&mut self, previous: &QueueContext, items: QueueContext) {
        if !std::sync::Arc::ptr_eq(previous, &self.context)
            || items.len() <= previous.len()
            || !items.starts_with(previous)
        {
            return;
        }
        let first = self.order.len();
        self.order.extend(previous.len()..items.len());
        self.context = items;
        if self.shuffle {
            self.order[first..].shuffle(&mut rand::rng());
        }
    }

    pub(crate) fn wave_cursor(&self, id: u64) -> Option<WaveCursor> {
        Some(WaveCursor {
            id,
            index: self.pos?,
            items: self
                .order
                .iter()
                .map(|&i| self.context[i].clone())
                .collect(),
        })
    }

    /// Retain the last few songs for Previous and the exact unplayed tail,
    /// including user edits. The manual queue lives outside this window.
    pub(crate) fn append_wave(&mut self, mut batch: Vec<QueueItem>) {
        let Some(pos) = self.pos else { return };
        if batch.is_empty() {
            return;
        }
        let first = pos.saturating_sub(8);
        let mut window = self.order[first..]
            .iter()
            .map(|&i| self.context[i].clone())
            .collect::<Vec<_>>();
        let current = pos - first;
        // A tiny library needs at least four upcoming entries, or the next
        // snapshot would immediately trigger another background request.
        if self.shuffle {
            batch.shuffle(&mut rand::rng());
        }
        if let Some(last) = window.last()
            && let Some(i) = batch.iter().position(|t| t.uri != last.uri)
        {
            batch.rotate_left(i);
        }
        let count = batch
            .len()
            .max(5usize.saturating_sub(window.len() - current));
        window.extend(batch.iter().cycle().take(count).cloned());
        self.context = window.into();
        self.order = (0..self.context.len()).collect();
        self.pos = Some(current);
    }

    /// Shuffled order keeps the current track first, so turning shuffle on never skips it.
    fn reshuffle(&mut self, rng: &mut impl Rng) {
        if let Some(p) = self.pos {
            self.order.swap(0, p);
            self.order[1..].shuffle(rng);
            self.pos = Some(0);
        } else {
            self.order.shuffle(rng);
        }
    }

    #[must_use]
    pub fn current(&self) -> Option<&QueueItem> {
        self.playing_manual
            .as_ref()
            .or_else(|| self.context.get(self.order[self.pos?]))
    }

    /// Where `next` would go, without moving. `auto` is the end of a track (repeat-one applies).
    #[must_use]
    pub fn peek_next(&self, auto: bool) -> Option<&QueueItem> {
        if auto && self.repeat == RepeatMode::One {
            return self.current();
        }
        if let Some(m) = self.manual.front() {
            return Some(m);
        }
        self.next_pos().map(|p| &self.context[self.order[p]])
    }

    fn next_pos(&self) -> Option<usize> {
        let len = self.order.len();
        match self.pos {
            None if len > 0 => Some(0),
            None => None,
            Some(p) if p + 1 < len => Some(p + 1),
            Some(_) if self.repeat != RepeatMode::Off && len > 0 => Some(0),
            Some(_) => None,
        }
    }

    /// Moves to the next track. `None` at the end of the queue.
    pub fn next(&mut self, auto: bool) -> Option<QueueItem> {
        if auto && self.repeat == RepeatMode::One {
            return self.current().cloned();
        }
        if let Some(m) = self.manual.pop_front() {
            self.playing_manual = Some(m.clone());
            return Some(m);
        }
        self.playing_manual = None;
        let p = self.next_pos()?;
        self.pos = Some(p);
        self.current().cloned()
    }

    /// Moves to the previous context track (from a hand-queued one: back to the context track).
    pub fn prev(&mut self) -> Option<QueueItem> {
        if self.playing_manual.take().is_some() {
            return self.current().cloned();
        }
        let len = self.order.len();
        let p = match self.pos? {
            0 if self.repeat != RepeatMode::Off => len.checked_sub(1)?,
            0 => 0,
            p => p - 1,
        };
        self.pos = Some(p);
        self.current().cloned()
    }

    /// Plays the `index`-th entry of [`QueueSnapshot::upcoming`]: skips everything before it.
    /// A track of the context: the hand-queued tracks stay queued (they play after it).
    pub fn jump(&mut self, index: usize) -> Option<QueueItem> {
        if index < self.manual.len() {
            self.manual.drain(..index);
            return self.next(false);
        }
        let skip = index - self.manual.len();
        let start = self.pos;
        for _ in 0..=skip {
            match self.next_pos() {
                Some(p) => self.pos = Some(p),
                None => {
                    self.pos = start;
                    return None;
                }
            }
        }
        self.playing_manual = None;
        self.current().cloned()
    }

    pub fn add(&mut self, item: QueueItem) {
        self.manual.push_back(item);
    }

    /// Plays right after the current track.
    pub fn add_next(&mut self, item: QueueItem) {
        self.manual.push_front(item);
    }

    /// Removes the `index`-th entry of [`QueueSnapshot::upcoming`]: a hand-queued track, or one
    /// of the context's still ahead (skipped this time round; the page still lists it).
    pub fn remove_upcoming(&mut self, index: usize) {
        let m = self.manual.len();
        if index < m {
            self.manual.remove(index);
            return;
        }
        let start = self.pos.map_or(0, |p| p + 1);
        let at = start + index - m;
        if at < self.order.len() {
            self.order.remove(at);
        }
    }

    /// Moves to `uri` in the context if it is there.
    pub fn select(&mut self, uri: &str) -> bool {
        let Some(p) = self.order.iter().position(|&i| self.context[i].uri == uri) else {
            return false;
        };
        self.playing_manual = None;
        self.pos = Some(p);
        true
    }

    /// Drag and drop in the queue panel: moves entry `from` of [`QueueSnapshot::upcoming`] to
    /// `to`. Hand-queued tracks and the context are reordered each within its own part; a drop
    /// across the border lands at the border.
    pub fn move_upcoming(&mut self, from: usize, to: usize) {
        let m = self.manual.len();
        if from < m {
            let to = to.min(m - 1);
            if let Some(item) = self.manual.remove(from) {
                self.manual.insert(to, item);
            }
            return;
        }
        let start = self.pos.map_or(0, |p| p + 1);
        let (from, to) = (start + from - m, start + to.max(m) - m);
        if from >= self.order.len() {
            return;
        }
        let to = to.min(self.order.len() - 1);
        let entry = self.order.remove(from);
        self.order.insert(to, entry);
    }

    pub fn clear_manual(&mut self) {
        self.manual.clear();
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.set_shuffle_with(on, &mut rand::rng());
    }

    fn set_shuffle_with(&mut self, on: bool, rng: &mut impl Rng) {
        if on == self.shuffle {
            return;
        }
        self.shuffle = on;
        if on {
            self.reshuffle(rng);
        } else {
            let current = self.pos.map(|p| self.order[p]);
            self.order.sort_unstable();
            self.pos = current.and_then(|id| self.order.binary_search(&id).ok());
        }
    }

    #[must_use]
    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    #[must_use]
    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    #[must_use]
    pub fn snapshot(&self, limit: usize) -> QueueSnapshot {
        let mut upcoming: Vec<QueueItem> = self.manual.iter().take(limit).cloned().collect();
        let manual = upcoming.len();
        let start = self.pos.map_or(0, |p| p + 1);
        upcoming.extend(
            self.order
                .iter()
                .skip(start)
                .take(limit.saturating_sub(manual))
                .map(|&i| self.context[i].clone()),
        );
        QueueSnapshot {
            wave: None,
            context_name: self.context_name.clone(),
            upcoming,
            manual,
            shuffle: self.shuffle,
            repeat: self.repeat,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    #[test]
    fn rolling_wave_preserves_manual_queue_edits_and_bounds_history() {
        let mut q = Queue::default();
        q.set_context(items(40), 36, "wave".into());
        q.move_upcoming(2, 0);
        q.remove_upcoming(1);
        q.add_next(QueueItem {
            uri: "manual".into(),
            ..Default::default()
        });
        let before = q.snapshot(100);
        q.append_wave(items(40));
        let after = q.snapshot(100);
        assert!(after.upcoming.starts_with(&before.upcoming));
        assert_eq!(uri(q.current().cloned()), "36");
        assert_eq!(uri(q.next(false)), "manual");
        assert_eq!(uri(q.next(false)), "39");
        for _ in 0..100 {
            while q.snapshot(100).upcoming.len() > 3 {
                q.next(true);
            }
            q.append_wave(items(40));
            assert!(q.context.len() <= 52);
        }
    }

    #[test]
    fn tiny_wave_has_no_refill_loop_or_duplicate_at_the_boundary() {
        let mut q = Queue::default();
        q.set_context(items(2), 0, "wave".into());
        q.next(true);
        q.append_wave(items(2));
        let cursor = q.wave_cursor(9).unwrap();
        assert_eq!(cursor.id, 9);
        assert!(cursor.items.windows(2).all(|p| p[0].uri != p[1].uri));
        assert_eq!(q.snapshot(100).upcoming.len(), 4);
        q.set_context(items(1), 0, "wave".into());
        q.append_wave(items(1));
        assert_eq!(q.snapshot(100).upcoming.len(), 4);
    }

    #[test]
    fn move_reorders_within_each_part() {
        let mut q = Queue::default();
        q.set_context(items(5), 0, String::new());
        q.set_shuffle(false);
        q.add(QueueItem {
            uri: "m1".into(),
            ..QueueItem::default()
        });
        q.add(QueueItem {
            uri: "m2".into(),
            ..QueueItem::default()
        });
        let uris = |q: &Queue| -> Vec<String> {
            q.snapshot(10).upcoming.into_iter().map(|i| i.uri).collect()
        };
        q.move_upcoming(1, 0);
        assert_eq!(uris(&q)[..2], ["m2".to_owned(), "m1".to_owned()]);
        // context: 1 2 3 4 after the current 0; move "4" to the front of the context
        q.move_upcoming(5, 0);
        assert_eq!(
            uris(&q),
            [
                "m2",
                "m1",
                "spotify:track:4",
                "spotify:track:1",
                "spotify:track:2",
                "spotify:track:3"
            ]
        );
        q.move_upcoming(99, 99); // out of range: nothing happens
        assert_eq!(uris(&q).len(), 6);
    }

    fn items(n: usize) -> Vec<QueueItem> {
        (0..n)
            .map(|i| QueueItem {
                uri: format!("spotify:track:{i}"),
                ..QueueItem::default()
            })
            .collect()
    }

    fn uri(i: Option<QueueItem>) -> String {
        i.map(|i| i.uri.trim_start_matches("spotify:track:").to_owned())
            .unwrap_or_else(|| "-".into())
    }

    #[test]
    fn plays_through_and_stops_or_repeats() {
        let mut q = Queue::default();
        q.set_context(items(3), 1, "P".into());
        assert_eq!(uri(q.current().cloned()), "1");
        assert_eq!(uri(q.next(true)), "2");
        assert_eq!(uri(q.next(true)), "-");
        q.set_repeat(RepeatMode::All);
        assert_eq!(uri(q.next(true)), "0");
        assert_eq!(uri(q.prev()), "2");
        q.set_repeat(RepeatMode::One);
        assert_eq!(uri(q.next(true)), "2");
        assert_eq!(uri(q.next(false)), "0", "manual skip ignores repeat-one");
    }

    #[test]
    fn hand_queued_tracks_play_first_and_keep_context_position() {
        let mut q = Queue::default();
        q.set_context(items(3), 0, "P".into());
        q.add(QueueItem {
            uri: "spotify:track:x".into(),
            ..QueueItem::default()
        });
        let snap = q.snapshot(10);
        assert_eq!(snap.manual, 1);
        assert_eq!(snap.upcoming.len(), 3);
        assert_eq!(uri(q.peek_next(true).cloned()), "x");
        assert_eq!(uri(q.next(true)), "x");
        assert_eq!(uri(q.next(true)), "1");
        q.add(QueueItem {
            uri: "spotify:track:y".into(),
            ..QueueItem::default()
        });
        assert_eq!(uri(q.next(false)), "y");
        assert_eq!(uri(q.prev()), "1");
    }

    #[test]
    fn incoming_artist_songs_respect_queue_edits_and_ignore_a_new_context() {
        let mut q = Queue::default();
        let initial: QueueContext = items(4).into();
        q.set_context(initial.clone(), 1, "Артист".into());
        q.remove_upcoming(0);
        q.add(QueueItem {
            uri: "spotify:track:x".into(),
            ..QueueItem::default()
        });
        let more: QueueContext = items(6).into();
        q.extend_context(&initial, more.clone());
        assert_eq!(uri(q.current().cloned()), "1");
        assert_eq!(uri(q.next(false)), "x");
        assert_eq!(uri(q.next(false)), "3");
        assert_eq!(uri(q.next(false)), "4");
        q.set_shuffle(true);
        q.extend_context(&more, items(26).into());
        assert_eq!(uri(q.current().cloned()), "4");
        assert_eq!(q.snapshot(30).upcoming.len(), 24);
        q.set_context(items(4), 0, "Другая запись".into());
        q.extend_context(&initial, items(90).into());
        assert_eq!(q.snapshot(100).upcoming.len(), 3);
    }

    #[test]
    fn shuffle_keeps_current_and_visits_everything_once() {
        let mut rng = StdRng::seed_from_u64(7);
        let mut q = Queue::default();
        q.set_context(items(20), 5, "P".into());
        q.set_shuffle_with(true, &mut rng);
        assert_eq!(uri(q.current().cloned()), "5");
        let mut seen = vec![uri(q.current().cloned())];
        while let Some(t) = q.next(true) {
            seen.push(uri(Some(t)));
        }
        let mut sorted: Vec<usize> = seen.iter().map(|s| s.parse().unwrap()).collect();
        assert_ne!(sorted, (0..20).collect::<Vec<_>>(), "order is shuffled");
        sorted.sort_unstable();
        assert_eq!(sorted, (0..20).collect::<Vec<_>>());
        // Off again: continue in album order after the current track.
        q.set_shuffle_with(false, &mut rng);
        let cur: usize = uri(q.current().cloned()).parse().unwrap();
        assert_eq!(q.snapshot(50).upcoming.len(), 19 - cur);
    }

    #[test]
    fn removed_entry_stays_removed_across_shuffle_toggles() {
        let mut q = Queue::default();
        q.set_context(items(4), 0, String::new());
        q.remove_upcoming(0); // Remove 1, then advance to 2 (now at position 1).
        assert_eq!(uri(q.next(true)), "2");
        q.set_shuffle(true);
        let mut remaining = q.snapshot(10).upcoming;
        remaining.sort_by(|a, b| a.uri.cmp(&b.uri));
        assert_eq!(remaining, vec![items(4)[0].clone(), items(4)[3].clone()]);
        q.set_shuffle(false);
        assert_eq!(uri(q.current().cloned()), "2");
        assert_eq!(uri(q.next(true)), "3");
        assert!(!q.select("spotify:track:1"));
    }

    #[test]
    fn select_moves_within_context() {
        let mut q = Queue::default();
        q.set_context(items(4), 0, "P".into());
        assert!(q.select("spotify:track:2"));
        assert_eq!(uri(q.next(true)), "3");
        assert!(!q.select("spotify:track:9"));
    }

    #[test]
    fn jump_skips_ahead() {
        let mut q = Queue::default();
        q.set_context(items(5), 0, "P".into());
        q.add(QueueItem {
            uri: "spotify:track:x".into(),
            ..QueueItem::default()
        });
        // upcoming: x, 1, 2, 3, 4 → index 3 is track 3; the queued x still plays next.
        assert_eq!(uri(q.jump(3)), "3");
        assert_eq!(q.snapshot(10).manual, 1);
        assert_eq!(uri(q.next(true)), "x");
        assert_eq!(uri(q.next(true)), "4");
        // Past the end: nothing moves.
        assert!(q.jump(9).is_none());
        assert_eq!(uri(q.current().cloned()), "4");
    }

    #[test]
    fn play_next_and_remove() {
        let mut q = Queue::default();
        q.set_context(items(4), 0, "P".into());
        let item = |u: &str| QueueItem {
            uri: format!("spotify:track:{u}"),
            ..QueueItem::default()
        };
        q.add(item("a"));
        q.add_next(item("b"));
        // upcoming: b, a, 1, 2, 3
        q.remove_upcoming(1); // a
        q.remove_upcoming(2); // 2
        q.remove_upcoming(99);
        assert_eq!(uri(q.next(true)), "b");
        assert_eq!(uri(q.next(true)), "1");
        assert_eq!(uri(q.next(true)), "3");
        assert!(q.next(true).is_none());
    }

    #[test]
    fn empty_queue_never_panics() {
        let mut q = Queue::default();
        assert!(q.current().is_none());
        assert!(q.peek_next(true).is_none());
        assert!(q.next(true).is_none());
        assert!(q.prev().is_none());
        assert!(q.jump(3).is_none());
        q.move_upcoming(0, 5);
        q.move_upcoming(5, 0);
        q.set_shuffle(true);
        q.set_repeat(RepeatMode::All);
        assert!(q.next(false).is_none());
        q.set_context(Vec::new(), 7, "пусто".into());
        assert!(q.current().is_none());
        assert!(q.snapshot(10).upcoming.is_empty());
    }

    #[test]
    fn only_hand_queued_tracks() {
        let mut q = Queue::default();
        for i in 0..3 {
            q.add(QueueItem {
                uri: format!("spotify:track:m{i}"),
                ..QueueItem::default()
            });
        }
        q.move_upcoming(2, 0);
        q.move_upcoming(0, 99); // past the end of the hand-queued part: lands at its end
        assert_eq!(uri(q.next(true)), "m0");
        assert_eq!(uri(q.next(true)), "m1");
        assert_eq!(uri(q.next(true)), "m2");
        assert_eq!(uri(q.next(true)), "-");
    }

    #[test]
    fn start_past_the_end_is_clamped() {
        let mut q = Queue::default();
        q.set_context(items(3), 99, "P".into());
        assert_eq!(uri(q.current().cloned()), "2");
        q.set_shuffle(true);
        assert_eq!(
            uri(q.current().cloned()),
            "2",
            "shuffle keeps the current track"
        );
        q.set_shuffle(false);
        assert_eq!(uri(q.current().cloned()), "2");
    }
}
