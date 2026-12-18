//! One cancellable search, with a new snapshot as each source finishes.
//! Only the first page of each provider is combined. Paging stays provider-specific.
use super::{audius, files, local_search, music, rank};
use crate::library::{LibraryEvent, SearchResults};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Progress {
    #[default]
    Pending,
    Done,
    Failed,
    Disabled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overview {
    pub id: u64,
    pub results: SearchResults,
    pub files: Progress,
    pub music: Progress,
    pub audius: Progress,
}

#[derive(Clone, Copy)]
enum Source {
    Files,
    Music,
    Audius,
}

#[derive(Default)]
struct Pages {
    files: Option<SearchResults>,
    music: Option<SearchResults>,
    audius: Option<SearchResults>,
}

impl Pages {
    fn merge(&self, query: &str) -> SearchResults {
        let mut results = SearchResults::default();
        for page in [&self.files, &self.music, &self.audius]
            .into_iter()
            .flatten()
        {
            results.extend(page.clone());
        }
        results.more = [false; 4];
        rank::combined(&mut results, query);
        results
    }
}

pub(super) async fn run(
    id: u64,
    query: String,
    stream_music: bool,
    scan: Arc<files::Scan>,
    music: music::Music,
    api: audius::Api,
    events: mpsc::Sender<LibraryEvent>,
) {
    let mut tasks = JoinSet::new();
    let mut pages = Pages::default();
    let mut overview = Overview {
        id,
        results: SearchResults::default(),
        files: Progress::Pending,
        music: if stream_music {
            Progress::Pending
        } else {
            Progress::Disabled
        },
        audius: Progress::Pending,
    };
    let q = query.clone();
    tasks.spawn(async move {
        let result = tokio::task::spawn_blocking(move || local_search(&scan, &q, None, 0))
            .await
            .ok();
        (Source::Files, result)
    });
    if stream_music {
        let q = query.clone();
        tasks.spawn(async move {
            let result = if let Some(page) = music.cached(&q) {
                Some(page)
            } else {
                tokio::time::sleep(Duration::from_millis(240)).await;
                music.search(&q).await.ok()
            };
            (Source::Music, result)
        });
    }
    let q = query.clone();
    tasks.spawn(async move {
        tokio::time::sleep(Duration::from_millis(330)).await;
        (Source::Audius, api.search(&q, None, 0).await.ok())
    });
    // Dropping the set on a new query cancels the outstanding requests.
    while let Some(reply) = tasks.join_next().await {
        if let Ok((source, page)) = reply {
            let (slot, status) = match source {
                Source::Files => (&mut pages.files, &mut overview.files),
                Source::Music => (&mut pages.music, &mut overview.music),
                Source::Audius => (&mut pages.audius, &mut overview.audius),
            };
            *status = if page.is_some() {
                Progress::Done
            } else {
                Progress::Failed
            };
            *slot = page;
        }
        if tasks.is_empty() {
            for p in [
                &mut overview.files,
                &mut overview.music,
                &mut overview.audius,
            ] {
                if *p == Progress::Pending {
                    *p = Progress::Failed;
                }
            }
        }
        let snapshot = Overview {
            results: pages.merge(&query),
            ..overview
        };
        if events
            .send(LibraryEvent::Everywhere(snapshot))
            .await
            .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TrackItem;

    fn song(uri: &str, title: &str, ms: u32) -> TrackItem {
        TrackItem {
            uri: uri.into(),
            artists: "Артист".into(),
            title: title.into(),
            duration_ms: ms,
            playable: true,
            ..Default::default()
        }
    }

    #[test]
    fn exact_matches_first_and_only_confident_cross_source_duplicates_are_collapsed() {
        let pages = Pages {
            files: Some(SearchResults {
                tracks: vec![
                    song("file:1", "Песня live", 185000),
                    song("file:2", "Песня", 180000),
                    song("file:3", "Песня", 180000),
                ],
                more: [true; 4],
                ..Default::default()
            }),
            audius: Some(SearchResults {
                tracks: vec![
                    song("audius:1", "Песня", 181000),
                    song("audius:2", "Песня", 200000),
                    song("audius:3", "Песня", 0),
                ],
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = pages.merge("песня");
        assert_eq!(result.tracks[0].uri, "file:2");
        assert_eq!(result.tracks.len(), 5);
        assert!(result.tracks.iter().all(|t| t.uri != "audius:1"));
        assert_eq!(result.more, [false; 4]);
    }

    #[tokio::test]
    async fn local_results_arrive_before_the_network_debounce() {
        let (tx, mut rx) = mpsc::channel(4);
        let task = tokio::spawn(run(
            12,
            "/private/path".into(),
            false,
            Arc::default(),
            music::Music::new(),
            audius::Api::new(),
            tx,
        ));
        let Some(LibraryEvent::Everywhere(first)) = rx.recv().await else {
            panic!()
        };
        assert_eq!(first.files, Progress::Done);
        assert_eq!(first.music, Progress::Disabled);
        assert_eq!(first.audius, Progress::Pending);
        let Some(LibraryEvent::Everywhere(last)) = rx.recv().await else {
            panic!()
        };
        assert_eq!(last.audius, Progress::Failed);
        assert_eq!(last.id, 12);
        task.await.unwrap();
    }
}
