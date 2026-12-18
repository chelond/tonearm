//! Peaking biquads, one filter state per channel. Flat bands cost nothing.
use crate::effects::{BANDS_HZ, Gains};

#[derive(Default, Clone, Copy)]
struct Delay {
    x: f32,
    y: f32,
}

struct Band {
    b0: f32,
    b1: f32,
    b2: f32,
    a2: f32,
    delay: Vec<Delay>,
}

impl Band {
    fn new(frequency: u32, db: i8, rate: u32, channels: usize) -> Self {
        let w = std::f32::consts::TAU * frequency as f32 / rate as f32;
        let a = 10f32.powf(f32::from(db) / 40.);
        let alpha = w.sin() / (2. * 1.41);
        let scale = (1. + alpha / a).recip();
        Self {
            b0: (1. + alpha * a) * scale,
            b1: -2. * w.cos() * scale,
            b2: (1. - alpha * a) * scale,
            a2: (1. - alpha / a) * scale,
            delay: vec![Delay::default(); channels],
        }
    }

    fn apply(&mut self, signal: &mut [f32]) {
        for frame in signal.chunks_exact_mut(self.delay.len()) {
            for (s, d) in frame.iter_mut().zip(&mut self.delay) {
                let out = self.b0 * *s + d.x;
                d.x = self.b1 * (*s - out) + d.y;
                d.y = self.b2 * *s - self.a2 * out;
                *s = out;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Equalizer {
    setting: Option<Gains>,
    bands: Vec<Band>,
    gain: f32,
}

impl Equalizer {
    pub fn process(
        &mut self,
        samples: &mut [f32],
        rate: u32,
        channels: usize,
        setting: Option<Gains>,
    ) {
        if setting != self.setting {
            self.setting = setting;
            let gains = setting.unwrap_or_default().map(|g| g.clamp(-12, 12));
            self.gain =
                10f32.powf(-f32::from(gains.iter().max().copied().unwrap_or(0).max(0)) / 40.);
            self.bands = BANDS_HZ
                .into_iter()
                .zip(gains)
                .filter(|(hz, g)| *g != 0 && *hz < rate / 2)
                .map(|(hz, g)| Band::new(hz, g, rate, channels))
                .collect();
        }
        if self.bands.is_empty() {
            return;
        }
        for band in &mut self.bands {
            band.apply(samples);
        }
        for v in samples {
            *v = (*v * self.gain).clamp(-1., 1.);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bypass_and_channel_isolation() {
        let mut eq = Equalizer::default();
        let mut data = vec![0.; 4096];
        data[0] = 0.5;
        let original = data.clone();
        eq.process(&mut data, 44100, 2, None);
        assert_eq!(original, data);
        eq.process(&mut data, 44100, 2, Some([12; 10]));
        assert_ne!(original, data);
        assert!(data.iter().all(|v| v.is_finite() && v.abs() <= 1.));
        assert!(data.iter().skip(1).step_by(2).all(|v| *v == 0.));
    }
}
