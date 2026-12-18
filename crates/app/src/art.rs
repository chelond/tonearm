//! Share artwork between visible rows. Decode, downsample and blur off the UI
//! thread. Only construct Slint Images (which are not Send) in its event loop.
use crate::{CoverTarget, Senders, ui_state};
use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tonearm_core::covers::Cover;

const BUDGET: usize = 16 * 1024 * 1024;
const BLUR: u32 = 160;

#[derive(Clone, Hash, PartialEq, Eq)]
struct Key {
    url: String,
    size: u32,
    deck: bool,
}

#[derive(Clone)]
pub struct Artwork {
    pub image: Image,
    pub backdrop: Option<Image>,
    pub accent: [u8; 3],
    pub url: String,
    bytes: usize,
}

enum Pixels {
    Rgb(SharedPixelBuffer<Rgb8Pixel>),
    Rgba(SharedPixelBuffer<Rgba8Pixel>),
}

struct Prepared {
    image: Pixels,
    backdrop: Option<SharedPixelBuffer<Rgba8Pixel>>,
    accent: [u8; 3],
    bytes: usize,
}

impl Prepared {
    fn new(cover: Cover, deck: bool) -> Self {
        let Cover {
            width,
            height,
            color,
            accent,
            ..
        } = cover;
        let (pixels, _) = color.as_chunks::<4>();
        let image = if pixels.iter().all(|p| p[3] == 255) {
            let mut rgb = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
            for (p, src) in rgb.make_mut_slice().iter_mut().zip(pixels) {
                *p = Rgb8Pixel {
                    r: src[0],
                    g: src[1],
                    b: src[2],
                };
            }
            Pixels::Rgb(rgb)
        } else {
            Pixels::Rgba(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &color, width, height,
            ))
        };
        let backdrop = if deck {
            image::RgbaImage::from_raw(width, height, color).map(|mut img| {
                for pixel in img.pixels_mut() {
                    pixel.0[3] = 255;
                }
                let small = image::imageops::resize(
                    &img,
                    BLUR,
                    BLUR,
                    image::imageops::FilterType::Triangle,
                );
                let blurred = image::imageops::fast_blur(&small, 15.);
                SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(blurred.as_raw(), BLUR, BLUR)
            })
        } else {
            None
        };
        let bytes = (width * height * 4 + if deck { BLUR * BLUR * 4 } else { 0 }) as usize;
        Self {
            image,
            backdrop,
            accent,
            bytes,
        }
    }

    fn finish(self, url: String) -> Artwork {
        Artwork {
            url,
            accent: self.accent,
            bytes: self.bytes,
            backdrop: self.backdrop.map(Image::from_rgba8),
            image: match self.image {
                Pixels::Rgb(rgb) => Image::from_rgb8(rgb),
                Pixels::Rgba(buf) => Image::from_rgba8(buf),
            },
        }
    }
}

/// Composite the album tint and contrast gradient at the resolution of the
/// already blurred artwork. Slint retains this binding until the song or
/// palette changes. The premultiplied pixels still let the glass show through.
pub fn listening_backdrop(source: Image, base: slint::Color, strength: f32, light: bool) -> Image {
    let Some(mut pixels) = source.to_rgba8() else {
        return source;
    };
    let width = pixels.width() as usize;
    let height = pixels.height() as usize;
    if width == 0 || height == 0 {
        return source;
    }
    let start = if light { 0.34 } else { 0.18 };
    let strength = strength.clamp(0., 1.);
    for (y, row) in pixels.make_mut_slice().chunks_exact_mut(width).enumerate() {
        for (x, p) in row.iter_mut().enumerate() {
            let t = 0.62 * x as f32 / width as f32 + 0.38 * y as f32 / height as f32;
            let tint = if t < 0.71 {
                start + (0.74 - start) * t / 0.71
            } else {
                0.74 - 0.22 * (t - 0.71) / 0.29
            };
            let art = strength * (1. - tint);
            let channel = |c: u8, bg: u8| (c as f32 * art + bg as f32 * tint).round() as u8;
            *p = Rgba8Pixel {
                r: channel(p.r, base.red()),
                g: channel(p.g, base.green()),
                b: channel(p.b, base.blue()),
                a: (255. * (tint + art)).round() as u8,
            };
        }
    }
    Image::from_rgba8_premultiplied(pixels)
}

#[derive(Default)]
struct Cache {
    recent: VecDeque<(Key, Artwork)>,
    pending: HashMap<Key, Vec<CoverTarget>>,
    bytes: usize,
}

impl Cache {
    fn get(&mut self, key: &Key) -> Option<Artwork> {
        let i = self.recent.iter().position(|(k, _)| k == key)?;
        let item = self.recent.remove(i)?;
        let cover = item.1.clone();
        self.recent.push_front(item);
        Some(cover)
    }
    fn insert(&mut self, key: Key, art: Artwork) {
        self.bytes += art.bytes;
        self.recent.push_front((key, art));
        while self.bytes > BUDGET || self.recent.len() > 256 {
            if let Some((_, art)) = self.recent.pop_back() {
                self.bytes -= art.bytes;
            } else {
                break;
            }
        }
    }
}

thread_local! {
    static CACHE:RefCell<Cache>=RefCell::default();
}

pub fn clear() {
    CACHE.with_borrow_mut(|c| {
        c.recent.clear();
        c.bytes = 0;
    });
}

pub fn request(s: &Senders, url: String, size: u32, target: CoverTarget) {
    let key = Key {
        url,
        size,
        deck: matches!(target, CoverTarget::Deck(_)),
    };
    let weak = s.window.clone();
    if let Some(art) = CACHE.with_borrow_mut(|c| c.get(&key)) {
        // A visible row can ask for its image while the model is being updated.
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(w) = weak.upgrade() {
                ui_state::with(|st| st.on_cover(&w, &target, &art));
            }
        });
        return;
    }
    let priority = key.deck || matches!(target, CoverTarget::Page(_) | CoverTarget::Sleeve(_));
    let already_loading = CACHE.with_borrow_mut(|c| {
        let waiting = c.pending.entry(key.clone()).or_default();
        let ongoing = !waiting.is_empty();
        if !waiting.contains(&target) {
            waiting.push(target);
        }
        ongoing
    });
    if already_loading {
        return;
    }
    let senders = s.clone();
    s.rt.spawn(async move {
        let permit = if priority {
            None
        } else {
            senders.cover_jobs.clone().acquire_owned().await.ok()
        };
        let result = async {
            #[cfg(debug_assertions)]
            if let Some(seed) = key.url.strip_prefix("preview:") {
                return Ok(crate::preview_cover(seed, key.size.min(400)));
            }
            senders.covers.get(&key.url, key.size).await
        }
        .await;
        let deck = key.deck;
        let prepared = match result {
            Ok(cover) => tokio::task::spawn_blocking(move || Prepared::new(cover, deck))
                .await
                .ok(),
            Err(e) => {
                tracing::debug!(%e,"cover not loaded");
                None
            }
        };
        drop(permit);
        let _ = weak.upgrade_in_event_loop(move |w| {
            let targets = CACHE.with_borrow_mut(|c| c.pending.remove(&key).unwrap_or_default());
            if let Some(data) = prepared {
                let art = data.finish(key.url.clone());
                CACHE.with_borrow_mut(|c| c.insert(key, art.clone()));
                ui_state::with(|st| {
                    for target in targets {
                        st.on_cover(&w, &target, &art);
                    }
                });
            } else {
                for target in targets {
                    if let CoverTarget::Deck(uri) = target {
                        senders.run(ui_state::with(|st| {
                            st.deck_cover_failed(&w, &uri, &key.url)
                        }));
                    }
                }
            }
        });
    });
}

/// Prime the same in-memory cache used by the desktop so the UI test never
/// needs the Music CDN. The returned artwork can also simulate a late result.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn cached_square(url: &str, size: u32) -> Artwork {
    let key = Key {
        url: url.into(),
        size,
        deck: false,
    };
    let art = Artwork {
        image: Image::from_rgb8(SharedPixelBuffer::new(size, size)),
        backdrop: None,
        accent: [40, 100, 140],
        url: url.into(),
        bytes: (size * size * 3) as usize,
    };
    CACHE.with_borrow_mut(|cache| cache.insert(key, art.clone()));
    art
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listening_backdrop_preserves_the_original_and_premultiplies_alpha() {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(80, 60);
        let white = Rgba8Pixel {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };
        pixels.make_mut_slice().fill(white);
        let original = Image::from_rgba8(pixels);
        let base = slint::Color::from_rgb_u8(40, 65, 110);
        let shaded = listening_backdrop(original.clone(), base, 0.48, false);
        assert_eq!(shaded.size(), original.size());
        assert_eq!(original.to_rgba8().unwrap().as_slice()[0], white);
        let out = shaded.to_rgba8_premultiplied().unwrap();
        assert!(
            out.as_slice()
                .iter()
                .all(|p| p.b <= p.a && p.a < 255 && p.b > p.r)
        );
        assert!(out.as_slice()[0].r > out.as_slice()[40 * 80 + 60].r);
        assert_eq!(
            listening_backdrop(Image::default(), base, 0.5, true)
                .size()
                .width,
            0
        );
    }

    #[test]
    fn only_deck_art_needs_a_blurred_copy() {
        let cover = Cover {
            url: "sleeve:demo".into(),
            width: 64,
            height: 64,
            color: vec![255; 64 * 64 * 4],
            accent: [1, 2, 3],
        };
        let thumb = Prepared::new(cover.clone(), false);
        assert!(thumb.backdrop.is_none());
        let deck = Prepared::new(cover, true);
        assert_eq!(deck.backdrop.unwrap().width(), BLUR);
        assert!(deck.bytes > thumb.bytes);
    }
}
