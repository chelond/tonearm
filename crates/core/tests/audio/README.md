# Synthetic audio fixtures

These are short mono sine tones generated locally with FFmpeg for automated
metadata, decoding, playback and seek tests. There are no sampled recordings.
The Cyrillic titles and album tags are test data.

| File | Codec | Rate | Title | Track tag |
| --- | --- | --- | --- | --- |
| short.flac | FLAC | 16,000 Hz | Эхо | 1 |
| short.ogg | Vorbis | 16,000 Hz | Озёра | 2 |
| short.mp3 | MP3 | 22,050 Hz | Маяк | 3/8 |

The shared artist is «Лунный свет» and the album is «Полночь». The MP3 is
longer than one second so the tests can seek backwards and forwards. The
other two are a quarter of a second each. Keep this directory limited to
those three audio files since the integration test scans it as a library.
