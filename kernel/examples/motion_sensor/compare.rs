//! Score the same detector outputs against a hidden synthetic trajectory.
use super::sensor::{START, STEP, Selection, frame};
use hyperreactor_kernel::Handle;
use serde_json::json;

// Each case is fixed before the run. The extra point is only used for scoring.
fn truth(case: &str, i: i32) -> i32 {
    START
        + match case {
            "steady" | "jitter" => 2 * i,
            "reverse" => 3 * i.min(24 - i),
            "stop" => 3 * i.min(10),
            "accelerate" => i + i * i / 16,
            _ => unreachable!(),
        }
}

pub fn run(owner: Handle) {
    for case in ["steady", "jitter", "reverse", "stop", "accelerate"] {
        let mut selection = Selection::new();
        let mut fast = None;
        let mut smooth = None;
        let mut previous = START;
        let mut errors = [0u32; 4];
        let mut worst = [0u32; 4];
        let mut scored = 0;
        for i in 0..24 {
            let now = 1_000_000 + i as u64 * STEP;
            let jitter = if case == "jitter" {
                [0, 1, -1, 0, -1, 1, 0, 0][i as usize % 8]
            } else {
                0
            };
            let sample = frame(i as u64 + 1, now, Some(truth(case, i) + jitter));
            let tracker = selection.observe(owner, &sample, now).unwrap();
            let output = fast
                .get_or_insert_with(|| tracker.motion_sensor())
                .forecast(now, now + STEP);
            let filtered = smooth
                .get_or_insert_with(|| tracker.motion_sensor().smoothed())
                .forecast(now, now + STEP);
            if i == 0 {
                assert!(output.is_none() && filtered.is_none());
                continue;
            }
            let f = output.expect("each selected marker has a fresh consecutive pair");
            let g = filtered.unwrap();
            assert_eq!((f.frame, f.measured), (g.frame, g.measured));
            assert_eq!(f.target_us, now + STEP);
            let x = f.measured.0;
            let actual = truth(case, i + 1);
            for (k, guess) in [x, 2 * x - previous, f.predicted.0, g.predicted.0]
                .into_iter()
                .enumerate()
            {
                let error = guess.abs_diff(actual);
                errors[k] += error;
                worst[k] = worst[k].max(error);
            }
            scored += 1;
            previous = x;
        }
        assert_eq!(scored, 23);
        // Freeze the counterexamples too. In particular, smoothing costs
        // extra pixels on a stop or reversal even though it helps jitter.
        let expected = match case {
            "steady" => [46, 0, 0, 0],
            "jitter" => [46, 36, 27, 12],
            "reverse" => [69, 6, 6, 24],
            "stop" => [27, 3, 3, 12],
            "accelerate" => [59, 9, 7, 12],
            _ => unreachable!(),
        };
        assert_eq!(errors, expected);
        println!(
            "{}",
            json!({"case":case,"predictions":scored,"sum_abs_px":errors,"max_abs_px":worst})
        );
    }
}

/// Compare the same frame copy, detection and tracking loop with and without
/// one reader. Report distributions of batch averages, not per-frame tails.
pub fn timing(owner: Handle) {
    use std::{hint::black_box, time::Instant};
    let images = (0..=128)
        .map(|i| {
            frame(
                i + 1,
                1_000_000 + i * STEP,
                Some(truth("reverse", (i % 24) as i32)),
            )
        })
        .collect::<Vec<_>>();
    let mut times = [Vec::new(), Vec::new(), Vec::new()];
    for batch in 0..210 {
        for step in 0..3 {
            let mode = (step + batch) % 3;
            let mut selection = Selection::new();
            let seed = &images[0];
            let track = selection.observe(owner, seed, seed.captured_us).unwrap();
            let mut reader = match mode {
                0 => None,
                1 => Some(track.motion_sensor()),
                _ => Some(track.motion_sensor().smoothed()),
            };
            if let Some(r) = &mut reader {
                assert!(
                    r.forecast(seed.captured_us, seed.captured_us + STEP)
                        .is_none()
                );
            }
            let start = Instant::now();
            for image in &images[1..] {
                let now = image.captured_us;
                black_box(selection.observe(owner, image, now).unwrap());
                if let Some(r) = &mut reader {
                    black_box(r.forecast(now, now + STEP).unwrap());
                }
            }
            let elapsed = start.elapsed();
            if batch >= 10 {
                times[mode].push(elapsed.as_nanos() as u64 / 128);
            }
        }
    }
    for (mode, mut samples) in ["track", "fast", "smoothed"].into_iter().zip(times) {
        samples.sort_unstable();
        println!(
            "{}",
            json!({"mode":mode, "frames_per_batch":128, "batches":samples.len(),
            "ns_per_frame_p50":samples[99], "ns_per_frame_p95":samples[189]})
        );
    }
}
