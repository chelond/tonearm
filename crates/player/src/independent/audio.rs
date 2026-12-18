use super::{dsp::Equalizer, input};
use crate::{EffectsOptions, PlaybackState, TrackInfo, effects::spectrum};
use cpal::traits::{DeviceTrait, HostTrait};
use rodio::{OutputStream, OutputStreamBuilder, Sink, Source};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc as sync,
};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tonearm_core::catalog::replacement::{self, Provider};

#[derive(Clone)]
pub(super) struct Controls {
    pub volume: u8,
    pub paused: bool,
    pub seek: (u64, u32),
    pub effects: EffectsOptions,
}

pub(super) enum Report {
    State(PlaybackState, u32),
    Duration(u32),
    Spectrum(spectrum::Frame),
    Alternative(Provider),
    Matched(Box<tonearm_core::library::TrackItem>),
    Unavailable(String),
    Error(String),
    End,
}

type SourceResult = Result<Box<dyn Source + Send>, String>;

/// Open a single bounded decoder ahead of time, without an output device.
/// Dropping the sender also interrupts a blocked network or FFmpeg read.
pub(super) struct Prepared {
    pub uri: String,
    opened: tokio::task::JoinHandle<SourceResult>,
    failed: Arc<AtomicBool>,
    _stop: oneshot::Sender<()>,
}

impl Prepared {
    pub fn new(uri: String, http: super::Backend) -> Self {
        let (stop, rx) = oneshot::channel();
        let failed = Arc::new(AtomicBool::new(false));
        let flag = failed.clone();
        let key = uri.clone();
        let opened = tokio::task::spawn_blocking(move || input::open(&key, &http, flag, rx));
        Self {
            uri,
            opened,
            failed,
            _stop: stop,
        }
    }

    async fn take(&mut self) -> SourceResult {
        (&mut self.opened).await.map_err(|_| "Сбой аудиодекодера")?
    }
}

pub(super) struct Job {
    pub controls: watch::Sender<Controls>,
    pub reports: mpsc::Receiver<Report>,
    cancelled: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.task.abort();
    }
}

impl Job {
    pub fn spawn(
        track: TrackInfo,
        device: String,
        http: super::Backend,
        controls: Controls,
        prepared: Option<Prepared>,
    ) -> Self {
        let (controls, rx) = watch::channel(controls);
        let (tx, reports) = mpsc::channel(16);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let task = tokio::spawn(async move {
            // The queue and the library retain their original ID. Only the
            // decoder needs the ID of the matched recording on this service.
            let mut track = track;
            let source_uri = if http.needs_match(&track.uri) {
                let found = match &http {
                    super::Backend::Public(_) => {
                        replacement::public_recording(
                            &track.title,
                            &track.artists,
                            track.duration_ms,
                        )
                        .await
                    }
                    super::Backend::Navidrome(client) => {
                        let client = client.clone();
                        let t = track.clone();
                        tokio::task::spawn_blocking(move || {
                            client.recording(&t.title, &t.artists, t.duration_ms)
                        })
                        .await
                        .ok()
                        .flatten()
                    }
                };
                let Some(t) = found else {
                    let _=tx.send(Report::Unavailable("В выбранном источнике нет точного совпадения. Попробуйте другой режим.".into())).await;
                    return;
                };
                let uri = t.uri.clone();
                if t.duration_ms > 0 {
                    track.duration_ms = t.duration_ms;
                }
                let _ = tx.send(Report::Matched(Box::new(t))).await;
                uri
            } else {
                track.uri.clone()
            };
            let mut input = prepared
                .filter(|p| p.uri == source_uri)
                .unwrap_or_else(|| Prepared::new(source_uri, http.clone()));
            let source = match input.take().await {
                Ok(source) => source,
                Err(original) => {
                    // One attempt, before the first sound only. Output, seek and
                    // mid-stream errors never trigger a catalog search.
                    if matches!(http, super::Backend::Navidrome(_)) {
                        let _ = tx.send(Report::Unavailable(original)).await;
                        return;
                    }
                    let Some((provider, uri)) = replacement::find(
                        &track.uri,
                        &track.title,
                        &track.artists,
                        track.duration_ms,
                    )
                    .await
                    else {
                        let _ = tx.send(Report::Unavailable(original)).await;
                        return;
                    };
                    input = Prepared::new(uri, http);
                    let Ok(source) = input.take().await else {
                        let _ = tx.send(Report::Unavailable(original)).await;
                        return;
                    };
                    let _ = tx.send(Report::Alternative(provider)).await;
                    source
                }
            };
            let failed = input.failed.clone();
            let sender = tx.clone();
            let result = tokio::task::spawn_blocking(move || {
                play(
                    source,
                    track.duration_ms,
                    &device,
                    rx,
                    &sender,
                    flag,
                    failed,
                )
            })
            .await;
            drop(input);
            let _ = tx
                .send(match result {
                    Ok(Ok(())) => Report::End,
                    Ok(Err(m)) => Report::Error(m),
                    Err(_) => Report::Error("Сбой аудиодекодера".into()),
                })
                .await;
        });
        Self {
            controls,
            reports,
            cancelled,
            task,
        }
    }
}

// One continuous source per seek. Never block the audio callback on file I/O,
// decoding or a slow connection. Only count real frames towards the playhead.
struct Pcm {
    rx: sync::Receiver<Vec<f32>>,
    block: std::vec::IntoIter<f32>,
    count: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    rate: u32,
    channels: u16,
    padding: u16,
}

impl Iterator for Pcm {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.padding != 0 {
            self.padding -= 1;
            return Some(0.);
        }
        if self.block.len() == 0 {
            if self.cancelled.load(Ordering::Acquire) {
                return None;
            }
            match self.rx.try_recv() {
                Ok(data) => self.block = data.into_iter(),
                Err(sync::TryRecvError::Disconnected) => return None,
                Err(sync::TryRecvError::Empty) => {
                    self.padding = self.channels - 1;
                    return Some(0.);
                }
            }
        }
        let v = self.block.next()?;
        if self.block.len() == 0 {
            self.count.fetch_add(1, Ordering::Relaxed);
        }
        Some(v)
    }
}

impl Source for Pcm {
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn current_span_len(&self) -> Option<usize> {
        None
    }
}

fn output(device: &str) -> Result<OutputStream, String> {
    if !device.is_empty()
        && let Ok(mut devices) = cpal::default_host().output_devices()
        && let Some(d) = devices.find(|d| d.name().is_ok_and(|name| name == device))
        && let Ok(stream) =
            OutputStreamBuilder::from_device(d).and_then(|b| b.open_stream_or_fallback())
    {
        return Ok(stream);
    }
    OutputStreamBuilder::open_default_stream()
        .map_err(|_| "Нет аудиовыхода. Подключите устройство и нажмите «Играть».".into())
}

fn play(
    mut source: Box<dyn Source + Send>,
    mut duration: u32,
    device: &str,
    mut rx: watch::Receiver<Controls>,
    tx: &mpsc::Sender<Report>,
    cancelled: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
) -> Result<(), String> {
    if tx.is_closed() {
        return Ok(());
    }
    if let Some(len) = source.total_duration() {
        duration = len.as_millis().min(u128::from(u32::MAX)) as u32;
        let _ = tx.blocking_send(Report::Duration(duration));
    }
    let rate = source.sample_rate();
    let channels = source.channels();
    if !(8000..=384000).contains(&rate) || !(1..=8).contains(&channels) {
        return Err("Неподдерживаемые параметры аудио".into());
    }
    let mut stream = output(device)?;
    stream.log_on_drop(false);
    let channel_count = usize::from(channels);
    let frames = (rate as usize * 32) / 1000;
    let block_size = frames * channel_count;
    let mut analyzer = spectrum::Analyzer::new();
    let mut first = true;
    'seek: loop {
        let mut controls = rx.borrow_and_update().clone();
        let (seq, mut start) = controls.seek;
        if duration > 0 {
            start = start.min(duration.saturating_sub(1));
        }
        if (!first || start != 0)
            && source
                .try_seek(Duration::from_millis(u64::from(start)))
                .is_err()
        {
            return Err("Не удалось перемотать трек".into());
        }
        first = false;
        let mut eq = Equalizer::default();
        let count = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = sync::sync_channel(12);
        let mut producer = Some(sender);
        let pcm = Pcm {
            rx: receiver,
            block: Vec::new().into_iter(),
            count: count.clone(),
            cancelled: cancelled.clone(),
            rate,
            channels,
            padding: 0,
        };
        let sink = Sink::connect_new(stream.mixer());
        sink.pause();
        sink.append(pcm);
        let mut sent = 0u64;
        let mut last_position = None;
        let mut last_change = Instant::now();
        let mut last_state = None;
        let mut last_report = Instant::now();
        let mut pending = None;
        let mut spectra = std::collections::VecDeque::new();
        loop {
            if cancelled.load(Ordering::Acquire) || tx.is_closed() {
                return Ok(());
            }
            if rx.has_changed().unwrap_or(false) {
                controls = rx.borrow_and_update().clone();
                if controls.seek.0 != seq {
                    sink.stop();
                    continue 'seek;
                }
            }
            let played = count.load(Ordering::Relaxed);
            if Some(played) != last_position {
                last_position = Some(played);
                last_change = Instant::now();
            }
            if sink.empty() {
                return if failed.load(Ordering::Relaxed) {
                    Err("Аудиопоток прервался. Повторите воспроизведение.".into())
                } else if sent == 0 {
                    Err("Нет аудиоданных".into())
                } else {
                    Ok(())
                };
            }
            let ms = start.saturating_add((played * frames as u64 * 1000 / u64::from(rate)) as u32);
            let fx = &controls.effects;
            let fade = fx.fade_ms.min(duration / 2);
            let factor = if fade == 0 {
                1.
            } else {
                ms.min(duration.saturating_sub(ms)).min(fade) as f32 / fade as f32
            };
            sink.set_volume((f32::from(controls.volume) / 100.).powi(2) * factor);
            if controls.paused {
                sink.pause();
            } else if sent > 0 {
                sink.play();
            }
            let state = if controls.paused {
                PlaybackState::Paused
            } else if sent == 0
                || (played == sent
                    && producer.is_some()
                    && last_change.elapsed() > Duration::from_millis(350))
            {
                PlaybackState::Loading
            } else {
                PlaybackState::Playing
            };
            if last_state != Some(state)
                || (state == PlaybackState::Playing
                    && last_report.elapsed() > Duration::from_millis(240))
            {
                let _ = tx.blocking_send(Report::State(state, ms));
                last_state = Some(state);
                last_report = Instant::now();
            }
            while spectra.front().is_some_and(|(index, _)| *index <= played) {
                if let Some((_, frame)) = spectra.pop_front()
                    && fx.visualizer
                {
                    let _ = tx.try_send(Report::Spectrum(frame));
                }
            }
            if let Some(sender) = &producer
                && sent.saturating_sub(played) < 12
            {
                let samples = pending.take().unwrap_or_else(|| {
                    let mut data: Vec<_> = source.by_ref().take(block_size).collect();
                    eq.process(&mut data, rate, channel_count, fx.eq);
                    data
                });
                if samples.is_empty() {
                    producer = None;
                    continue;
                }
                if fx.visualizer {
                    let mono: Vec<_> = (0..spectrum::Analyzer::block())
                        .map(|i| {
                            let frame = i * rate as usize / spectrum::RATE as usize;
                            samples.get(frame * channel_count).copied().unwrap_or(0.)
                        })
                        .collect();
                    spectra.push_back((sent, analyzer.frame(&mono)));
                }
                match sender.try_send(samples) {
                    Ok(()) => {
                        sent += 1;
                        continue;
                    }
                    Err(sync::TrySendError::Disconnected(_)) => {
                        return Err("Аудиовыход отключён".into());
                    }
                    Err(sync::TrySendError::Full(data)) => pending = Some(data),
                }
            }
            std::thread::sleep(Duration::from_millis(if controls.paused { 35 } else { 12 }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn preparation_keeps_real_audio_ready_without_an_output_device() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/audio/short.flac");
        let uri = url::Url::from_file_path(path.canonicalize().unwrap()).unwrap();
        let mut next = Prepared::new(
            uri.into(),
            super::super::Backend::Public(reqwest::Client::new()),
        );
        let mut source = next.take().await.unwrap();
        assert!(source.by_ref().take(4096).any(|s| s.abs() > 0.02));
    }

    #[tokio::test]
    async fn missing_local_file_stays_local_and_returns_the_original_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-tonearm-file.mp3");
        let track = TrackInfo {
            uri: url::Url::from_file_path(missing).unwrap().into(),
            title: "Озёра".into(),
            artists: "Свет".into(),
            duration_ms: 181_000,
            ..Default::default()
        };
        let controls = Controls {
            volume: 70,
            paused: false,
            seek: (0, 0),
            effects: Default::default(),
        };
        let mut job = Job::spawn(
            track,
            String::new(),
            super::super::Backend::Public(reqwest::Client::new()),
            controls,
            None,
        );
        assert!(
            matches!(job.reports.recv().await, Some(Report::Unavailable(msg)) if msg.contains("Файл"))
        );
    }
}
