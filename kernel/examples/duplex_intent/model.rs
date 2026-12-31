//! Small, read-only classifier for the English/Chinese replay experiment.
//! The wire file contains only fixed-shape little-endian numeric arrays.
use std::{fs::File, io::Read, path::Path};

const WIDTH: usize = 16_384;
const HIDDEN: usize = 64;
const MAX_CHARS: usize = 128;
const HEADER: usize = 24;
const MAX_BYTES: usize = HEADER + 4 * ((WIDTH + 1) * HIDDEN + (HIDDEN + 1) * 4);
pub const LABELS: [&str; 4] = ["stop", "redirect", "query", "none"];

#[derive(Clone, Copy, Debug)]
pub struct Score {
    pub label: usize,
    pub probability: f32,
    pub accepted: bool,
}

pub struct Network {
    hidden: usize,
    temperature: f32,
    threshold: f32,
    params: Vec<f32>,
}

impl Network {
    pub fn load(path: &Path) -> Result<Self, &'static str> {
        let mut bytes = Vec::new();
        File::open(path)
            .map_err(|_| "open weights")?
            .take((MAX_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| "read weights")?;
        Self::parse(&bytes).ok_or("invalid intent weights")
    }

    pub(super) fn parse(bytes: &[u8]) -> Option<Self> {
        let header = bytes.get(..HEADER)?;
        if &header[..8] != b"HRTI0001" {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
        let hidden = word(12) as usize;
        let temperature = f32::from_bits(word(16));
        let threshold = f32::from_bits(word(20));
        if word(8) != WIDTH as u32
            || !matches!(hidden, 0 | HIDDEN)
            || !(0.1..=10.).contains(&temperature)
            || !(0.25..=1.).contains(&threshold)
        {
            return None;
        }
        let n = if hidden == 0 {
            (WIDTH + 1) * 4
        } else {
            (WIDTH + 1) * HIDDEN + (HIDDEN + 1) * 4
        };
        if bytes.len() != HEADER + 4 * n {
            return None;
        }
        let params: Vec<_> = bytes[HEADER..]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        if params.iter().any(|p| !p.is_finite() || p.abs() > 1_000.) {
            return None;
        }
        Some(Self {
            hidden,
            temperature,
            threshold,
            params,
        })
    }

    pub fn score(&self, text: &str) -> Option<Score> {
        let mut activations = [0f32; HIDDEN];
        let width = if self.hidden == 0 { 4 } else { self.hidden };
        let mut count = 0;
        for_features(text, |idx| {
            let start = idx * width;
            for (dst, w) in activations
                .iter_mut()
                .zip(&self.params[start..start + width])
            {
                *dst += w;
            }
            count += 1;
        })?;
        let scale = 1. / (count as f32).sqrt();
        let (bias, tail) = self.params[width * WIDTH..].split_at(width);
        for (dst, b) in activations.iter_mut().zip(bias) {
            *dst = *dst * scale + b;
        }
        let mut logits = [0.; 4];
        if self.hidden == 0 {
            logits.copy_from_slice(&activations[..4]);
        } else {
            let (rows, bias) = tail.split_at(4 * HIDDEN);
            logits.copy_from_slice(bias);
            for (x, w) in activations.into_iter().zip(rows.chunks_exact(4)) {
                for (out, a) in logits.iter_mut().zip(w) {
                    *out += x.max(0.) * a;
                }
            }
        }
        let mut label = 0;
        for i in 1..4 {
            if logits[i] > logits[label] {
                label = i;
            }
        }
        let p = 1.
            / logits
                .iter()
                .map(|v| ((v - logits[label]) / self.temperature).exp())
                .sum::<f32>();
        Some(Score {
            label,
            probability: p,
            accepted: self.threshold < 1. && p >= self.threshold,
        })
    }
}

// Hash Unicode scalar values, not bytes. Include boundary n-grams and one
// feature per ASCII word. A turn longer than the experiment allows abstains
// in full: silently clipping its end could discard a negation or correction.
fn bucket(chars: &[char]) -> usize {
    let h = chars
        .iter()
        .fold(2166136261u32, |h, c| (h ^ *c as u32).wrapping_mul(16777619));
    ((h ^ (h >> 16)) as usize) % WIDTH
}
fn for_features(text: &str, mut emit: impl FnMut(usize)) -> Option<()> {
    let mut buf = [' '; MAX_CHARS + 2];
    buf[0] = '^';
    let mut len = 1;
    let mut space = false;
    for (i, ch) in text.chars().enumerate() {
        if i >= MAX_CHARS {
            return None;
        }
        if ch.is_ascii_alphanumeric() {
            if space {
                len += 1;
            }
            buf[len] = ch.to_ascii_lowercase();
        } else if ('\u{3400}'..='\u{9fff}').contains(&ch) {
            buf[len] = ch;
        } else {
            if !matches!(ch, '\'' | '’') {
                space = len > 1 && buf[len - 1].is_ascii();
            }
            continue;
        }
        len += 1;
        space = false;
    }
    if len == 1 {
        return None;
    }
    buf[len] = '$';
    for n in 1..=4 {
        for gram in buf[..=len].windows(n) {
            emit(bucket(gram));
        }
    }
    let mut term = ['#'; MAX_CHARS + 1];
    for word in buf[1..len].split(|c| *c == ' ') {
        if word.iter().all(char::is_ascii) {
            term[1..=word.len()].copy_from_slice(word);
            emit(bucket(&term[..=word.len()]));
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weights(hidden: usize) -> Vec<u8> {
        let n = if hidden == 0 {
            (WIDTH + 1) * 4
        } else {
            (WIDTH + 1) * hidden + (hidden + 1) * 4
        };
        let mut w = b"HRTI0001".to_vec();
        w.extend((WIDTH as u32).to_le_bytes());
        w.extend((hidden as u32).to_le_bytes());
        w.extend(1f32.to_le_bytes());
        w.extend(0.9f32.to_le_bytes());
        w.resize(HEADER + 4 * n, 0);
        w
    }

    fn set(w: &mut [u8], index: usize, x: f32) {
        let start = HEADER + 4 * index;
        w[start..start + 4].copy_from_slice(&x.to_le_bytes());
    }

    #[test]
    fn portable_features_and_bounds() {
        let mut ids = Vec::new();
        for_features("Stop!", |i| ids.push(i)).unwrap();
        assert_eq!(
            ids,
            [
                13, 13198, 3247, 6290, 14051, 10303, 12921, 10512, 2657, 13214, 13791, 5320, 13212,
                15148, 3752, 11746, 8630, 11842, 15910
            ]
        );
        ids.clear();
        for_features("别停", |i| ids.push(i)).unwrap();
        assert_eq!(
            ids,
            [13, 15857, 16012, 10303, 4937, 4869, 5520, 2908, 1974, 15729]
        );
        assert!(for_features(&"a ".repeat(64), |_| {}).is_some());
        assert!(for_features(&"讲".repeat(128), |_| {}).is_some());
        assert!(for_features(&"a".repeat(129), |_| {}).is_none());
        assert!(for_features("…", |_| {}).is_none());
    }

    #[test]
    fn both_layouts_apply_bias_and_defer_when_unsure() {
        for hidden in [0, HIDDEN] {
            let mut w = weights(hidden);
            if hidden == 0 {
                set(&mut w, 15910 * 4, 20.);
                set(&mut w, WIDTH * 4 + 3, 1.);
            } else {
                set(&mut w, 15910 * HIDDEN + 2, 20.);
                set(&mut w, (WIDTH + 1) * HIDDEN + 2 * 4, 1.);
                set(&mut w, (WIDTH + 1) * HIDDEN + HIDDEN * 4 + 3, 1.);
            }
            let net = Network::parse(&w).unwrap();
            let a = net.score("STOP").unwrap();
            assert!(a.accepted && a.label == 0 && a.probability > 0.95);
            let b = net.score("继续").unwrap();
            assert!(!b.accepted && b.label == 3);
            assert!(net.score("").is_none());
        }
    }

    #[test]
    fn the_default_threshold_defers_even_when_softmax_rounds_to_one() {
        let mut w = weights(0);
        w[20..24].copy_from_slice(&1f32.to_le_bytes());
        set(&mut w, WIDTH * 4, 1_000.);
        let s = Network::parse(&w).unwrap().score("pause").unwrap();
        assert_eq!(s.probability, 1.);
        assert!(!s.accepted);
    }

    #[test]
    fn malformed_tables_are_rejected_before_scoring() {
        let mut w = weights(0);
        for n in [0, 7, 23, HEADER, w.len() - 1] {
            assert!(Network::parse(&w[..n]).is_none());
        }
        w.push(0);
        assert!(Network::parse(&w).is_none());
        w.pop();
        for i in [0, 8, 12, 16, 20] {
            let mut bad = w.clone();
            bad[i..i + 4].fill(255);
            assert!(Network::parse(&bad).is_none());
        }
        set(&mut w, 0, f32::NAN);
        assert!(Network::parse(&w).is_none());
    }
}
