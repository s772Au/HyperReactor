//! Compare equal-size crops of the next frame. The local tracker still
//! observes the full marker scene. Only the specialist's input is narrowed.
use super::sensor::{MARKER_RGBA, START, STEP, Selection, frame};
use super::{check_rounds, config, open, program, publish};
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    host::{
        ManualClock,
        program::{ProgramCtx, ProgramRegistry},
    },
    roi::Roi,
    tracking::{Forecast, MotionSensor},
};
use serde_json::json;
use std::sync::{Arc, Mutex, OnceLock};

type Endpoints = Arc<OnceLock<(Handle, Handle)>>;

fn inspect(ctx: &mut ProgramCtx, endpoints: &Endpoints) -> Result<(), String> {
    let &(watcher, reader) = endpoints.get().ok_or("not connected")?;
    if ctx.sender() != Some(watcher) || ctx.source() != reader || ctx.latest_frame().is_some() {
        return Err("unexpected caller or ambient view".into());
    }
    let crop = ctx.received_frame().ok_or("no crop")?;
    if crop.encoded
        || (crop.width, crop.height) != (3, 3)
        || crop.geometry.dimensions() != (3, 3)
        || crop.pixels.len() != 36
    {
        return Err("wrong crop".into());
    }
    let (pixels, _) = crop.pixels.as_chunks::<4>();
    let found = pixels.contains(&MARKER_RGBA);
    ctx.reply(json!([crop.sequence, found]));
    Ok(())
}

#[derive(Clone, Copy)]
enum Aim {
    Hold,
    Nominal,
    Capture,
}

#[derive(Clone, Copy)]
enum Stream {
    Strict,
    Jitter,
}

// Only the previous estimate and timing metadata choose a crop. Pinning
// checks the live grant again and must return the exact expected frame.
fn sample(
    ctx: &mut ProgramCtx,
    to: Handle,
    center: (i32, i32),
    id: u64,
    sequence: u64,
    captured_us: u64,
) -> Result<Option<(u64, bool)>, String> {
    let (x, y) = center;
    let roi = Roi::new(x - 1, y - 1, 3, 3).ok_or("invalid crop")?;
    let Some(pin) = ctx.pin_frame(Some(roi)) else {
        return Ok(None);
    };
    let image = pin.frame();
    if image.geometry != roi
        || image.scene != 1
        || image.id != id
        || image.captured_us != captured_us
        || image.sequence != sequence
    {
        return Ok(None);
    }
    let ticket = ctx
        .call_with_frame(to, json!({}), &pin)
        .map_err(|e| format!("{e:?}"))?;
    let reply = ctx.wait_call(ticket).map_err(|e| format!("{e:?}"))?;
    let result: (u64, bool) = serde_json::from_value(reply).map_err(|e| e.to_string())?;
    if result.0 != image.sequence {
        return Err("unmatched reply".into());
    }
    Ok(Some(result))
}

fn run(stream: Stream, aim: Aim, revoke: bool) -> Vec<(u64, bool)> {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let endpoints: Endpoints = Arc::default();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    let base = Rights::FIRE | Rights::RUN | Rights::COMMIT | Rights::RENEW;
    let view = base | Rights::VIEW | Rights::SIGNAL | Rights::DELEGATE_FRAME;
    let (route, timer, received) = (endpoints.clone(), clock.clone(), log.clone());
    let state = Mutex::new((Selection::new(), None::<MotionSensor>, None::<Forecast>));
    registry.install(program(
        1,
        view,
        Arc::new(move |ctx| {
            let now = timer.now();
            let to = route.get().ok_or("missing specialist")?.1;
            let Some(image) = ctx.latest_frame() else {
                return Ok(());
            };
            let center = {
                let mut state = state.lock().unwrap();
                let (_, sensor, plan) = &mut *state;
                plan.take().and_then(|nominal| {
                    if image.scene != 1
                        || (matches!(stream, Stream::Strict)
                            && (image.captured_us != now || nominal.target_us != now))
                    {
                        return None;
                    }
                    // Use the same eligible frames in all three arms.
                    let aligned = sensor.as_ref()?.forecast_for_capture(
                        now,
                        image.sequence,
                        image.captured_us,
                    )?;
                    Some(match aim {
                        Aim::Hold => nominal.measured,
                        Aim::Nominal => nominal.predicted,
                        Aim::Capture => aligned.predicted,
                    })
                })
            };
            if let Some(center) = center
                && let Some(hit) =
                    sample(ctx, to, center, image.id, image.sequence, image.captured_us)?
            {
                received.lock().unwrap().push(hit);
            }
            // Ingest the pixels only after scoring. Never hold the state
            // lock across a call to the specialist.
            let mut state = state.lock().unwrap();
            let (selection, reader, next) = &mut *state;
            if let Some(track) = selection.observe(ctx.source(), &image, now) {
                *next = reader
                    .get_or_insert_with(|| track.motion_sensor())
                    .forecast(now, image.captured_us + STEP);
            }
            Ok(())
        }),
    ));
    let route = endpoints.clone();
    registry.install(program(2, base, Arc::new(move |ctx| inspect(ctx, &route))));
    let (mut host, device) = open(registry, &clock);
    let generation = host.scene().generation;
    let watcher = host
        .register(0, Ring::Reactor, view, config(1), clock.now())
        .unwrap();
    let mut target = config(2);
    let source = &mut Arc::make_mut(&mut target).source;
    source.signal.as_mut().unwrap().name = "*".into();
    source.call_only = Some(true);
    let specialist = host
        .register(1, Ring::Reactor, base, target, clock.now())
        .unwrap();
    endpoints.set((watcher, specialist)).unwrap();
    let entry = host.kernel().resolve(2, "run").unwrap();
    assert!(host.kernel_mut().set_call_grant(watcher, entry, true));

    // Tuples are capture interval, processing delay, and measured offset.
    let samples: &[(u64, u64, Option<i32>)] = match stream {
        Stream::Strict => &[
            (STEP, 0, Some(0)),
            (STEP, 0, Some(3)),
            (STEP, 0, Some(6)),
            (STEP, 0, Some(9)),
            (STEP, 0, Some(9)),
            (STEP, 0, Some(6)),
            (STEP, 0, Some(3)),
            (STEP, 0, Some(6)),
            (STEP, 0, Some(9)),
            (STEP + 1, 0, Some(12)),
            (STEP, 0, None),
            (STEP, 0, Some(18)),
        ],
        Stream::Jitter => &[
            (STEP, 0, Some(0)),
            (STEP, 1_000, Some(3)),
            (2 * STEP, 6_000, Some(9)),
            (STEP, 3_000, Some(9)),
            (STEP, 2_000, Some(6)),
            (2 * STEP, 4_000, Some(0)),
            (STEP, 5_000, Some(-3)),
            (STEP + 1, 6_000, Some(-6)),
            (STEP, 1_000, None),
            (STEP, 3_000, Some(-12)),
        ],
    };
    let mut captured_us = clock.now();
    let count = if revoke { 3 } else { samples.len() };
    for (i, &(interval, delay, dx)) in samples.iter().take(count).enumerate() {
        let seq = i as u64 + 1;
        captured_us += interval;
        let now = clock.advance(captured_us + delay - clock.now());
        if revoke && seq == 3 {
            assert!(
                host.kernel_mut()
                    .revoke(None, watcher, Rights::VIEW, |_, _, _| true)
            );
        }
        let image = frame(seq, captured_us, dx.map(|d| START + d));
        publish(&mut host, generation, Arc::new(image), now);
    }
    let rows = log.lock().unwrap().clone();
    check_rounds(&host, [(watcher, count), (specialist, rows.len())]);
    assert!(device.acts().is_empty());
    host.shutdown();
    rows
}

pub fn compare() {
    let frames = [3, 4, 5, 6, 7, 8, 9, 11];
    let hits = |rows: Vec<(u64, bool)>| {
        assert!(rows.iter().map(|row| row.0).eq(frames));
        rows.into_iter()
            .filter_map(|(id, found)| found.then_some(id))
            .collect::<Vec<_>>()
    };
    let held = hits(run(Stream::Strict, Aim::Hold, false));
    let ahead = hits(run(Stream::Strict, Aim::Nominal, false));
    assert_eq!(held, [5]);
    assert_eq!(ahead, [3, 4, 7, 9]);
    println!(
        "{}",
        json!({
            "pixels_per_crop": 9, "frames": frames,
            "held_hits": held, "forecast_hits": ahead
        })
    );
}

pub fn jitter() {
    let frames = [3, 4, 5, 6, 7, 8, 9];
    let hits = |aim| {
        let rows = run(Stream::Jitter, aim, false);
        assert!(rows.iter().map(|row| row.0).eq(frames), "{rows:?}");
        rows.into_iter()
            .filter_map(|(id, found)| found.then_some(id))
            .collect::<Vec<_>>()
    };
    let held = hits(Aim::Hold);
    let nominal = hits(Aim::Nominal);
    let aligned = hits(Aim::Capture);
    assert_eq!(held, [4]);
    assert_eq!(nominal, [7, 8]);
    assert_eq!(aligned, [3, 6, 7, 8]);
    println!(
        "{}",
        json!({
            "pixels_per_crop": 9, "frames": frames,
            "held_hits": held, "nominal_hits": nominal, "capture_hits": aligned
        })
    );
}

#[test]
fn changing_capture_intervals_are_separate_from_processing_delay() {
    jitter();
}

#[test]
fn the_specialist_counts_hits_using_only_the_delegated_crop() {
    compare();
}

#[test]
fn a_forecast_never_replaces_the_view_grant() {
    assert!(run(Stream::Strict, Aim::Nominal, true).is_empty());
    assert!(run(Stream::Jitter, Aim::Capture, true).is_empty());
}
