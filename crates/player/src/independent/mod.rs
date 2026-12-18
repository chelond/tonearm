//! Queue controller for local files and the public catalogs. A new job owns its decoder,
//! output stream and reports, so late results can never replace a newer track.
mod audio;
mod dsp;
mod external;
mod input;

use crate::{
    PlaybackState, PlayerCommand as Command, PlayerEvent as Event, QueueItem, TrackInfo,
    queue::Queue,
};
use audio::{Controls, Job, Prepared, Report};
use tokio::sync::mpsc;
use tonearm_core::catalog::replacement::Provider;

#[derive(Clone)]
enum Backend {
    Public(reqwest::Client),
    Navidrome(tonearm_core::catalog::navidrome::Client),
}

struct Player {
    queue: Queue,
    track: TrackInfo,
    position: u32,
    job: Option<Job>,
    prepared: Option<Prepared>,
    wave: Option<u64>,
    waiting_for_wave: bool,
    failures: u8,
    controls: Controls,
    device: String,
    http: Backend,
    tx: mpsc::Sender<Event>,
}

impl Backend {
    fn needs_match(&self, uri: &str) -> bool {
        if uri.starts_with("file:") {
            return false;
        }
        match self {
            Self::Public(_) => {
                uri.starts_with("spotify:track:")
                    || uri.starts_with("import:track:")
                    || uri.starts_with("nav:track:")
            }
            Self::Navidrome(_) => !uri.starts_with("nav:track:"),
        }
    }
}
impl Player {
    async fn emit(&self, event: Event) {
        let _ = self.tx.send(event).await;
    }
    async fn snapshot(&mut self) {
        // Queue edits, shuffle, repeat and manual entries all change peek_next.
        if self
            .prepared
            .as_ref()
            .is_some_and(|p| self.queue.peek_next(true).is_none_or(|t| t.uri != p.uri))
        {
            self.prepared = None;
        }
        let mut snapshot = self.queue.snapshot(100);
        snapshot.wave = self.wave.and_then(|id| self.queue.wave_cursor(id));
        self.emit(Event::Queue(snapshot)).await;
    }

    fn prepare_next(&mut self, ms: u32) {
        let Some(next) = self.queue.peek_next(true) else {
            return;
        };
        let window = if next.uri.starts_with("file:") {
            4000
        } else {
            22000
        };
        if self.controls.paused
            || self.track.duration_ms == 0
            || self.track.duration_ms.saturating_sub(ms) > window
            || next.uri == self.track.uri
            || self.http.needs_match(&next.uri)
        {
            self.prepared = None;
        } else if self.prepared.as_ref().is_none_or(|p| p.uri != next.uri) {
            self.prepared = Some(Prepared::new(next.uri.clone(), self.http.clone()));
        }
    }
    async fn state(&mut self, state: PlaybackState, position_ms: u32) {
        self.position = position_ms;
        self.emit(Event::State { state, position_ms }).await;
    }
    async fn start(&mut self, item: QueueItem, position: u32) {
        self.job = None;
        self.waiting_for_wave = false;
        self.controls.paused = false;
        self.controls.seek = (0, position);
        if position == 0 {
            self.emit(Event::Started(item.uri.clone())).await;
        }
        self.track = TrackInfo {
            uri: item.uri.clone(),
            title: item.title,
            artists: item.artists,
            duration_ms: item.duration_ms,
            cover_url: item.cover_url,
            album: item.album,
        };
        self.emit(Event::Track(self.track.clone())).await;
        self.state(PlaybackState::Loading, position).await;
        self.job = Some(Job::spawn(
            self.track.clone(),
            self.device.clone(),
            self.http.clone(),
            self.controls.clone(),
            self.prepared.take(),
        ));
    }
    async fn advance(&mut self, auto: bool) {
        if let Some(next) = self.queue.next(auto) {
            self.start(next, 0).await;
        } else {
            self.job = None;
            self.prepared = None;
            self.waiting_for_wave =
                self.wave.is_some() && self.queue.repeat() == crate::RepeatMode::Off;
            self.state(
                PlaybackState::Stopped,
                if auto {
                    self.track.duration_ms
                } else {
                    self.position
                },
            )
            .await;
        }
        self.snapshot().await;
    }
    fn update(&mut self, change: impl FnOnce(&mut Controls)) {
        change(&mut self.controls);
        if let Some(job) = &self.job {
            job.controls.send_replace(self.controls.clone());
        }
    }
    async fn seek(&mut self, ms: u32) {
        if self.job.is_none() {
            return;
        }
        self.prepared = None;
        self.update(|c| c.seek = (c.seek.0.wrapping_add(1), ms));
        self.state(
            if self.controls.paused {
                PlaybackState::Paused
            } else {
                PlaybackState::Loading
            },
            ms,
        )
        .await;
    }
    async fn command(&mut self, cmd: Command) {
        match cmd {
            Command::PlayContext {
                wave,
                items,
                start,
                name,
                shuffle,
                position_ms,
            } => {
                if items.is_empty() {
                    return;
                }
                self.wave = wave;
                self.failures = 0;
                if shuffle.is_some() {
                    self.queue.set_shuffle(false);
                }
                self.queue.set_context(items, start, name);
                if let Some(enabled) = shuffle {
                    self.queue.set_shuffle(enabled);
                }
                if let Some(item) = self.queue.current().cloned() {
                    self.start(item, position_ms).await;
                }
            }
            Command::AppendWave { id, items } => {
                if self.wave != Some(id) {
                    return;
                }
                if items.is_empty() {
                    self.wave = None;
                    self.waiting_for_wave = false;
                    self.emit(Event::Notice("В волне больше нет доступных треков".into()))
                        .await;
                } else if self.queue.repeat() == crate::RepeatMode::Off
                    && (self.waiting_for_wave || self.queue.snapshot(4).upcoming.len() <= 3)
                {
                    // Ignore a second batch arriving after a refill or Previous.
                    self.queue.append_wave(items);
                    if self.waiting_for_wave {
                        return self.advance(false).await;
                    }
                } else {
                    self.waiting_for_wave = false;
                }
            }
            Command::ExtendContext { previous, items } => {
                self.queue.extend_context(&previous, items)
            }
            Command::Next => return self.advance(false).await,
            Command::Prev if self.position > 3000 && self.job.is_some() => {
                return self.seek(0).await;
            }
            Command::Prev => {
                if let Some(item) = self.queue.prev() {
                    self.start(item, 0).await;
                }
            }
            Command::JumpTo(i) => {
                if let Some(item) = self.queue.jump(i) {
                    self.start(item, 0).await;
                }
            }
            Command::ToggleShuffle => self.queue.set_shuffle(!self.queue.shuffle()),
            Command::CycleRepeat => self.queue.set_repeat(self.queue.repeat().next()),
            Command::SetModes { shuffle, repeat } => {
                self.queue.set_shuffle(shuffle);
                self.queue.set_repeat(repeat);
            }
            Command::RemoveFromQueue(i) => self.queue.remove_upcoming(i),
            Command::MoveInQueue { from, to } => self.queue.move_upcoming(from, to),
            Command::ClearQueue => self.queue.clear_manual(),
            Command::Enqueue(t) => self.queue.add(t),
            Command::PlayNext(t) => self.queue.add_next(t),
            Command::Pause | Command::TogglePlay if self.waiting_for_wave => {
                self.waiting_for_wave = false;
                return;
            }
            Command::TogglePlay | Command::Resume if self.job.is_none() => {
                if let Some(item) = self.queue.current().cloned() {
                    self.start(item, 0).await;
                } else if let Some(item) = self.queue.next(false) {
                    self.start(item, 0).await;
                } else {
                    self.emit(Event::Error(
                        "Выберите трек в поиске или в медиатеке".into(),
                    ))
                    .await;
                }
            }
            Command::TogglePlay | Command::Resume | Command::Pause => {
                self.update(|c| {
                    c.paused = match cmd {
                        Command::TogglePlay => !c.paused,
                        Command::Pause => true,
                        _ => false,
                    }
                });
                if self.controls.paused {
                    self.prepared = None;
                }
                return;
            }
            Command::Seek { position_ms } => return self.seek(position_ms).await,
            Command::SetVolume(n) => {
                self.update(|c| c.volume = n.min(100));
                return self.emit(Event::Volume(self.controls.volume)).await;
            }
            Command::Configure(options) => {
                self.device = options.device;
                return;
            }
            Command::Effects(effects) => {
                self.update(|c| c.effects = effects);
                return;
            }
            Command::Load(_)
            | Command::PlayAt { .. }
            | Command::Soloist(_)
            | Command::SoloistRetry => return,
        }
        self.snapshot().await;
    }
    async fn report(&mut self, report: Option<Report>) {
        match report {
            Some(Report::State(state, ms)) => {
                if state == PlaybackState::Playing {
                    self.failures = 0;
                    self.prepare_next(ms);
                } else if state == PlaybackState::Paused {
                    self.prepared = None;
                }
                self.state(state, ms).await;
            }
            Some(Report::Alternative(provider)) => {
                let name = match provider {
                    Provider::Music => "YouTube Music",
                    Provider::Audius => "Audius",
                };
                self.emit(Event::Notice(format!("Найдена другая запись · {name}")))
                    .await;
            }
            Some(Report::Unavailable(message))
                if self.wave.is_some()
                    && self.queue.repeat() == crate::RepeatMode::Off
                    && self.failures < 2
                    && !self.controls.paused =>
            {
                self.failures += 1;
                self.emit(Event::Notice(format!("{message} Пропускаем трек.")))
                    .await;
                self.advance(false).await;
            }
            Some(Report::Matched(item)) => {
                if item.duration_ms != 0 {
                    self.track.duration_ms = item.duration_ms;
                }
                if item.image_url.is_some() {
                    self.track.cover_url = item.image_url;
                }
                self.emit(Event::Track(self.track.clone())).await;
            }
            Some(Report::Duration(ms)) => {
                self.track.duration_ms = ms;
                self.emit(Event::Track(self.track.clone())).await;
            }
            Some(Report::Spectrum(frame)) => {
                let _ = self.tx.try_send(Event::Spectrum(frame));
            }
            Some(Report::End) => self.advance(true).await,
            error => {
                self.job = None;
                self.prepared = None;
                self.waiting_for_wave = false;
                self.state(PlaybackState::Stopped, 0).await;
                self.emit(Event::Error(match error {
                    Some(Report::Error(e) | Report::Unavailable(e)) => e,
                    _ => "Сбой аудиодекодера".into(),
                }))
                .await;
            }
        }
    }
}

fn make_player(tx: mpsc::Sender<Event>) -> Player {
    let http = reqwest::Client::builder()
        .user_agent("Tonearm")
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(8))
        .read_timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_default();
    Player {
        queue: Queue::default(),
        track: TrackInfo::default(),
        position: 0,
        job: None,
        prepared: None,
        wave: None,
        waiting_for_wave: false,
        failures: 0,
        controls: Controls {
            volume: 70,
            paused: false,
            seek: (0, 0),
            effects: Default::default(),
        },
        device: String::new(),
        http: Backend::Public(http),
        tx,
    }
}

pub async fn run(commands: mpsc::Receiver<Command>, tx: mpsc::Sender<Event>) {
    run_with_server(commands, tx, None).await;
}

pub async fn run_with_server(
    mut commands: mpsc::Receiver<Command>,
    tx: mpsc::Sender<Event>,
    server: Option<tonearm_core::catalog::navidrome::Client>,
) {
    let mut player = make_player(tx);
    if let Some(client) = server {
        player.http = Backend::Navidrome(client);
    }
    let ui = player.tx.clone();
    loop {
        tokio::select! {
            () = ui.closed() => break,
            cmd=commands.recv()=>match cmd {Some(c)=>player.command(c).await,None=>break},
            message=async {match player.job.as_mut() {
                Some(job)=>job.reports.recv().await,None=>std::future::pending().await,
            }}=>player.report(message).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(name: &str) -> QueueItem {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../core/tests/audio/short.{name}"));
        QueueItem {
            uri: url::Url::from_file_path(path.canonicalize().unwrap())
                .unwrap()
                .into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn preparation_follows_manual_edits_pause_and_repeat() {
        let (tx, _events) = mpsc::channel(20);
        let mut p = make_player(tx);
        let a = file("mp3");
        let b = file("ogg");
        let c = file("flac");
        p.track.uri = a.uri.clone();
        p.track.duration_ms = 100_000;
        p.queue.set_context(vec![a, b.clone()], 0, String::new());
        p.prepare_next(1_000);
        assert!(p.prepared.is_none());
        p.prepare_next(97_000);
        assert_eq!(p.prepared.as_ref().unwrap().uri, b.uri);
        p.command(Command::PlayNext(c.clone())).await;
        assert!(p.prepared.is_none());
        p.prepare_next(98_000);
        assert_eq!(p.prepared.as_ref().unwrap().uri, c.uri);
        p.report(Some(Report::State(PlaybackState::Paused, 98_000)))
            .await;
        assert!(p.prepared.is_none());
        p.queue.set_repeat(crate::RepeatMode::One);
        p.prepare_next(99_000);
        assert!(p.prepared.is_none());
    }

    #[tokio::test]
    async fn stale_refill_is_ignored_and_unavailable_wave_stops_after_three_failures() {
        let (tx, _events) = mpsc::channel(20);
        let mut p = make_player(tx);
        p.wave = Some(3);
        p.queue.set_context(vec![file("mp3")], 0, String::new());
        p.command(Command::AppendWave {
            id: 2,
            items: vec![file("flac")],
        })
        .await;
        assert!(p.queue.peek_next(false).is_none());
        for _ in 0..3 {
            p.report(Some(Report::Unavailable("failed".into()))).await;
        }
        assert!(!p.waiting_for_wave);
        assert!(p.job.is_none());
        p.command(Command::AppendWave {
            id: 3,
            items: vec![file("ogg")],
        })
        .await;
        assert!(p.queue.peek_next(false).is_some());
        assert!(p.job.is_none());
        let before = p.queue.snapshot(50);
        p.command(Command::AppendWave {
            id: 3,
            items: vec![file("flac")],
        })
        .await;
        assert_eq!(before, p.queue.snapshot(50));
    }
}
