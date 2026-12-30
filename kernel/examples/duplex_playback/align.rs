//! A bounded playback-reference experiment for complete, synchronized
//! 40 ms blocks of 16 kHz mono PCM. Start a new tracker after a gap.
//! The calibration assumes an isolated impulse and a quiet tail.
//! A residual says nothing about who spoke or what they intended.

pub const FRAME: usize = 640;
pub type Pcm = [i16; FRAME];
pub const PULSE: i16 = 16384;
pub const MAX_LAG: usize = 3200;
const RADIUS: usize = 128;
const HISTORY: usize = MAX_LAG + RADIUS;
const SCALE: f32 = 1. / 32768.;

pub struct Tracker {
    taps: Vec<(usize, f32)>,
    playback: [f32; HISTORY + FRAME],
    offset: usize,
}

fn power(x: &[f32]) -> f32 {
    x.iter().map(|s| s * s).sum()
}

impl Tracker {
    /// Response starts at the emitted pulse. Reject unsupported paths
    /// instead of treating an unknown delay as a synchronized microphone.
    pub fn from_impulse(response: &[i16; MAX_LAG + 1]) -> Option<Self> {
        let mut taps = Vec::new();
        for (lag, &value) in response.iter().enumerate() {
            if value != 0 {
                if lag < RADIUS || taps.len() == 8 {
                    return None;
                }
                taps.push((lag, f32::from(value) / f32::from(PULSE)));
            }
        }
        if taps.is_empty() {
            return None;
        }
        Some(Self {
            taps,
            playback: [0.; HISTORY + FRAME],
            offset: RADIUS,
        })
    }

    /// Only current and older playback is visible. For each calibration
    /// lag L, offset k predicts from sample t - (L + RADIUS - k).
    /// L >= RADIUS keeps even the earliest candidate causal.
    pub fn process(&mut self, speaker: &Pcm, mic: &Pcm) -> [f32; FRAME] {
        self.playback.copy_within(FRAME.., 0);
        for (dst, &s) in self.playback[HISTORY..].iter_mut().zip(speaker) {
            *dst = f32::from(s) * SCALE;
        }
        let mut prediction = [0.; FRAME + 2 * RADIUS];
        for &(lag, gain) in &self.taps {
            let start = MAX_LAG - lag;
            for (dst, &s) in prediction.iter_mut().zip(&self.playback[start..]) {
                *dst += gain * s;
            }
        }

        let input = mic.map(|s| f32::from(s) * SCALE);
        let signal = power(&input);
        let residual =
            |k: usize| std::array::from_fn::<_, FRAME, _>(|i| input[i] - prediction[k + i]);
        let prior = residual(self.offset);
        let cost = power(&prior);
        let output = if cost <= 0.18 * signal {
            prior
        } else if cost <= FRAME as f32 * 0.004_f32.powi(2) {
            if cost < signal { prior } else { input }
        } else {
            // Improvement over raw mic = 2 * correlation - prediction energy.
            // Require a win over both the raw mic and the last estimate.
            let mut energy: f64 = 0.;
            let mut best = 0.;
            let mut candidate = self.offset;
            for (k, window) in prediction.windows(FRAME).enumerate() {
                if k == 0 {
                    energy = window.iter().map(|&v| f64::from(v).powi(2)).sum();
                } else {
                    energy +=
                        f64::from(window[FRAME - 1]).powi(2) - f64::from(prediction[k - 1]).powi(2);
                }
                let corr: f32 = input.iter().zip(window).map(|(a, b)| a * b).sum();
                let reduction = 2. * corr - energy as f32;
                if reduction > best {
                    best = reduction;
                    candidate = k;
                }
            }
            if best > (0.18 * signal).max(FRAME as f32 * 0.0025_f32.powi(2))
                && signal - best < cost - 0.08 * signal
            {
                self.offset = candidate;
                residual(candidate)
            } else if cost < signal {
                prior
            } else {
                input
            }
        };
        output.map(|s| s.clamp(-1., 1.))
    }
}
