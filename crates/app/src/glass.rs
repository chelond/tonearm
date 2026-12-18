//! The shell is one opaque image. Only a change to the window geometry,
//! docking or colour palette invalidates it. A small preview backs the panes
//! during a resize, so rendering and blurring never block the UI thread.
use crate::{AppWindow, GlassLayout, Theme};
use image::imageops::{FilterType, fast_blur, resize};
use slint::{Color, ComponentHandle, Global, Image, Rgb8Pixel, SharedPixelBuffer};
use tokio::sync::watch;

type Pixels = SharedPixelBuffer<Rgb8Pixel>;
const WIDTH: u32 = 900;
const HEIGHT: u32 = 600;

pub fn install(window: &AppWindow, runtime: &tokio::runtime::Handle) {
    // At most one render is running and only the latest resize survives.
    let (tx, mut rx) = watch::channel(None);
    let weak = window.as_weak();
    window.on_prepare_glass(move || {
        if let Some(w) = weak.upgrade() {
            let layout = w.get_glass_layout();
            // Cancel pending work on a quick resize A → B → A if A is
            // already on screen. Keep the last good image for reuse.
            let request = (w.get_liquid_glass()
                && !w.get_scene_ready()
                && layout.width > 0
                && layout.height > 0)
                .then_some(layout);
            tx.send_if_modified(|old| {
                if *old == request {
                    return false;
                }
                *old = request;
                true
            });
        }
    });
    let weak = window.as_weak();
    runtime.spawn(async move {
        // Classic-only sessions never allocate the artwork.
        let mut cached = None;
        while rx.changed().await.is_ok() {
            if rx.borrow().is_none() {
                continue;
            }
            if cached.is_some() {
                // Wait for a quiet interval rather than repeatedly rendering
                // stale full-window frames during a continuous resize.
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() { return; }
                        rx.mark_changed();
                        continue;
                    }
                    () = tokio::time::sleep(std::time::Duration::from_millis(90)) => {}
                }
            } else {
                let Ok(images) = tokio::task::spawn_blocking(textures).await else {
                    return;
                };
                cached = Some(images.clone());
                let _ = weak.upgrade_in_event_loop(move |w| {
                    let theme = Theme::get(&w);
                    theme.set_field(Image::from_rgb8(images.0));
                    theme.set_frost(Image::from_rgb8(images.1));
                    if w.get_mini_open() {
                        crate::mini::sync(&w);
                    }
                });
            }
            let Some(layout) = rx.borrow_and_update().clone() else {
                continue;
            };
            let Some((sharp, blurred)) = cached.clone() else {
                continue;
            };
            let Ok((layout, pixels)) = tokio::task::spawn_blocking(move || {
                let pixels = render(&layout, &sharp, &blurred);
                (layout, pixels)
            })
            .await
            else {
                return;
            };
            if !rx.has_changed().unwrap_or(true) {
                let _ = weak.upgrade_in_event_loop(move |w| {
                    // A change can arrive while this callback waits for the UI.
                    if !w.get_liquid_glass() || w.get_glass_layout() != layout {
                        w.invoke_prepare_glass();
                        return;
                    }
                    w.set_glass_scene(Image::from_rgb8(pixels));
                    w.set_rendered_layout(layout);
                });
            }
        }
    });
}

type Rgb = [f32; 3];

fn rgb(c: Color) -> Rgb {
    [c.red() as f32, c.green() as f32, c.blue() as f32]
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

// Normalized UVs are shared by all panels. Use the same coordinates on
// high-DPI and software backends; pointers still use Slint's logical pixels.
fn sample(tex: &Pixels, u: f32, v: f32) -> Rgb {
    let stride = tex.width() as usize;
    let x = u.clamp(0., 1.) * (tex.width() - 1) as f32;
    let y = v.clamp(0., 1.) * (tex.height() - 1) as f32;
    let i = (x as usize).min(stride - 2);
    let j = (y as usize).min(tex.height() as usize - 2);
    let at = |i: usize| {
        let c = tex.as_slice()[i];
        [c.r as f32, c.g as f32, c.b as f32]
    };
    let line = |p: usize| mix(at(p), at(p + 1), x - i as f32);
    mix(
        line(j * stride + i),
        line((j + 1) * stride + i),
        y - j as f32,
    )
}

struct Pane {
    center: [f32; 2],
    half: [f32; 2],
    radius: f32,
    tint: Rgb,
    density: f32,
}

impl Pane {
    fn new(bounds: [f32; 4], radius: i32, tint: Color, density: f32) -> Self {
        let [left, top, right, bottom] = bounds;
        Self {
            center: [(left + right) * 0.5, (top + bottom) * 0.5],
            half: [(right - left) * 0.5, (bottom - top) * 0.5],
            radius: radius as f32,
            tint: rgb(tint),
            density,
        }
    }

    /// Distance inside a rounded rectangle and the outward unit normal.
    fn surface(&self, x: f32, y: f32) -> (f32, f32, f32) {
        let dx = x - self.center[0];
        let dy = y - self.center[1];
        let u = self.half[0] - dx.abs();
        let v = self.half[1] - dy.abs();
        if u < self.radius && v < self.radius {
            let a = self.radius - u;
            let b = self.radius - v;
            let length = (a * a + b * b).sqrt();
            (
                self.radius - length,
                dx.signum() * a / length,
                dy.signum() * b / length,
            )
        } else if u < v {
            (u, dx.signum(), 0.)
        } else {
            (v, 0., dy.signum())
        }
    }
}

fn dimensions(w: f32, h: f32) -> (u32, u32) {
    // Bound the cached surface to roughly 6 MiB, even on a 4K monitor.
    let scale = (2_000_000.0 / (w * h)).sqrt().min(1.).min(2400. / w.max(h));
    (
        (w * scale).round().max(1.) as u32,
        (h * scale).round().max(1.) as u32,
    )
}

fn render(layout: &GlassLayout, field: &Pixels, frost: &Pixels) -> Pixels {
    let (w, h) = (layout.width as f32, layout.height as f32);
    let (g, gap) = (layout.gutter as f32, layout.gap as f32);
    let right = w - g;
    let bottom = h - g;
    let bar = bottom - layout.bar as f32;
    let side = g + layout.sidebar as f32;
    let dock = right - layout.queue as f32;
    let page_end = if layout.queue == 0 { right } else { dock - gap };
    let dense = |light: f32, dark: f32| {
        if layout.dense {
            0.96
        } else if layout.light {
            light
        } else {
            dark
        }
    };
    let panel = |rect| Pane::new(rect, layout.radius, layout.panel, dense(0.7, 0.59));
    let nav = panel([g, g, side, bar - gap]);
    let page = Pane::new(
        [side + gap, g, page_end, bar - gap],
        layout.radius,
        layout.bg,
        dense(0.79, 0.69),
    );
    let queue = panel([dock, g, right, bar - gap]);
    let player = Pane::new(
        [g, bar, right, bottom],
        layout.player_radius,
        layout.panel,
        dense(0.68, 0.54),
    );
    let bg = rgb(layout.bg);
    let (width, height) = dimensions(w, h);
    let mut scene = Pixels::new(width, height);
    let dx = w / width as f32;
    let dy = h / height as f32;
    for (j, row) in scene
        .make_mut_slice()
        .chunks_exact_mut(width as usize)
        .enumerate()
    {
        let y = (j as f32 + 0.5) * dy;
        let v = y / h;
        for (i, pixel) in row.iter_mut().enumerate() {
            let x = (i as f32 + 0.5) * dx;
            let u = x / w;
            let pane = if y > bar - 0.5 * gap {
                &player
            } else if x < side + 0.5 * gap {
                &nav
            } else if layout.queue > 0 && x > dock - 0.5 * gap {
                &queue
            } else {
                &page
            };
            let (d, nx, ny) = pane.surface(x, y);
            let edge = (1. - d / 10.).clamp(0., 1.);
            let mut c = if d < -0.5 {
                // Wallpaper seen through the gaps. A soft contact shadow
                // follows the outline, avoiding per-frame drop shadows.
                let shade = (1. + d / 9.).clamp(0., 1.);
                let ambient = if layout.light { 0.5 } else { 0.1 };
                mix(sample(field, u, v), bg, ambient + 0.26 * shade * shade)
            } else {
                // The curved rim bends the scenery towards the centre and
                // gradually reveals a sharper reflection of the light field.
                let shift = edge * edge * 24.;
                let su = (x - nx * shift) / w;
                let sv = (y - ny * shift) / h;
                let mut color = sample(frost, su, sv);
                if d < 10. {
                    color = mix(color, sample(field, su, sv), edge * edge);
                }
                let body = mix(color, pane.tint, pane.density);
                let gloss =
                    (0.058 - 0.074 * u - 0.082 * v).max(0.) + (0.03 * u + 0.04 * v - 0.044).max(0.);
                mix(body, [255.; 3], gloss)
            };
            if (-0.5..9.).contains(&d) {
                let shine = ((nx + ny) * std::f32::consts::FRAC_1_SQRT_2).abs();
                let direction = (0.52 - nx * 0.25 - ny * 0.34).clamp(0., 1.);
                let rim = (1. - (d - 0.55).abs() / 1.15).max(0.);
                let inner = (1. - (d - 2.2).abs() / 2.).max(0.);
                let glint = (0.15 + 0.21 * shine + 0.32 * direction) * rim
                    + inner * (0.02 + 0.058 * direction)
                    + 0.024 * edge;
                c = mix(c, [232., 247., 255.], glint);
            }
            *pixel = Rgb8Pixel {
                r: c[0] as u8,
                g: c[1] as u8,
                b: c[2] as u8,
            };
        }
    }
    scene
}

fn textures() -> (Pixels, Pixels) {
    let field = image::RgbImage::from_fn(WIDTH, HEIGHT, |i, j| {
        let x = i as f32 / WIDTH as f32;
        let y = j as f32 / HEIGHT as f32;
        image::Rgb(light(x, y))
    });
    let small = resize(&field, WIDTH / 3, HEIGHT / 3, FilterType::Triangle);
    let frost = fast_blur(&small, 4.5);
    let pixels =
        |img: image::RgbImage| Pixels::clone_from_slice(img.as_raw(), img.width(), img.height());
    (pixels(field), pixels(frost))
}

// The wide pools of light carry through the frosted regions. Narrow highlights
// stay sharp in the gaps and around the curved edges of the individual panes.
fn light(x: f32, y: f32) -> [u8; 3] {
    let pool =
        |u: f32, v: f32, rx: f32, ry: f32| (-((x - u) / rx).powi(2) - ((y - v) / ry).powi(2)).exp();
    let mut color = [12.0, 15.0, 40.0];
    let mut add = |weight: f32, rgb: [f32; 3]| {
        for (c, a) in color.iter_mut().zip(rgb) {
            *c += a * weight;
        }
    };
    add(pool(0.06, 0.02, 0.32, 0.44), [11., 125., 192.]);
    add(pool(0.39, 0.12, 0.25, 0.24), [73., 58., 164.]);
    add(pool(0.79, 0.09, 0.29, 0.24), [150., 65., 149.]);
    add(pool(1.05, 0.24, 0.24, 0.29), [155., 73., 33.]);
    add(pool(0.07, 0.8, 0.3, 0.28), [79., 47., 154.]);
    add(pool(0.51, 1.05, 0.35, 0.27), [18., 115., 156.]);
    add(pool(1., 0.78, 0.24, 0.4), [53., 57., 176.]);

    // Two folded ribbons running in opposite directions, with a bright edge,
    // a dark underside and soft light spreading out from the fold.
    let a = y - 0.64 - 0.21 * (5.9 * x - 1.26).sin() - 0.23 * x;
    let b = y - 0.03 - 0.2 * (6.2 * x + 0.2).cos() - 0.06 * (11. * x).sin();
    for (d, hue, weight) in [
        (a, [16., 92., 120.], 0.92 - 0.39 * x),
        (b, [85., 65., 95.], 0.35 + 0.72 * x),
    ] {
        let band = |shift: f32, width: f32| (-((d - shift) / width).powi(2)).exp() * weight;
        add(band(-0.035, 0.12), hue);
        add(band(0.034, 0.045), [-30., -44., -59.]);
        add(band(0., 0.013), [66., 84., 93.]);
        add(band(0.002, 0.0025), [104., 114., 116.]);
    }
    color.map(|x| x.clamp(0., 255.) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_stays_inside_its_budget_on_portrait_and_4k_displays() {
        for (w, h) in [
            (960, 600),
            (1280, 800),
            (1258, 1374),
            (3440, 1440),
            (3840, 2160),
            (2160, 3840),
        ] {
            let (width, height) = dimensions(w as f32, h as f32);
            assert!(width * height * 3 <= 6 * 1024 * 1024);
            assert!((width as f32 / height as f32 - w as f32 / h as f32).abs() < 0.003);
            if w <= 1280 {
                assert_eq!((width, height), (w, h));
            }
        }
    }

    #[test]
    fn lens_normals_follow_the_rounded_edge() {
        let p = Pane::new([10., 10., 210., 110.], 20, Color::default(), 0.7);
        assert!(p.surface(11., 11.).0 < 0.);
        assert_eq!(p.surface(11., 50.), (1., -1., 0.));
        assert_eq!(p.surface(50., 110.), (0., 0., 1.));
        let (d, nx, ny) = p.surface(16., 16.);
        assert!(d > 0. && nx < 0. && ny < 0.);
        assert!((nx * nx + ny * ny - 1.).abs() < 0.0001);
    }

    #[test]
    fn stable_glass_textures_have_a_bounded_footprint() {
        let (field, frost) = textures();
        assert_eq!(field.width(), frost.width() * 3);
        assert_eq!(field.height(), frost.height() * 3);
        assert!(field.as_bytes().len() + frost.as_bytes().len() < 2 * 1024 * 1024);
        for tex in [field, frost] {
            let range = tex.as_slice().iter().map(|p| p.b);
            assert!(range.clone().max().unwrap() - range.min().unwrap() > 100);
        }
    }
}
