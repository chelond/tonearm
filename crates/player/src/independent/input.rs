//! Progressive MP3 reader. Networking is asynchronous. Only the decoder worker
//! waits for data. A private, anonymous scratch file permits backward seeking
//! without keeping an entire mix in RAM or retaining it after playback.
use rodio::{Decoder, Source};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tonearm_core::catalog::{audius, files};

const LIMIT: u64 = 256 * 1024 * 1024;
type Packet = Result<Vec<u8>, ()>;

struct Stream {
    chunks: mpsc::Receiver<Packet>,
    worker: tokio::task::JoinHandle<()>,
    file: File,
    received: u64,
    length: Option<u64>,
    eof: bool,
    failed: Arc<AtomicBool>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Stream {
    fn new(
        mut response: reqwest::Response,
        failed: Arc<AtomicBool>,
        stop: oneshot::Receiver<()>,
    ) -> Result<Self, String> {
        let length = response.content_length();
        if length.is_some_and(|n| n > LIMIT) {
            return Err("Поток больше 256 МБ".into());
        }
        let file = tempfile::tempfile().map_err(|_| "Не удалось создать временный буфер")?;
        let (tx, chunks) = mpsc::channel(24);
        let worker = tokio::spawn(async move {
            let pump = async {
                loop {
                    let packet =
                        match tokio::time::timeout(Duration::from_secs(20), response.chunk()).await
                        {
                            Ok(Ok(Some(bytes))) => Ok(bytes.to_vec()),
                            Ok(Ok(None)) => break,
                            _ => Err(()),
                        };
                    let done = packet.is_err();
                    if tx.send(packet).await.is_err() || done {
                        break;
                    }
                }
            };
            // A skipped track may be waiting in blocking_recv() during a network stall.
            // Dropping the sender closes that reader immediately.
            tokio::select! {
                _ = stop => (),
                () = pump => (),
            }
        });
        Ok(Self {
            chunks,
            worker,
            file,
            received: 0,
            length,
            eof: false,
            failed,
        })
    }

    fn extend(&mut self, pos: u64) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(self.received))?;
        while !self.eof && self.received <= pos {
            match self.chunks.blocking_recv() {
                None => {
                    self.eof = true;
                    if self.length.is_some_and(|n| n != self.received) {
                        return Err(io::Error::other("short response"));
                    }
                    self.length = Some(self.received);
                }
                Some(Ok(bytes)) if self.received + bytes.len() as u64 <= LIMIT => {
                    self.file.write_all(&bytes)?;
                    self.received += bytes.len() as u64;
                }
                _ => return Err(io::Error::other("stream interrupted")),
            }
        }
        self.file.seek(SeekFrom::Start(pos))?;
        Ok(())
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let pos = self.file.stream_position()?;
        if pos >= self.received
            && !self.eof
            && let Err(e) = self.extend(pos)
        {
            self.failed.store(true, Ordering::Relaxed);
            self.eof = true;
            return Err(e);
        }
        self.file.read(buf)
    }
}

impl Seek for Stream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::End(n) => self.length.and_then(|v| v.checked_add_signed(n)),
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.file.stream_position()?.checked_add_signed(n),
        }
        .filter(|v| *v <= LIMIT)
        .ok_or_else(|| io::Error::other("invalid stream offset"))?;
        self.file.seek(SeekFrom::Start(target))
    }
}

pub(super) fn open(
    uri: &str,
    backend: &super::Backend,
    failed: Arc<AtomicBool>,
    mut stop: oneshot::Receiver<()>,
) -> Result<Box<dyn Source + Send>, String> {
    if let Some(path) = files::path(uri) {
        if !path.is_file() {
            return Err("Файл перемещён или удалён. Обновите медиатеку.".into());
        }
        if let Some(format) = files::external_format(&path) {
            return super::external::local_source(path, format, failed, stop);
        }
        let file = File::open(path).map_err(|_| "Не удалось открыть аудиофайл")?;
        return Decoder::try_from(file)
            .map(|d| Box::new(d) as Box<dyn Source + Send>)
            .map_err(|_| "Повреждённый или неподдерживаемый файл".into());
    }
    let http = match backend {
        super::Backend::Navidrome(client) => {
            let response = tokio::runtime::Handle::current().block_on(async {
                tokio::select! {
                    _=&mut stop=>Err("Воспроизведение остановлено".to_owned()),
                    result=client.stream(uri)=>result,
                }
            })?;
            return decode(response, failed, stop);
        }
        super::Backend::Public(http) => http,
    };
    if uri.starts_with("music:track:") {
        return super::external::music_source(uri, failed, stop);
    }
    let url = audius::stream_url(uri).ok_or("Источник трека не поддерживается")?;
    let response = tokio::runtime::Handle::current().block_on(async {
        tokio::select! {
            _ = &mut stop => Err("Воспроизведение остановлено"),
            result = http.get(url).send() => result.map_err(|_| "Нет связи с Audius. Проверьте подключение."),
        }
    })?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            429 => "Audius ограничил запросы. Попробуйте позже.".into(),
            401 | 403 | 404 => "Этот трек недоступен для свободного прослушивания.".into(),
            code => format!("Ошибка потока Audius (HTTP {code})"),
        });
    }
    decode(response, failed, stop)
}

fn decode(
    response: reqwest::Response,
    failed: Arc<AtomicBool>,
    stop: oneshot::Receiver<()>,
) -> Result<Box<dyn Source + Send>, String> {
    let stream = Stream::new(response, failed, stop)?;
    let len = stream.length;
    let mut builder = Decoder::builder()
        .with_data(stream)
        .with_hint("mp3")
        .with_seekable(true);
    if let Some(len) = len {
        builder = builder.with_byte_len(len);
    }
    builder
        .build()
        .map(|d| Box::new(d) as Box<dyn Source + Send>)
        .map_err(|_| "Не удалось декодировать аудиопоток".into())
}

#[cfg(test)]
#[tokio::test]
async fn navidrome_stream_uses_only_the_configured_server() {
    use tonearm_core::catalog::navidrome;
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config =
        navidrome::settings(&format!("http://{}", server.local_addr().unwrap()), "").unwrap();
    let client = navidrome::Client::new(&config, tonearm_core::Secret::new("mock")).unwrap();
    assert!(client.stream("music:track:unrelated").await.is_err());
    let worker = std::thread::spawn(move || {
        let (mut conn, _) = server.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut buf = [0; 2048];
        let mut n = 0;
        while !String::from_utf8_lossy(&buf[..n]).contains("maxBitRate=320") {
            let count = conn.read(&mut buf[n..]).unwrap();
            assert!(count > 0);
            n += count;
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        assert!(req.starts_with("POST /rest/stream.view HTTP/"));
        assert!(req.contains("id=track42"));
        let mp3 = include_bytes!("../../../core/tests/audio/short.mp3");
        write!(conn,"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",mp3.len()).unwrap();
        conn.write_all(mp3).unwrap();
    });
    tokio::task::spawn_blocking(move || {
        let (_tx, rx) = oneshot::channel();
        let mut source = open(
            "nav:track:track42",
            &super::Backend::Navidrome(client),
            Arc::default(),
            rx,
        )
        .unwrap();
        assert!(source.by_ref().take(4000).any(|s| s.abs() > 0.02));
    })
    .await
    .unwrap();
    worker.join().unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    const MP3: &[u8] = include_bytes!("../../../core/tests/audio/short.mp3");

    #[tokio::test]
    async fn stream_decodes_and_seeks_without_a_network_or_a_device() {
        let response = http::Response::builder()
            .header("Content-Type", "audio/mpeg")
            .body(reqwest::Body::from(MP3))
            .unwrap();
        tokio::task::spawn_blocking(move || {
            let flag = Arc::new(AtomicBool::new(false));
            let (_stop, rx) = oneshot::channel();
            let mut source = decode(response.into(), flag.clone(), rx).unwrap();
            assert!(source.by_ref().take(2000).any(|s| s.abs() > 0.02));
            source.try_seek(Duration::from_millis(1000)).unwrap();
            assert!(source.by_ref().take(2000).any(|s| s.abs() > 0.02));
            source.try_seek(Duration::from_millis(200)).unwrap();
            assert!(source.count() > 22_050);
            assert!(!flag.load(Ordering::Relaxed));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn short_packets_can_be_replayed_and_errors_are_reported() {
        let (tx, chunks) = mpsc::channel(10);
        tx.send(Ok(vec![3, 4, 5])).await.unwrap();
        tx.send(Ok(vec![6, 7, 8])).await.unwrap();
        tx.send(Err(())).await.unwrap();
        let worker = tokio::spawn(async {});
        tokio::task::spawn_blocking(move || {
            let mut reader = Stream {
                chunks,
                worker,
                file: tempfile::tempfile().unwrap(),
                received: 0,
                length: None,
                eof: false,
                failed: Arc::default(),
            };
            let mut buf = [0; 5];
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(buf, [3, 4, 5, 6, 7]);
            reader.seek(SeekFrom::Start(1)).unwrap();
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(buf, [4, 5, 6, 7, 8]);
            assert!(reader.read_exact(&mut buf).is_err());
            assert!(reader.failed.load(Ordering::Relaxed));
            assert!(reader.seek(SeekFrom::Start(LIMIT + 1)).is_err());
        })
        .await
        .unwrap();
    }

    #[test]
    fn supported_files_decode_to_audio() {
        let http = super::super::Backend::Public(reqwest::Client::new());
        for ext in ["mp3", "flac", "ogg"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../core/tests/audio/short.{ext}"));
            let uri = url::Url::from_file_path(path.canonicalize().unwrap()).unwrap();
            let mut audio =
                open(uri.as_str(), &http, Arc::default(), oneshot::channel().1).unwrap();
            assert!(audio.any(|s| s.abs() > 0.02), "{ext}");
        }
    }
}
