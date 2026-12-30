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
    tracking::Forecast,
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

// Only a prior observation can select a window. A late, missing or
// differently numbered frame cannot substitute for the one it targeted.
fn sample(
    ctx: &mut ProgramCtx,
    to: Handle,
    plan: Forecast,
    ahead: bool,
    now: u64,
) -> Result<Option<(u64, bool)>, String> {
    if now != plan.target_us {
        return Ok(None);
    }
    let (x, y) = if ahead { plan.predicted } else { plan.measured };
    let roi = Roi::new(x - 1, y - 1, 3, 3).ok_or("invalid crop")?;
    let Some(pin) = ctx.pin_frame(Some(roi)) else {
        return Ok(None);
    };
    let image = pin.frame();
    if image.geometry != roi
        || image.scene != 1
        || image.captured_us != now
        || plan.frame.checked_add(1) != Some(image.sequence)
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

fn run(ahead: bool, revoke: bool) -> Vec<(u64, bool)> {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let endpoints: Endpoints = Arc::default();
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    let base = Rights::FIRE | Rights::RUN | Rights::COMMIT | Rights::RENEW;
    let view = base | Rights::VIEW | Rights::SIGNAL | Rights::DELEGATE_FRAME;
    let (route, timer, received) = (endpoints.clone(), clock.clone(), log.clone());
    let state = Mutex::new((Selection::new(), None, None));
    registry.install(program(
        1,
        view,
        Arc::new(move |ctx| {
            let now = timer.now();
            let to = route.get().ok_or("missing specialist")?.1;
            let plan = state.lock().unwrap().2.take();
            if let Some(plan) = plan
                && let Some(hit) = sample(ctx, to, plan, ahead, now)?
            {
                received.lock().unwrap().push(hit);
            }
            // Ingest this frame only after scoring the previous plan.
            let Some(image) = ctx.latest_frame() else {
                return Ok(());
            };
            let mut state = state.lock().unwrap();
            let (selection, reader, next) = &mut *state;
            if let Some(track) = selection.observe(ctx.source(), &image, now) {
                *next = reader
                    .get_or_insert_with(|| track.motion_sensor())
                    .forecast(now, now + STEP);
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

    // Stop on 5, reverse on 8, arrive late on 10 and disappear on 11.
    let offsets = [0, 3, 6, 9, 9, 6, 3, 6, 9, 12, 15, 18];
    let count = if revoke { 3 } else { offsets.len() };
    for (i, dx) in offsets.into_iter().take(count).enumerate() {
        let seq = i as u64 + 1;
        let now = clock.advance(STEP + u64::from(seq == 10));
        if revoke && seq == 3 {
            assert!(
                host.kernel_mut()
                    .revoke(None, watcher, Rights::VIEW, |_, _, _| true)
            );
        }
        let x = (seq != 11).then_some(START + dx);
        publish(&mut host, generation, Arc::new(frame(seq, now, x)));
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
    let held = hits(run(false, false));
    let ahead = hits(run(true, false));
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

#[test]
fn the_specialist_counts_hits_using_only_the_delegated_crop() {
    compare();
}

#[test]
fn a_forecast_never_replaces_the_view_grant() {
    assert!(run(true, true).is_empty());
}
