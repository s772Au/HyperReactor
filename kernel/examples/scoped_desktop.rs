//! A real program Trigger drives only the bundled synthetic desktop over stdio.
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{Device, StdioAdapter},
    contract::{
        TriggerConfig,
        config::{ExternalSpec, ProgramRef, RenewMode, RpmClass, SourceKind, TargetKind},
    },
    entries::Access,
    host::{
        Host, HostDeps,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
        testing::perf::{self, Probe, ProbeClock, TimedDevice},
    },
    input::Button,
    obs::{EventKind, bus::EventObserver},
    programs::{Limits, Policy},
    security::{Mode, Rule},
    tools::{Action, Status},
    triggers::Event,
};
use serde_json::json;
use std::{
    path::Path,
    process::ExitCode,
    sync::{Arc, OnceLock, mpsc},
    time::Duration,
};

#[derive(Default)]
struct Checkpoint {
    resume: OnceLock<mpsc::Sender<()>>,
    stopped: OnceLock<bool>,
}

fn drag(ctx: &mut ProgramCtx, checkpoint: Option<&Checkpoint>) -> Result<(), String> {
    // "click" is absent from hello.ops. A rejected request must stay local
    // and must not poison the following supported actions.
    if !matches!(ctx.act(Action::Click { x: 5, y: 5 }), Ok(Status::Failed)) {
        return Err("expected a capability refusal".into());
    }
    for action in [
        Action::Move {
            x: 31,
            y: 43,
            restore: false,
        },
        // Tap Delete explicitly. It must not be released again with Shift.
        Action::HoldKey { code: 0x2e },
        Action::KeyUp { code: 0x2e },
        Action::HoldKey { code: 0x10 },
        Action::HoldButton {
            button: Button::Left,
        },
        Action::Move {
            x: 130,
            y: 95,
            restore: false,
        },
    ] {
        let held = matches!(action, Action::HoldButton { .. });
        let status = ctx.act(action).map_err(|e| format!("{e:?}"))?;
        if status != Status::Success {
            return Err(format!("unexpected status: {status:?}"));
        }
        if held && let Some(point) = checkpoint {
            // The button receipt has arrived. Keep the body alive until Host
            // has sent cleanup, so a release only at normal return cannot pass.
            let (resume, wait) = mpsc::channel();
            point.resume.set(resume).unwrap();
            wait.recv_timeout(Duration::from_secs(10))
                .map_err(|e| e.to_string())?;
            let stopped = ctx.cancelled();
            point.stopped.set(stopped).unwrap();
            if stopped {
                return Ok(());
            }
        }
    }
    // The round owns both inputs. Leave them to normal Host cleanup.
    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let timings = match args.next() {
        None => false,
        Some(flag) if flag == "--timings" && args.next().is_none() => true,
        _ => {
            eprintln!("usage: scoped_desktop [--timings]");
            return ExitCode::FAILURE;
        }
    };
    run(Case::Finish, timings);
    run(Case::Blur, timings);
    if !timings {
        run(Case::Revoke, false);
    }
    ExitCode::SUCCESS
}

#[derive(PartialEq)]
enum Case {
    Finish,
    Blur,
    Revoke,
}

fn run(case: Case, timings: bool) {
    let blur = case == Case::Blur;
    let revoke = case == Case::Revoke;
    let checkpoint = revoke.then(|| Arc::new(Checkpoint::default()));
    let worker = checkpoint.clone();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../desktop/adapter.mjs");
    let mut argv = vec![script.into_os_string()];
    if blur {
        argv.push("--blur-on-drag".into());
    }
    let probe = Probe::new(timings || revoke);
    let device = Arc::new(StdioAdapter::spawn("node", &argv, probe.now_us()).unwrap());
    assert_eq!(device.caps().device, "synthetic-desktop");
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(ProbeClock(probe.clone()));
    let timed =
        (timings || revoke).then(|| Arc::new(TimedDevice::wrap(probe.clone(), device.clone())));
    if let Some(timed) = &timed {
        deps.device = timed.clone();
    }
    let rights = Rights::FIRE | Rights::RUN | Rights::HID | Rights::COMMIT;
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 1.try_into().unwrap(),
        default: Policy::Ordered,
        rights,
    };
    deps.programs
        .install(ProgramSpec::new(1, limits).entry(EntrySpec {
            name: "drag".into(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights,
            body: Body::Thread(Arc::new(move |ctx| drag(ctx, worker.as_deref()))),
        }));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    // HoldButton uses click policy. This isolated synthetic surface has no DOM element.
    config
        .security
        .policy
        .set(Rule::UnidentifiedTarget, Mode::Off);
    let mut host = Host::new(config, deps);
    let mut trigger = TriggerConfig::default();
    trigger.source.kind = SourceKind::External;
    trigger.source.external = Some(ExternalSpec {
        channel: "demo".into(),
    });
    trigger.target.kind = TargetKind::Program;
    trigger.target.program = Some(ProgramRef {
        id: 1,
        version: None,
        function: "drag".into(),
    });
    trigger.limits.budget.rpm_class = RpmClass::Shared;
    trigger.limits.max_fires = Some(1);
    trigger.lifecycle.renew_mode = RenewMode::Once;
    let owner = host
        .register(0, Ring::Reactor, rights, Arc::new(trigger), probe.now_us())
        .unwrap();

    let limit = Duration::from_secs(10);
    let ready = perf::drive_until(&mut host, &probe, limit, |h| h.scene().observed);
    assert!(ready, "missing initial scene");
    assert!(host.scene().foreground);
    let reply = Arc::new(OnceLock::new());
    if timings {
        let observed = reply.clone();
        let probe = probe.clone();
        host.bus().add_observer(EventObserver::new(move |event| {
            if event.kind.as_str() == "input.released" {
                observed.set(probe.now_us()).expect("duplicate release");
            }
        }));
    }
    let event = Event::ExternalChannel {
        channel: "demo".into(),
    };
    let start = probe.now_us();
    assert_eq!(host.deliver(event, start), 1);
    if let Some(point) = &checkpoint {
        assert!(perf::drive_until(&mut host, &probe, limit, |_| point
            .resume
            .get()
            .is_some()));
        let sends = timed.as_ref().unwrap().sends();
        let sent_release = || sends.lock().unwrap().iter().any(|s| s.kind == "release");
        assert!(!sent_release());
        assert!(
            host.kernel_mut()
                .revoke(None, owner, Rights::RUN, |_, _, _| true)
        );
        assert!(!host.kernel().permits(owner, Rights::RUN));
        host.step(probe.now_us());
        assert!(
            sent_release(),
            "cleanup must start while the body is waiting"
        );
        point.resume.get().unwrap().send(()).unwrap();
    }
    let mut idle = None;
    let complete = perf::drive_until(&mut host, &probe, limit, |h| {
        if h.programs_busy() || !h.rounds().is_empty() || h.bridge().outstanding() != 0 {
            return false;
        }
        // Outstanding effects exclude the release, which has its own ticket.
        let pending = h.bridge().pending_releases() != 0;
        idle.get_or_insert_with(|| (probe.now_us(), pending));
        !pending
    });
    let drained = probe.now_us();
    let events = host.bus().snapshot(0);
    assert!(complete, "timeout: {events:?}");
    let refused: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::EffectRejected)
        .collect();
    assert_eq!(refused.len(), 1, "{events:?}");
    assert_eq!(refused[0].data["op"], "click");
    assert!(
        refused[0].data["reason"]
            .as_str()
            .unwrap()
            .contains("unsupported")
    );
    assert!(refused[0].data.get("ticket").is_none());
    let expected = if revoke { 5 } else { 6 };
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == EventKind::EffectDispatched)
            .count(),
        expected
    );
    let applied: Vec<_> = events
        .iter()
        .filter(|e| e.kind == EventKind::EffectApplied)
        .collect();
    assert_eq!(applied.len(), expected, "{events:?}");
    assert_eq!(applied[0].data["reason"], "pointer=-993,123");
    assert_eq!(applied[1].data["op"], "hold_key");
    assert_eq!(applied[2].data["op"], "key_up");
    assert_eq!(applied[3].data["op"], "hold_key");
    assert_eq!(applied[4].data["op"], "hold_button");
    if !revoke {
        assert_eq!(applied[5].data["reason"], "pointer=-894,175");
    }
    let mut releases = events
        .iter()
        .filter(|e| e.kind.as_str() == "input.released");
    let cleanup = releases.next().expect("missing release receipt");
    assert!(releases.next().is_none());
    assert_eq!(
        cleanup.data["requested"],
        json!({"keys":["Shift"],"buttons":["left"],"all":false})
    );
    assert_eq!(host.scene().foreground, !blur);
    if blur {
        // The device released both on blur before Host's cleanup arrived.
        assert_eq!(host.scene().epoch, 2);
        assert_eq!(cleanup.data["released"], json!([]));
    } else {
        assert_eq!(
            cleanup.data["released"],
            json!(["key:Shift", "button:left"])
        );
    }
    assert!(cleanup.round.is_some() && applied.iter().all(|e| e.round == cleanup.round));
    assert_eq!(cleanup.round, refused[0].round);
    let count = |kind| {
        events
            .iter()
            .filter(|e| e.round == cleanup.round && e.kind == kind)
            .count()
    };
    assert_eq!(count(EventKind::RoundFinished), usize::from(!revoke));
    assert_eq!(count(EventKind::RoundAborted), usize::from(revoke));
    if let Some(point) = checkpoint {
        assert_eq!(point.stopped.get(), Some(&true));
        assert_eq!(count(EventKind::ProgramCancelled), 1);
        assert_eq!(count(EventKind::ProgramFinished), 1);
        let finished = events
            .iter()
            .find(|e| e.round == cleanup.round && e.kind == EventKind::ProgramFinished)
            .unwrap();
        assert_eq!(finished.trigger, Some(owner));
        assert_eq!(finished.data["status"], "cancelled");
        assert_eq!(finished.data["confirmed"], true);
    }
    let release = timed.map(|device| {
        let sends = device.sends();
        let sends = sends.lock().unwrap();
        let mut releases = sends.iter().filter(|s| s.kind == "release");
        let send = releases.next().expect("missing release request");
        assert!(releases.next().is_none());
        assert_eq!(cleanup.data["ticket"], send.ticket);
        (send.at_us, send.ticket)
    });
    if timings {
        let (sent, ticket) = release.unwrap();
        let reply = *reply.get().expect("missing release observation");
        let (idle, pending) = idle.unwrap();
        assert!(start <= sent && ordered(sent, idle, pending, reply, drained));
        println!(
            "{}",
            json!({
                "blur": blur, "round": cleanup.round, "release_ticket": ticket,
                "released": cleanup.data["released"], "release_pending_at_idle": pending,
                "us": {"release_send": sent-start, "first_idle": idle-start,
                       "release_reply": reply-start, "drained": drained-start},
            })
        );
    } else if revoke {
        println!(
            "synthetic desktop: cancelled after 5 applied, cleanup={}",
            cleanup.data["released"]
        );
    } else {
        println!(
            "synthetic desktop: blur={blur}, click refused locally, 6 applied, cleanup={}",
            cleanup.data["released"]
        );
    }
    drop(host);
    device.shutdown();
}

fn ordered(send: u64, idle: u64, pending: bool, reply: u64, drained: u64) -> bool {
    // Focus loss may release held inputs before the program returns.
    if pending {
        [send, idle, reply, drained].is_sorted()
    } else {
        [send, reply, idle, drained].is_sorted()
    }
}

#[test]
fn release_can_settle_before_or_after_first_idle() {
    assert!(ordered(1, 2, true, 3, 4));
    assert!(ordered(1, 3, false, 2, 4));
    for pending in [true, false] {
        assert!(ordered(1, 2, pending, 2, 2));
        assert!(!ordered(2, 3, pending, 1, 4));
        assert!(!ordered(1, 3, pending, 4, 2));
    }
    assert!(!ordered(1, 2, false, 3, 4));
    assert!(!ordered(1, 3, true, 2, 4));
}
