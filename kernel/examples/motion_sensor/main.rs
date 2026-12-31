//! Run a visual sensor and an independent signal consumer on a recording host.
//! No external model, capture device, bridge service or desktop action is needed.
mod compare;
mod follow;
mod sensor;

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{ExternalSpec, ProgramRef, RenewMode, SignalSpec, SourceKind, TargetKind},
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramFn, ProgramRegistry, ProgramSpec},
        testing::RecordingDevice,
    },
    media::frame::StoredFrame,
    obs::EventKind,
    programs::{Limits, Policy},
    triggers::Event,
};
use sensor::{START, STEP, Selection, frame};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

fn program(id: u64, rights: Rights, run: ProgramFn) -> ProgramSpec {
    ProgramSpec::new(
        id,
        Limits {
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 2.try_into().unwrap(),
            default: Policy::Ordered,
            rights,
        },
    )
    .entry(EntrySpec {
        name: "run".into(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights,
        body: Body::Thread(run),
    })
}

fn config(id: u64) -> Arc<TriggerConfig> {
    let mut t = TriggerConfig::default();
    if id == 1 {
        t.source.kind = SourceKind::External;
        t.source.external = Some(ExternalSpec {
            channel: "frame".into(),
        });
    } else {
        t.source.kind = SourceKind::Signal;
        t.source.signal = Some(SignalSpec {
            name: "motion".into(),
        });
    }
    t.target.kind = TargetKind::Program;
    t.target.program = Some(ProgramRef {
        id,
        version: None,
        function: "run".into(),
    });
    t.target.policy = hyperreactor_kernel::contract::config::Policy::Ordered;
    t.limits.max_fires = Some(32);
    t.limits.expires_at_us = Some(10_000_000);
    t.lifecycle.renew_mode = RenewMode::Auto;
    Arc::new(t)
}

fn open(registry: ProgramRegistry, clock: &Arc<ManualClock>) -> (Host, Arc<RecordingDevice>) {
    let device = Arc::new(RecordingDevice::default());
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    deps.programs = registry;
    let mut options = HostConfig::default();
    options.tools.enabled = false;
    let mut host = Host::new(options, deps);
    // A worker may request frame 1 before the first device-scene response.
    // Bind this synthetic stream once, after that response has been processed.
    let ready = Instant::now() + Duration::from_secs(5);
    while !host.scene().observed {
        host.step(clock.now());
        assert!(Instant::now() < ready, "initial scene missing");
        std::thread::yield_now();
    }
    assert_eq!(host.scene().epoch, 1);
    (host, device)
}

fn publish(host: &mut Host, generation: u64, image: Arc<StoredFrame>, now: u64) {
    assert!(image.captured_us <= now);
    host.frames().publish_in_scene(image, generation);
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "frame".into()
            },
            now
        ),
        1
    );
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        host.step(now);
        if host.rounds().is_empty() {
            break;
        }
        assert!(Instant::now() < until, "program did not settle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn check_rounds(host: &Host, counts: [(Handle, usize); 2]) {
    let events = host.bus().snapshot(0);
    for (handle, expected) in counts {
        let completed = events
            .iter()
            .filter(|e| e.trigger == Some(handle) && e.kind == EventKind::ProgramFinished)
            .collect::<Vec<_>>();
        assert_eq!(completed.len(), expected);
        for event in completed {
            assert_eq!(event.data["status"], "finished");
            assert!(event.round.is_some());
            assert!(
                events
                    .iter()
                    .any(|close| close.kind == EventKind::RoundFinished
                        && close.trigger == Some(handle)
                        && close.round == event.round)
            );
        }
    }
}

fn exercise(timing: bool) {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let output = Arc::new(Mutex::new(Vec::<(Option<Handle>, Value)>::new()));
    let received = output.clone();
    let reader_clock = clock.clone();
    let state = Mutex::new((Selection::new(), None));
    let base = Rights::FIRE | Rights::RUN | Rights::COMMIT | Rights::RENEW;
    let sensor_rights = base | Rights::VIEW | Rights::SIGNAL;
    let mut registry = ProgramRegistry::new();
    registry.install(program(
        1,
        sensor_rights,
        Arc::new(move |ctx| {
            let Some(image) = ctx.latest_frame() else {
                return Ok(());
            };
            let now = reader_clock.now();
            let Some(target) = image.captured_us.checked_add(STEP) else {
                return Ok(());
            };
            let forecast = {
                let mut state = state.lock().unwrap();
                let (selection, reader) = &mut *state;
                let Some(tracker) = selection.observe(ctx.source(), &image, now) else {
                    return Ok(());
                };
                reader
                    .get_or_insert_with(|| tracker.motion_sensor())
                    .forecast(now, target)
            };
            if let Some(f) = forecast {
                let signal = json!({
                    "frame": image.sequence, "captured_us": f.captured_us, "target_us": f.target_us,
                    "measured": f.measured, "predicted": f.predicted, "residual_px": f.residual_px
                });
                let delivered = ctx.signal("motion", signal).map_err(|e| format!("{e:?}"))?;
                if delivered != 1 {
                    return Err("missing listener".into());
                }
            }
            Ok(())
        }),
    ));
    registry.install(program(
        2,
        base,
        Arc::new(move |ctx| {
            let sample = ctx.args().cloned().ok_or("missing payload")?;
            received.lock().unwrap().push((ctx.sender(), sample));
            Ok(())
        }),
    ));

    let (mut host, device) = open(registry, &clock);
    let generation = host.scene().generation;
    let watcher = host
        .register(0, Ring::Reactor, sensor_rights, config(1), clock.now())
        .unwrap();
    let listener = host
        .register(1, Ring::Reactor, base, config(2), clock.now())
        .unwrap();

    compare::run(watcher);
    if timing {
        compare::timing(watcher);
    }

    // The first two motions are 3 px and 2 px. The last frame has no VIEW grant.
    for (i, x) in [START, START + 3, START + 5, START + 7]
        .into_iter()
        .enumerate()
    {
        let now = clock.advance(STEP);
        let image = Arc::new(frame(i as u64 + 1, now, Some(x)));
        if i == 3 {
            assert!(
                host.kernel_mut()
                    .revoke(None, watcher, Rights::VIEW, |_, _, _| true)
            );
        }
        publish(&mut host, generation, image, now);
        assert_eq!(
            output.lock().unwrap().len(),
            i.min(2),
            "unexpected signal at frame {}",
            i + 1
        );
    }
    let rows = output.lock().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(sender, _)| *sender == Some(watcher)));
    let first = &rows[0].1;
    let second = &rows[1].1;
    assert_eq!(first["frame"], 2);
    assert_eq!(first["measured"], json!([27, 8]));
    assert_eq!(first["predicted"], json!([30, 8]));
    assert_eq!(first["target_us"], second["captured_us"]);
    assert_eq!(second["frame"], 3);
    assert_eq!(second["measured"], json!([29, 8]));
    assert_eq!(second["residual_px"], json!([-1, 0]));
    assert_eq!(second["predicted"], json!([32, 8]));
    check_rounds(&host, [(watcher, 4), (listener, 2)]);
    assert!(device.acts().is_empty());
    println!("{first}\n{second}");
    drop(rows);
    host.shutdown();
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => exercise(false),
        [arg] if arg == "--timing" => exercise(true),
        [arg] if arg == "--follow" => follow::compare(),
        [arg] if arg == "--jitter" => follow::jitter(),
        _ => {
            eprintln!("usage: motion_sensor [--timing | --follow | --jitter]");
            std::process::exit(2);
        }
    }
}

#[test]
fn signal_carries_a_corrected_forecast_only_with_view() {
    exercise(false);
}
