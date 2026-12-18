//! Artwork for editorial collections and untagged albums. Rendered locally at the
//! requested pixel density. The same seed gives a consistent jacket across views.
use crate::covers::Cover;

type Ink = [u8; 3];
const INKS: [(Ink, Ink, Ink); 8] = [
    ([61, 24, 52], [252, 84, 56], [255, 213, 122]),
    ([17, 18, 59], [90, 63, 212], [144, 246, 247]),
    ([51, 15, 48], [218, 55, 121], [255, 166, 121]),
    ([6, 45, 65], [12, 152, 146], [246, 225, 164]),
    ([69, 27, 19], [211, 92, 32], [255, 223, 119]),
    ([35, 14, 66], [137, 70, 199], [255, 169, 208]),
    ([7, 31, 66], [28, 105, 244], [226, 245, 219]),
    ([21, 40, 47], [65, 118, 92], [204, 237, 135]),
];

fn blend(a: Ink, b: Ink, t: f32) -> Ink {
    std::array::from_fn(|i| {
        (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * t.clamp(0., 1.)) as u8
    })
}

pub fn render(url: String, size: u32) -> Cover {
    let size = size.clamp(1, 1024);
    let digest = ring::digest::digest(&ring::digest::SHA256, url.as_bytes());
    let seed = digest.as_ref();
    let index = super::CHARTS
        .iter()
        .position(|(key, _, _)| url.strip_prefix("sleeve:") == Some(*key))
        .unwrap_or(usize::from(seed[0]) % INKS.len());
    let local = url == "sleeve:files";
    let (dark, mid, light) = if local {
        ([19, 28, 58], [67, 100, 178], [160, 237, 233])
    } else {
        INKS[index]
    };
    let mut color = Vec::with_capacity((size * size * 4) as usize);
    let mut noise = 17u32;
    let phase = f32::from(seed[1]) / 47.;
    let angle = phase * 0.35 - 1.;
    let (sin, cos) = angle.sin_cos();
    for row in 0..size {
        let y = (row as f32 + 0.5) / size as f32;
        for col in 0..size {
            let x = (col as f32 + 0.5) / size as f32;
            let u = (x - 0.5) * cos - (y - 0.5) * sin;
            let v = (x - 0.5) * sin + (y - 0.5) * cos;
            let r = u.hypot(v);
            let mut ink = blend(dark, mid, 0.2 + x * 0.3 + y * 0.5);
            match if local { 8 } else { index } {
                0 => {
                    // Hazy sun behind successive ridgelines.
                    if (x - 0.62).hypot(y - 0.39) < 0.254 {
                        ink = blend(light, mid, y * y);
                    }
                    for layer in 0..6 {
                        let n = layer as f32;
                        let ridge = 0.49
                            + n * 0.095
                            + 0.1 * (x * 4.6 + phase + n * 0.78).sin()
                            + 0.026 * (x * 13. + n).cos()
                            + 0.008 * (x * 35. + n * 1.6).sin();
                        if y > ridge {
                            ink = blend(mid, dark, 0.12 * n + 0.22 + 0.52 * (y - ridge));
                        }
                    }
                }
                1 => {
                    let k = ((u + 0.22 * (v * 5. + phase).sin()) * 11.).fract().abs();
                    ink = blend(ink, light, k * k * (1. - r * 0.9));
                    if r < 0.24 {
                        ink = blend(dark, mid, r * 3.3);
                    }
                    if r < 0.09 {
                        ink = light;
                    }
                }
                2 => {
                    let t = (v + (u * 6. + phase).sin() * 0.094 + (u * 18.).cos() * 0.02) * 19.;
                    if t.rem_euclid(1.) < 0.22 + 0.42 * (u + 0.5) {
                        ink = blend(light, mid, r);
                    } else {
                        ink = blend(dark, mid, (v + 0.55) * 0.82);
                    }
                }
                3 => {
                    let d = (u.abs() - 0.15).hypot(v);
                    ink = blend(dark, mid, 1. - d);
                    if (d * 18.).fract() < 0.42 && d < 0.32 {
                        ink = blend(light, mid, d * 1.9);
                    }
                    if d < 0.088 {
                        ink = light;
                    }
                }
                4 => {
                    // A checkerboard receding beneath a striped sun.
                    let d = y - 0.54;
                    ink = blend(dark, mid, 0.12 + 0.9 * y);
                    if (x - 0.5).hypot(y - 0.47) < 0.31
                        && (y < 0.36 || (y * 26.).fract() > y - 0.31)
                    {
                        ink = blend(light, mid, y * 0.85);
                    }
                    if d > 0. {
                        let col = ((x - 0.5) * 3. / (d + 0.11)).floor();
                        let line = (2.0 / (d + 0.11)).floor();
                        ink = if (col + line).rem_euclid(2.) < 1. {
                            blend(dark, mid, 0.15 + d)
                        } else {
                            blend(light, mid, 0.15 + 1.5 * d)
                        };
                    }
                }
                5 => {
                    let flower = 0.36 + 0.105 * (v.atan2(u) * 7.).cos();
                    let t = r / flower;
                    if t < 1. {
                        ink = blend(light, mid, (t * 4.).fract() * 0.8);
                    }
                    if r < 0.14 {
                        ink = blend(dark, mid, r * 3.);
                    }
                    if r < 0.047 {
                        ink = light;
                    }
                }
                6 => {
                    let stripe = (v.atan2(u) * 3. + r * 32.0).sin();
                    ink = blend(dark, mid, 0.38 + 0.56 * stripe);
                    if stripe > 0.52 && r < 0.44 {
                        ink = blend(light, mid, 1.9 * r);
                    }
                    if r < 0.14 {
                        ink = blend(mid, dark, r * 6.);
                    }
                    if r < 0.045 {
                        ink = light;
                    }
                }
                7 => {
                    let field = (x * 1.35 + y + 0.18 * (x * 9. - y * 6.).sin()) * 6.;
                    ink = blend(dark, mid, field.fract());
                    if (x - y + 0.48).abs() < 0.11 || (x - y - 0.04).abs() < 0.025 {
                        ink = blend(light, mid, (1. - y) * 0.45);
                    }
                }
                _ => {
                    // Jacket for an empty local collection.
                    let d = (x - 0.62).hypot(y - 0.42);
                    ink = blend(dark, mid, 0.5 + x * 0.25 - y * 0.4);
                    if d < 0.42 {
                        ink = blend(dark, mid, 0.12 + 0.35 * (d * 21.).fract());
                    }
                    if d < 0.16 {
                        ink = light;
                    }
                    if d < 0.042 {
                        ink = dark;
                    }
                    if y > 0.63 - 0.12 * x {
                        ink = blend(mid, light, (x + y - 0.62) * 0.58);
                    }
                }
            }
            noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
            let grain = (noise >> 28) as i8 - 8;
            color.extend(ink.map(|c| c.saturating_add_signed(grain)));
            color.push(255);
        }
    }
    Cover {
        url,
        width: size,
        height: size,
        color,
        accent: mid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jackets_are_deterministic_distinct_and_opaque() {
        let mut distinct = std::collections::HashSet::new();
        for (genre, _, _) in super::super::CHARTS {
            let uri = format!("sleeve:{genre}");
            let cover = render(uri.clone(), 48);
            assert_eq!(cover.color, render(uri, 48).color);
            assert_eq!(cover.color.len(), 48 * 48 * 4);
            assert!(cover.color.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            assert!(distinct.insert(cover.color));
        }
    }
}
