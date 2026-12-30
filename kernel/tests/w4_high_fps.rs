//! W4.5 sustained source for the W4 media acceptance (w4-media).
//!
//! The capture harness is shared with `verify_video.rs` through
//! `video_harness/shared.rs`; the long-run test at the bottom is W4.5-specific
//! and product sources are untouched.

#![allow(dead_code)]

use hyperreactor_kernel::{
    contract::config::{Detail, RenewMode},
    host::preroll::PreparedBlock,
    obs::EventKind,
};

#[path = "video_harness/shared.rs"]
mod shared;

use shared::*;

// ---------------------------------------------------------------------------
// W4.5-local helpers
// ---------------------------------------------------------------------------

fn block_urls(block: &PreparedBlock, quality: u8) -> Vec<String> {
    block
        .images
        .iter()
        .map(|image| expected_url(&image.pixels, image.width, image.height, quality))
        .collect()
}

// ---------------------------------------------------------------------------
// W4.5 closure: 10 rounds per tier, deterministic and real encoder paths,
// lead 0/30/50 ms, latency measured against the effective (capped) lead.
// ---------------------------------------------------------------------------

const W45_ROUNDS: usize = 10;
const W45_FIRST_MS: u64 = 10_400;
const W45_PERIOD_MS: u64 = 400;
const W45_STEP_US: u64 = 5_000;

fn w45_step_us(fps: f64) -> u64 {
    (1_000_000.0 / fps).round() as u64
}

fn w45_effective_lead_us(lead_us: u64, fps: f64) -> u64 {
    // Product clamp (preroll.rs): a capture is never requested more than half
    // a sampling period before its instant.
    lead_us.min(w45_step_us(fps) / 2)
}

#[test]
fn w4_high_fps_10_rounds_per_tier_with_latency_and_completeness() {
    let mut total_rows = 0usize;
    let mut total_supported = 0usize;
    let mut total_degraded = 0usize;
    for (group, formats) in [("deterministic_raw", &["raw"][..]), ("real_encoder_raw_flow", &["raw", "flow"][..])] {
        for lead_us in [0u64, 30_000, 50_000] {
            for fps in [10.0f64, 20.0, 30.0, 50.0] {
                let mut fx = Fixture::with_tune(DevPlan::default(), |cfg| {
                    cfg.preroll.lead_us = lead_us;
                    // Enough slots for the single periodic trigger.
                    cfg.concurrency.slots = 8;
                });
                let feed = feed_cfg(1, preroll_window(200, fps), formats);
                let mut config = model_trigger_cfg(W45_FIRST_MS, Some(W45_PERIOD_MS), vec![feed]);
                let low = fps == 10.0;
                if low {
                    config.capture.feeds[0].detail = Detail::Low;
                }
                config.limits.max_fires = None;
                config.lifecycle.renew_mode = RenewMode::Auto;
                let _handle = fx.register(0, config);
                let due0 = W45_FIRST_MS * MS;
                let period_us = W45_PERIOD_MS * MS;
                let eff_lead = w45_effective_lead_us(lead_us, fps);
                let per_round_planned = {
                    // theoretical positions of the 200 ms window at this rate
                    let step = w45_step_us(fps);
                    let span = 200_000i64;
                    1 + (span / step as i64) as usize
                };
                let mut latencies_us: Vec<u64> = Vec::new();
                let mut next_round = 0usize;
                let wall = std::time::Instant::now();
                while next_round < W45_ROUNDS {
                    let target_due = due0 + next_round as u64 * period_us;
                    // Step of 5 ms of injected time. The capture request for
                    // the deadline frame is issued at the first grid instant t
                    // with t + eff_lead >= target_due.
                    let request_grid = if lead_us > 0 {
                        target_due - (eff_lead / W45_STEP_US) * W45_STEP_US
                    } else {
                        target_due
                    };
                    let before = fx.clock.now();
                    let after = before + W45_STEP_US;
                    fx.step_by(W45_STEP_US);
                    if lead_us > 0 && after == request_grid {
                        // The deadline frame was just requested. Keep the
                        // injected clock at this instant and poll the host
                        // until the asynchronous reply and encoder result land;
                        // then compare the wall latency with the effective lead.
                        // The block is in time only if it lands within that
                        // real budget (the simulated clock stays before the
                        // deadline the whole time).
                        let started = std::time::Instant::now();
                        fx.wait_encoded_until(target_due);
                        latencies_us.push(started.elapsed().as_micros() as u64);
                    }
                    if after == target_due {
                        next_round += 1;
                    }
                }
                assert!(fx.settle(200), "all {W45_ROUNDS} rounds settle for {group}/{lead_us}/{fps}");
                let wall_ms = wall.elapsed().as_millis();
                let assembled = fx.events(EventKind::RoundAssembled);
                assert_eq!(assembled.len(), W45_ROUNDS, "{group}/{lead_us}/{fps}: one assembled event per round");
                let requests = fx.transport.requests();
                assert_eq!(requests.len(), W45_ROUNDS, "{group}/{lead_us}/{fps}: one model request per round");
                let dropped = fx.events(EventKind::FrameDropped);
                let missing_events = fx.events(EventKind::FrameMissing);
                let dropped_reasons: Vec<String> = dropped
                    .iter()
                    .map(|e| e.data.to_string())
                    .collect();
                let missing_reasons: Vec<String> = missing_events
                    .iter()
                    .map(|e| e.data.to_string())
                    .collect();
                let captures = fx.dev.captures();
                let stats = fx.host.preroll().ready_stats();
                let mut complete_rounds = 0usize;
                let mut sum_planned = 0usize;
                let mut sum_filled = 0usize;
                let mut sum_unique = 0usize;
                let mut sum_missing = 0usize;
                let mut sum_ready_hits = 0usize;
                let mut sum_host_encodes = 0usize;
                let mut max_age = 0u64;
                let mut min_age = u64::MAX;
                let mut image_counts: Vec<usize> = Vec::new();
                for (index, event) in assembled.iter().enumerate() {
                    let m = &event.data["media"][0];
                    let planned = m["planned"].as_u64().unwrap();
                    let filled = m["filled"].as_u64().unwrap();
                    let unique = m["unique"].as_u64().unwrap();
                    let complete = m["complete"].as_bool().unwrap();
                    let missing = m["missing"].as_u64().unwrap();
                    let ready_hits = m["ready_hits"].as_u64().unwrap();
                    let host_encodes = m["post_trigger_encodes"].as_u64().unwrap();
                    let age = m["newest_age_us"].as_u64();
                    let images = content_images(&requests[index]).len();
                    for part in last_user_content(&requests[index]) {
                        if part["type"] == "input_image" {
                            assert_eq!(part["detail"], if low { "low" } else { "high" });
                        }
                    }
                    image_counts.push(images);
                    if complete { complete_rounds += 1; }
                    sum_planned += planned as usize;
                    sum_filled += filled as usize;
                    sum_unique += unique as usize;
                    sum_missing += missing as usize;
                    sum_ready_hits += ready_hits as usize;
                    sum_host_encodes += host_encodes as usize;
                    if let Some(age) = age {
                        max_age = max_age.max(age);
                        min_age = min_age.min(age);
                    }
                    println!(
                        "W4.5CONFIG group={group} lead_us={lead_us} fps={fps} round={index} planned={planned} filled={filled} unique={unique} complete={complete} missing={missing} age_us={age:?} ready_hits={ready_hits} host_encodes={host_encodes} offsets={:?}",
                        m["frame_offsets_us"],
                    );
                }
                let max_latency = latencies_us.iter().copied().max().unwrap_or(0);
                let min_latency = latencies_us.iter().copied().min().unwrap_or(0);
                println!(
                    "W4.5SUMMARY group={group} lead_us={lead_us} effective_lead_us={eff_lead} fps={fps} rounds={W45_ROUNDS} complete_rounds={complete_rounds} planned={sum_planned} filled={sum_filled} unique={sum_unique} missing={sum_missing} ready_hits={sum_ready_hits} host_encodes={sum_host_encodes} ready_stats_hits={} ready_stats_misses={} ready_stats_rejected={} image_url_calls={} captures={captures} captures_expected={} age_min_us={} age_max_us={max_age} latency_min_us={min_latency} latency_max_us={max_latency} wall_ms={wall_ms} dropped_events={} missing_events={}",
                    stats.hits, stats.misses, stats.rejected,
                    fx.host.image_url_calls(),
                    W45_ROUNDS * per_round_planned,
                    if min_age == u64::MAX { 0 } else { min_age },
                    dropped.len(), missing_events.len(),
                );
                if !dropped.is_empty() { println!("W4.5DROPPED group={group} lead_us={lead_us} fps={fps}: {:?}", dropped_reasons); }
                if !missing_events.is_empty() { println!("W4.5MISSING group={group} lead_us={lead_us} fps={fps}: {:?}", missing_reasons); }
                if !latencies_us.is_empty() {
                    println!("W4.5LATENCY group={group} lead_us={lead_us} fps={fps} effective_lead_us={eff_lead} samples_us={latencies_us:?}");
                }
                total_rows += W45_ROUNDS;
                if lead_us == 0 {
                    // Lead zero cannot have the deadline frame ready before the
                    // deadline. Every round must degrade explicitly: no image,
                    // every planned position missing, no encode on the host.
                    total_degraded += W45_ROUNDS;
                    assert_eq!(complete_rounds, 0, "{group}/0/{fps}: lead 0 degrades");
                    assert_eq!(sum_filled, 0, "{group}/0/{fps}");
                    assert_eq!(sum_unique, 0, "{group}/0/{fps}");
                    assert_eq!(sum_ready_hits, 0, "{group}/0/{fps}");
                    assert_eq!(sum_host_encodes, 0, "{group}/0/{fps}");
                    assert_eq!(sum_planned, W45_ROUNDS * per_round_planned, "{group}/0/{fps}");
                    assert_eq!(sum_missing, sum_planned, "{group}/0/{fps}: missing==planned");
                    assert!(image_counts.iter().all(|&n| n == 0), "{group}/0/{fps}: degraded requests carry no image: {image_counts:?}");
                } else {
                    // Supported configuration under sufficient resources: every
                    // round of the tier is a complete window served from the
                    // ready store with no post-trigger host encode and no drop
                    // or missing event. Latency must fit the effective lead.
                    total_supported += W45_ROUNDS;
                    assert_eq!(complete_rounds, W45_ROUNDS, "{group}/{lead_us}/{fps}: all rounds complete");
                    assert_eq!(sum_planned, sum_filled, "{group}/{lead_us}/{fps}: planned==filled");
                    assert_eq!(sum_filled, sum_unique, "{group}/{lead_us}/{fps}: filled==unique");
                    assert_eq!(sum_missing, 0, "{group}/{lead_us}/{fps}: no missing");
                    assert_eq!(sum_ready_hits, W45_ROUNDS * formats.len(), "{group}/{lead_us}/{fps}: every image from ready store");
                    assert_eq!(sum_host_encodes, 0, "{group}/{lead_us}/{fps}: no host encode after trigger");
                    assert_eq!(stats.hits as usize, W45_ROUNDS * formats.len(), "{group}/{lead_us}/{fps}: ready stats hits");
                    assert_eq!(fx.host.image_url_calls(), 0, "{group}/{lead_us}/{fps}: host encoded nothing");
                    assert_eq!(captures, W45_ROUNDS * per_round_planned, "{group}/{lead_us}/{fps}: one capture per planned instant");
                    assert!(image_counts.iter().all(|&n| n == formats.len()), "{group}/{lead_us}/{fps}: every request carries {formats:?}: {image_counts:?}");
                    assert!(dropped.is_empty(), "{group}/{lead_us}/{fps}: no dropped frames in a supported tier");
                    assert!(missing_events.is_empty(), "{group}/{lead_us}/{fps}: no missing events in a supported tier");
                    assert!(age_ok(max_age, eff_lead), "{group}/{lead_us}/{fps}: newest age {max_age} exceeds effective lead {eff_lead}");
                    assert_eq!(max_latency, latencies_us.iter().copied().max().unwrap_or(0));
                    assert!(
                        max_latency <= eff_lead,
                        "{group}/{lead_us}/{fps}: prepared block latency {max_latency} us must fit effective lead {eff_lead} us: {latencies_us:?}"
                    );
                }
            }
        }
    }
    println!("W4.5TOTAL rounds={total_rows} supported_rounds={total_supported} degraded_rounds={total_degraded}");
    assert_eq!(total_rows, 24 * W45_ROUNDS);
    assert_eq!(total_supported, 16 * W45_ROUNDS);
    assert_eq!(total_degraded, 8 * W45_ROUNDS);
}

fn age_ok(age: u64, eff_lead: u64) -> bool {
    // The newest frame was sampled at the effective lead before its instant.
    age <= eff_lead + 5_000
}
