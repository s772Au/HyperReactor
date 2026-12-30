//! Deterministic signal generator and playback probe. This file can
//! also run as a standalone test binary on the target CPU.
#[path = "align.rs"]
mod align;
use align::{FRAME, MAX_LAG, PULSE, Pcm, Tracker};

const SHIFT: [i32; 8] = [0, 48, 48, -96, 0, -128, 128, 0];

fn response() -> [i16; MAX_LAG + 1] {
    let mut measured = [0; MAX_LAG + 1];
    measured[384] = PULSE / 2;
    measured[728] = -PULSE / 8;
    measured
}

fn excitation(state: &mut u32) -> i16 {
    *state = state.wrapping_mul(1664525).wrapping_add(1013904223);
    (*state >> 21) as i16 - 1024
}

struct Block {
    speaker: Pcm,
    mic: Pcm,
    fixed: Pcm,
    near: Pcm,
}

// The judge owns the source and the path changes. The tracker gets just
// one pair of PCM blocks at a time.
fn fixture(shifts: &[i32], overlap: bool) -> Vec<Block> {
    let mut state = 7;
    let mut other = 23;
    let speaker: Vec<_> = (0..shifts.len() * FRAME)
        .map(|_| excitation(&mut state) * 8)
        .collect();
    let echo = |t: usize, shift: i32| {
        let delayed = |lag: i32| {
            t.checked_sub((lag + shift) as usize)
                .map_or(0, |i| speaker[i])
        };
        delayed(384) / 2 - delayed(728) / 8
    };
    shifts
        .iter()
        .enumerate()
        .map(|(f, &shift)| {
            let start = f * FRAME;
            let near = std::array::from_fn(|_| if overlap { excitation(&mut other) } else { 0 });
            let mic = std::array::from_fn(|i| echo(start + i, shift) + near[i]);
            Block {
                speaker: speaker[start..start + FRAME].try_into().unwrap(),
                mic,
                fixed: std::array::from_fn(|i| mic[i] - echo(start + i, 0)),
                near,
            }
        })
        .collect()
}

pub fn replay(overlap: bool) -> Vec<f32> {
    let mut filter = Tracker::from_impulse(&response()).unwrap();
    let mut errors = [0_f64; 3];
    let mut samples = Vec::new();
    for b in fixture(&SHIFT, overlap) {
        let clean = filter.process(&b.speaker, &b.mic);
        for (i, &s) in clean.iter().enumerate() {
            let actual = [f32::from(b.mic[i]), f32::from(b.fixed[i]), s * 32768.];
            for (total, value) in errors.iter_mut().zip(actual) {
                *total += f64::from(value - f32::from(b.near[i])).powi(2);
            }
        }
        samples.extend(clean);
    }
    let rms = errors.map(|sum| (sum / samples.len() as f64).sqrt());
    println!("overlap={overlap} PCM error RMS [raw, fixed, tracked] = {rms:.2?}");
    assert!(rms[0] > 0. && rms[1] > 0. && rms[2] < 1.);
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_recovers_the_near_source_with_and_without_overlap() {
        assert!(replay(false).iter().all(|s| *s == 0.));
        assert!(replay(true).iter().any(|s| *s != 0.));
    }

    #[test]
    fn unsupported_calibration_is_rejected() {
        let mut r = [0; MAX_LAG + 1];
        assert!(Tracker::from_impulse(&r).is_none());
        r[127] = PULSE;
        assert!(Tracker::from_impulse(&r).is_none());
        r[127] = 0;
        r[128] = PULSE;
        r[MAX_LAG] = PULSE / 2;
        assert!(Tracker::from_impulse(&r).is_some());
        r[128..137].fill(1);
        assert!(Tracker::from_impulse(&r).is_none());
    }

    #[test]
    fn no_reference_passes_the_mic_and_silence_stays_silent() {
        let mut tr = Tracker::from_impulse(&response()).unwrap();
        let voice = std::array::from_fn(|i| (i as i16 - 310) * 32);
        assert_eq!(
            tr.process(&[0; FRAME], &voice),
            voice.map(|s| f32::from(s) / 32768.)
        );
        assert_eq!(tr.process(&[64; FRAME], &[0; FRAME]), [0.; FRAME]);
    }

    #[test]
    fn a_delay_jump_inside_a_block_leaves_residue_but_the_next_block_recovers() {
        let mut t = Tracker::from_impulse(&response()).unwrap();
        let nominal = fixture(&[0; 4], false);
        let shifted = fixture(&[0, 0, 79, 79], false);
        for b in &nominal[..2] {
            assert_eq!(t.process(&b.speaker, &b.mic), [0.; FRAME]);
        }
        let mut mixed = nominal[2].mic;
        mixed[FRAME / 2..].copy_from_slice(&shifted[2].mic[FRAME / 2..]);
        assert_ne!(t.process(&nominal[2].speaker, &mixed), [0.; FRAME]);
        let b = &shifted[3];
        assert_eq!(t.process(&b.speaker, &b.mic), [0.; FRAME]);
        // Outside the search radius a pure echo can also look like activity.
        let far = fixture(&[0, 0, 0, 0, 199], false);
        assert_ne!(t.process(&far[4].speaker, &far[4].mic), [0.; FRAME]);
    }

    #[test]
    #[ignore = "optional optimized per-block timing"]
    fn timing() {
        use std::{hint::black_box, time::Instant};
        for (name, changes, overlap) in [
            ("fixed echo", [0; 8], false),
            ("moving echo", SHIFT, false),
            ("moving echo + near", SHIFT, true),
        ] {
            let blocks = fixture(&changes, overlap);
            let mut times = Vec::new();
            for pass in 0..525 {
                let mut tr = Tracker::from_impulse(&response()).unwrap();
                for b in &blocks {
                    let start = Instant::now();
                    black_box(tr.process(black_box(&b.speaker), black_box(&b.mic)));
                    let ns = start.elapsed().as_nanos();
                    if pass >= 25 {
                        times.push(ns);
                    }
                }
            }
            times.sort_unstable();
            println!(
                "{name}, {} blocks, p50/p95/p99 in ns = {:?}",
                times.len(),
                [50, 95, 99].map(|p| times[(times.len() * p).div_ceil(100) - 1])
            );
        }
    }
}
