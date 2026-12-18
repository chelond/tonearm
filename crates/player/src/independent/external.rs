//! Optional public music playback and additional local codecs. The only input to
//! yt-dlp is a validated 11-character video ID. No config, cookies, logins or
//! downloads to the user's filesystem. FFmpeg only writes bounded PCM to a pipe.
use rodio::{Source, source::SeekError};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tonearm_core::catalog::{helpers, music};

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const TIMEOUT: Duration = Duration::from_secs(22);
const MISSING: &str = "Для этого источника нужны yt-dlp и FFmpeg. Выберите Audius или «Мои файлы».";
const UNAVAILABLE: &str =
    "Эта песня не воспроизводится без входа или недоступна в вашей сети. Попробуйте другую запись.";

fn command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    cmd
}

fn public_media_url(s: &str) -> bool {
    url::Url::parse(s).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url
                .host_str()
                .is_some_and(|h| h.ends_with(".googlevideo.com"))
    })
}

async fn resolve(key: &str) -> Result<String, String> {
    let mut cmd = command(helpers::resolver().ok_or(MISSING)?);
    if let Some(node) = helpers::node() {
        cmd.arg("--js-runtimes")
            .arg(format!("node:{}", node.display()));
    }
    cmd.args([
        "--ignore-config",
        "--no-plugin-dirs",
        "--no-playlist",
        "--no-cache-dir",
        "--no-warnings",
        "--no-progress",
        "--socket-timeout",
        "8",
        "--retries",
        "1",
        "--extractor-retries",
        "1",
        "--age-limit",
        "17",
        "--match-filters",
        "!is_live",
        "--format",
        "bestaudio[protocol=https]/best[protocol=https]",
        "--get-url",
        "--",
    ])
    .arg(format!("https://music.youtube.com/watch?v={key}"));
    let out = timeout(TIMEOUT, cmd.output())
        .await
        .map_err(|_| "YouTube Music не ответил вовремя.")?
        .map_err(|_| MISSING)?;
    if !out.status.success() || out.stdout.len() > 65536 {
        return Err(UNAVAILABLE.into());
    }
    let url = String::from_utf8(out.stdout).map_err(|_| UNAVAILABLE)?;
    url.lines()
        .map(str::trim)
        .find(|s| public_media_url(s))
        .map(str::to_owned)
        .ok_or_else(|| UNAVAILABLE.into())
}

#[derive(Clone)]
enum Input {
    Public(String),
    File(PathBuf, &'static str),
}

impl Input {
    fn decoder(&self, bin: &Path, start: Duration) -> Command {
        let mut cmd = command(bin);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-threads",
            "1",
        ]);
        let input: OsString = match self {
            Self::Public(url) => {
                cmd.args([
                    "-protocol_whitelist",
                    "https,tls,tcp",
                    "-rw_timeout",
                    "15000000",
                ]);
                url.into()
            }
            Self::File(path, format) => {
                cmd.args(["-protocol_whitelist", "file", "-f", format]);
                path.into()
            }
        };
        if !start.is_zero() {
            cmd.args(["-ss", &format!("{:.3}", start.as_secs_f64())]);
        }
        cmd.arg("-i").arg(input).args([
            "-map",
            "0:a:0",
            "-vn",
            "-sn",
            "-dn",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            "f32le",
            "-c:a",
            "pcm_f32le",
            "pipe:1",
        ]);
        cmd
    }
}

type Request = (Duration, mpsc::Sender<Vec<f32>>);

async fn pump(input: &Input, bin: &Path, (position, tx): Request) -> io::Result<()> {
    let mut decoder = input.decoder(bin, position).spawn()?;
    let mut stdout = decoder
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no PCM pipe"))?;
    let mut block = [0u8; 16384];
    let mut offset = 0;
    loop {
        let n = timeout(TIMEOUT, stdout.read(&mut block[offset..])).await??;
        if n == 0 {
            break;
        }
        let size = n + offset;
        let split = size - size % 8;
        if split > 0 {
            let samples = block[..split]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| {
                    let v = f32::from_le_bytes(*b);
                    if v.is_finite() { v.clamp(-1., 1.) } else { 0. }
                })
                .collect();
            if tx.send(samples).await.is_err() {
                return Ok(());
            }
        }
        block.copy_within(split..size, 0);
        offset = size - split;
    }
    if !timeout(TIMEOUT, decoder.wait()).await??.success() || offset != 0 {
        return Err(io::Error::other("media decoder failed"));
    }
    Ok(())
}

pub(super) fn music_source(
    uri: &str,
    failed: Arc<AtomicBool>,
    mut stop: oneshot::Receiver<()>,
) -> Result<Box<dyn Source + Send>, String> {
    let key = music::track_id(uri).ok_or("Недопустимый адрес записи")?;
    if !helpers::can_stream_music() {
        return Err(MISSING.into());
    }
    let url = tokio::runtime::Handle::current().block_on(async {
        tokio::select! {
            _=&mut stop => Err("Воспроизведение остановлено".into()),
            result=resolve(key)=>result,
        }
    })?;
    Ok(Box::new(source(Input::Public(url), failed, stop)?))
}

pub(super) fn local_source(
    path: PathBuf,
    format: &'static str,
    failed: Arc<AtomicBool>,
    stop: oneshot::Receiver<()>,
) -> Result<Box<dyn Source + Send>, String> {
    Ok(Box::new(source(Input::File(path, format), failed, stop)?))
}

fn source(
    input: Input,
    failed: Arc<AtomicBool>,
    stop: oneshot::Receiver<()>,
) -> Result<Decoded, String> {
    let bin = helpers::ffmpeg().ok_or("Для этого формата нужен FFmpeg")?;
    let (changes, mut requests) = mpsc::unbounded_channel::<Request>();
    let (tx, rx) = mpsc::channel(10);
    let worker = tokio::spawn(async move {
        let decode = async {
            let mut request = (Duration::ZERO, tx);
            loop {
                // Keep one sender until we have recorded a decoder error, so a
                // failed request cannot look like the natural end of the track.
                let guard = request.1.clone();
                let next = tokio::select! {
                    r=requests.recv()=>r,
                    result=pump(&input,bin,request)=>{
                        if result.is_err() {failed.store(true,Ordering::Release);}
                        drop(guard);
                        requests.recv().await
                    }
                };
                match next {
                    Some(new) => request = new,
                    None => break,
                }
            }
        };
        tokio::select! { biased; _=stop=>(), ()=decode=>() }
    });
    let mut decoded = Decoded {
        rx,
        changes,
        worker,
        samples: Vec::new().into_iter(),
    };
    // Called on the decoder worker. Treat an empty FFmpeg pipe as an
    // opening failure, before touching the audio device. Keep the first PCM.
    decoded.samples = decoded
        .rx
        .blocking_recv()
        .ok_or("Нет аудиоданных")?
        .into_iter();
    Ok(decoded)
}

struct Decoded {
    rx: mpsc::Receiver<Vec<f32>>,
    changes: mpsc::UnboundedSender<Request>,
    worker: tokio::task::JoinHandle<()>,
    samples: std::vec::IntoIter<f32>,
}
impl Drop for Decoded {
    fn drop(&mut self) {
        self.worker.abort();
    }
}
impl Iterator for Decoded {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.samples.len() == 0 {
            self.samples = self.rx.blocking_recv()?.into_iter();
        }
        self.samples.next()
    }
}
impl Source for Decoded {
    fn channels(&self) -> u16 {
        CHANNELS
    }
    fn sample_rate(&self) -> u32 {
        RATE
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let (tx, rx) = mpsc::channel(10);
        self.changes
            .send((pos, tx))
            .map_err(|_| SeekError::Other(Box::new(io::Error::other("stream ended"))))?;
        self.rx = rx;
        self.samples = Vec::new().into_iter();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_https_media_urls() {
        assert!(public_media_url(
            "https://cdn.googlevideo.com/videoplayback?id=12"
        ));
        for bad in [
            "https://cdn.googlevideo.com.host.com/a",
            "file:///etc/passwd",
            "http://cdn.googlevideo.com/a",
            "https://user@a.googlevideo.com/a",
        ] {
            assert!(!public_media_url(bad));
        }
    }
    #[tokio::test]
    async fn ffmpeg_decodes_seeks_and_stops() {
        if helpers::ffmpeg().is_none() {
            return;
        }
        let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/audio/short.mp3");
        tokio::task::spawn_blocking(move || {
            let (stop, rx) = oneshot::channel();
            let failed = Arc::new(AtomicBool::new(false));
            let mut source = source(Input::File(file, "mp3"), failed.clone(), rx).unwrap();
            assert!(source.by_ref().take(5000).any(|s| s.abs() > 0.02));
            source.try_seek(Duration::from_millis(1000)).unwrap();
            let rest = source.by_ref().count();
            assert!((45000..75000).contains(&rest), "{rest}");
            assert!(!failed.load(Ordering::Acquire));
            source.try_seek(Duration::from_millis(0)).unwrap();
            assert!(source.next().is_some());
            drop(stop);
            // Wait for actual worker termination before draining the pipe.
            // A tight consumer competing with the stop signal is scheduler-dependent.
            tokio::runtime::Handle::current().block_on(async {
                timeout(Duration::from_secs(3), &mut source.worker)
                    .await
                    .unwrap()
                    .unwrap();
            });
            assert!(source.count() <= 11 * 4096);
        })
        .await
        .unwrap();
    }
}
