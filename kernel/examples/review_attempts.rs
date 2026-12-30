//! Compare sequential and overlapping local attempts on one committed task.
//! The caller alone drives this closed host. Only the reviewer can signal the
//! parent. The score is slots examined, not elapsed time or model quality.
//! Run with cargo run --offline --locked --example review_attempts.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::config::{BlockKind, BlockSpec, Protocol, SignalSpec, SourceKind},
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramFn, ProgramSpec},
        testing::{RecordingDevice, perf},
    },
    obs::EventKind,
    programs::{Limits, Policy},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(10);
const GOAL: &str = "First mutually free slot, counting from zero";
const BUDGET: u8 = 8;
const METHODS: [(usize, &str); 2] = [(2, "scan"), (3, "mask")];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Revision {
    parent: Handle,
    version: u64,
    node: i64,
}

impl Revision {
    fn current(host: &Host, parent: Handle) -> Option<Self> {
        Some(Self {
            parent,
            version: host.kernel().config_version(parent)?,
            node: host.archive().head(Some(parent))?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct Task {
    revision: Revision,
    free: [u8; 2],
}

#[derive(Clone, Copy, Debug)]
struct Evidence {
    base: Revision,
    method: &'static str,
    checked: u8,
    common: u8,
    first: Option<u8>,
}

impl Task {
    fn solve(self, method: &'static str) -> Evidence {
        let [a, b] = self.free;
        let mut common = 0;
        let mut first = None;
        match method {
            "scan" => {
                for t in 0..BUDGET {
                    let bit = 1u8 << t;
                    if a & bit != 0 && b & bit != 0 {
                        common |= bit;
                        first.get_or_insert(t);
                    }
                }
            }
            "mask" => {
                common = a & b;
                first = (common != 0).then(|| common.trailing_zeros() as u8);
            }
            _ => unreachable!(),
        }
        Evidence {
            base: self.revision,
            method,
            checked: BUDGET,
            common,
            first,
        }
    }

    fn review(self, host: &Host, reports: [Option<Evidence>; 2]) -> Result<Value, &'static str> {
        if Revision::current(host, self.revision.parent) != Some(self.revision) {
            return Err("stale parent");
        }
        let [Some(a), Some(b)] = reports else {
            return Err("incomplete");
        };
        for (r, (_, method)) in [a, b].into_iter().zip(METHODS) {
            if r.base != self.revision || r.method != method || r.checked != BUDGET {
                return Err("wrong attempt");
            }
        }
        if a.first != b.first || a.common != b.common {
            return Err("conflict");
        }
        let expected = self.free[0] & self.free[1];
        if a.common != expected || a.first != (0..BUDGET).find(|i| expected & (1 << i) != 0) {
            return Err("invalid evidence");
        }
        // Select a single reviewed result. Neither candidate supplies a
        // message, a tool call or a change to the parent's permissions.
        Ok(
            json!({"selected":a.method, "parent":a.base.node, "version":a.base.version,
            "goal":GOAL, "slot":a.first,"common":a.common,"checked":a.checked}),
        )
    }
}

fn program(id: u64, rights: Rights, run: ProgramFn) -> ProgramSpec {
    ProgramSpec::new(
        id,
        Limits {
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 1.try_into().unwrap(),
            default: Policy::Ordered,
            rights,
        },
    )
    .entry(EntrySpec {
        name: "run".into(),
        access: Access::Exclusive,
        default: Policy::Ordered,
        rights,
        body: Body::Thread(run),
    })
}

fn drive(host: &mut Host, clock: &ManualClock, done: impl Fn(&Host) -> bool) {
    let stop = host.stop_handle();
    let end = Instant::now() + TIMEOUT;
    loop {
        let seen = stop.generation();
        host.step(clock.now());
        if done(host) {
            return;
        }
        assert!(Instant::now() < end, "local work did not settle");
        stop.wait(Some(Duration::from_millis(1)), seen);
        clock.advance(1);
    }
}

fn idle(host: &Host) -> bool {
    host.rounds().is_empty() && host.llm_rounds().is_empty()
}
fn fire(host: &mut Host, clock: &ManualClock, name: &str) {
    clock.advance(100_000);
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: name.into()
            },
            clock.now()
        ),
        1
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Sequential,
    Parallel,
    Cancel,
    Edit,
    Advance,
    Conflict,
}

// Gates put cancellation and edits between dispatch and completion without
// relying on relative worker speeds. Only the application holds a release.
struct Attempt {
    release: mpsc::Sender<()>,
    source: Arc<OnceLock<Handle>>,
    result: Arc<OnceLock<Option<Evidence>>>,
}

fn attempt(
    deps: &mut HostDeps,
    id: usize,
    method: &'static str,
    rights: Rights,
    parent: Arc<OnceLock<Task>>,
) -> Attempt {
    let (release, rx) = mpsc::channel();
    let gate = Mutex::new(rx);
    let source = Arc::new(OnceLock::new());
    let result = Arc::new(OnceLock::new());
    let live = source.clone();
    let outcome = result.clone();
    let run: ProgramFn = Arc::new(move |ctx| {
        let task = parent.get().ok_or("no task")?;
        live.set(ctx.source()).map_err(|_| "duplicate start")?;
        gate.lock()
            .unwrap()
            .recv_timeout(TIMEOUT)
            .map_err(|_| "gate timeout")?;
        let choice = (!ctx.cancelled()).then(|| task.solve(method));
        outcome.set(choice).map_err(|_| "duplicate result")?;
        Ok(())
    });
    assert!(deps.programs.install(program(id as u64, rights, run)));
    Attempt {
        release,
        source,
        result,
    }
}

fn run(mode: Mode) -> Result<(Option<u8>, u8), &'static str> {
    // The masks in the scripted first reply become the attempts' input.
    let scripts = [json!([44, 56]).to_string(), "Reviewed".into()].map(|s| {
        vec![
            Step::Event(TransportEvent::TextDelta(s)),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]
    });
    let model = Arc::new(ScriptedTransport::new(scripts.into()));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(model.clone());
    deps.clock = clock.clone();
    let relay = Arc::new(Mutex::new(Some(json!({"task":GOAL}))));
    let next = relay.clone();
    let basic = Rights::FIRE | Rights::RUN | Rights::COMMIT | Rights::RENEW;
    let send = basic | Rights::SIGNAL;
    assert!(deps.programs.install(program(
        1,
        send,
        Arc::new(move |ctx| {
            let item = next.lock().unwrap().take().ok_or("no approved message")?;
            if ctx.signal("parent", item).map_err(|e| format!("{e:?}"))? != 1 {
                return Err("missing parent".into());
            }
            Ok(())
        })
    )));
    let task = Arc::new(OnceLock::<Task>::new());
    let attempts = METHODS.map(|(id, method)| attempt(&mut deps, id, method, basic, task.clone()));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive(&mut host, &clock, |h| h.scene().observed);
    let mut cfg = perf::model_trigger(None, "", Protocol::Functions, "schedule", vec![], 1, GOAL);
    cfg.source.kind = SourceKind::Signal;
    cfg.source.external = None;
    cfg.source.signal = Some(SignalSpec {
        name: "parent".into(),
    });
    cfg.input.tools.core = false;
    cfg.input.tools.tail.clear();
    cfg.input.blocks.push(BlockSpec {
        kind: BlockKind::Program,
        source: Some("signal".into()),
        ..Default::default()
    });
    cfg.context.follow = true;
    cfg.output.free_text = true;
    let rights = Rights::FIRE | Rights::INFERENCE | Rights::COMMIT | Rights::RENEW;
    let parent = host
        .register(0, Ring::Supervisor, rights, Arc::new(cfg), clock.now())
        .unwrap();
    let sender = host
        .register(
            1,
            Ring::System,
            send,
            Arc::new(perf::external_program(1, "run", "approve", Some(3))),
            clock.now(),
        )
        .unwrap();
    host.allow_root(sender, parent, "signal").unwrap();
    let workers = METHODS.map(|(id, method)| {
        host.register(
            id,
            Ring::Reactor,
            basic,
            Arc::new(perf::external_program(id as u64, "run", method, Some(1))),
            clock.now(),
        )
        .unwrap()
    });
    fire(&mut host, &clock, "approve");
    drive(&mut host, &clock, idle);
    assert!(host.archive().await_writes(TIMEOUT));
    let revision = Revision::current(&host, parent).unwrap();
    let point = host.archive().prefix(revision.node).unwrap();
    let reply = point.items().last().unwrap();
    assert_eq!(reply["role"], "assistant");
    let free = serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    let task = *task.get_or_init(|| Task { revision, free });
    for (i, attempt) in attempts.iter().enumerate() {
        fire(&mut host, &clock, METHODS[i].1);
        drive(&mut host, &clock, |_| attempt.source.get().is_some());
        assert_eq!(attempt.source.get(), Some(&workers[i]));
        if mode == Mode::Sequential {
            attempt.release.send(()).unwrap();
            drive(&mut host, &clock, idle);
        }
    }
    if mode != Mode::Sequential {
        assert!(attempts.iter().all(|v| v.result.get().is_none()));
        if mode == Mode::Cancel {
            assert!(
                host.kernel_mut()
                    .revoke(None, workers[1], Rights::ALL, |_, _, _| true)
            );
        }
        if mode == Mode::Advance {
            // Leave the configuration intact but commit another parent turn.
            *relay.lock().unwrap() = Some(json!({"task":"Refresh calendars"}));
            fire(&mut host, &clock, "approve");
            drive(&mut host, &clock, |h| {
                h.llm_rounds().is_empty()
                    && h.archive()
                        .head(Some(parent))
                        .is_some_and(|head| head != revision.node)
            });
            assert_eq!(host.kernel().config_version(parent), Some(revision.version));
        }
        if mode == Mode::Edit {
            use hyperreactor_kernel::contract::ConfigVersion;
            let mut cfg = (**host.kernel().config(parent).unwrap()).clone();
            cfg.input.blocks[0].text = "Use the latest slot instead".into();
            host.kernel_mut()
                .replace_config(
                    parent,
                    Arc::new(cfg),
                    ConfigVersion::FIRST.next().unwrap(),
                    clock.now(),
                )
                .unwrap();
        }
        for item in attempts.iter().rev() {
            item.release.send(()).unwrap();
        }
        drive(&mut host, &clock, |h| {
            idle(h) && attempts.iter().all(|v| v.result.get().is_some())
        });
    }
    let mut reports = attempts.map(|a| *a.result.get().unwrap());
    assert!(
        reports[0].is_some(),
        "the first attempt must finish independently"
    );
    assert_eq!(reports[1].is_none(), mode == Mode::Cancel);
    // A value in shared memory alone cannot make the attempt successful.
    let events = host.bus().snapshot(0);
    for (i, worker) in workers.into_iter().enumerate() {
        let event = |kind| {
            let mut matching = events
                .iter()
                .filter(|e| e.trigger == Some(worker) && e.kind == kind);
            let one = matching.next().expect("missing worker receipt");
            assert!(matching.next().is_none());
            assert_eq!(one.data["program"], METHODS[i].0);
            assert_eq!(one.data["function"], "run");
            one
        };
        let start = event(EventKind::ProgramStarted);
        let end = event(EventKind::ProgramFinished);
        assert!(start.round.is_some() && start.round == end.round);
        if reports[i].is_none() {
            assert_eq!(end.data["status"], "cancelled");
            assert_eq!(end.data["confirmed"], true);
        } else {
            assert_eq!(end.data["status"], "finished");
        }
    }
    if mode == Mode::Conflict {
        // A conflicting report picks a later, also free slot.
        reports[1].as_mut().unwrap().first = Some(5);
    }
    let reviewed = task.review(&host, reports);
    if let Ok(selection) = &reviewed {
        *relay.lock().unwrap() = Some(selection.clone());
        fire(&mut host, &clock, "approve");
        drive(&mut host, &clock, idle);
    }
    assert!(host.archive().await_writes(TIMEOUT));
    let requests = model.requests();
    let count = 1 + usize::from(reviewed.is_ok()) + usize::from(mode == Mode::Advance);
    assert_eq!(requests.len(), count);
    assert!(
        host.archive()
            .prefix(revision.node)
            .unwrap()
            .items()
            .eq(point.items())
    );
    check_history(&host, &requests, revision, rights, reviewed.as_ref().ok());
    host.shutdown();
    reviewed?;
    Ok((
        reports[0].unwrap().first,
        reports.iter().flatten().map(|e| e.checked).sum(),
    ))
}

fn check_history(
    host: &Host,
    requests: &[hyperreactor_kernel::transport::ModelRequest],
    revision: Revision,
    rights: Rights,
    reviewed: Option<&Value>,
) {
    let parent = revision.parent;
    let count = requests.len();
    let point = host.archive().prefix(revision.node).unwrap();
    // The transient clock belongs to the request, never to the archive.
    let mut original = requests[0].input.clone();
    assert_eq!(original.len(), 1);
    let tick = original[0]["content"]
        .as_array_mut()
        .unwrap()
        .pop()
        .unwrap();
    let timestamp = tick["text"]
        .as_str()
        .unwrap()
        .strip_prefix("[HR_CLOCK] now_ms=")
        .unwrap();
    assert!(timestamp.parse::<u64>().is_ok());
    assert_eq!(point.items().count(), 2);
    assert_eq!(point.items().next(), original.first());
    let events = host.bus().snapshot(0);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.trigger == Some(parent) && e.kind == EventKind::RoundCommitted)
            .count(),
        count
    );
    assert!(!events.iter().any(|e| matches!(
        e.kind,
        EventKind::EffectDispatched | EventKind::EffectApplied
    )));
    assert_eq!(host.kernel().rights(parent), Some(rights));
    if let Some(selected) = reviewed {
        let input = &requests[1].input;
        assert!(input.iter().take(point.items().count()).eq(point.items()));
        let new = input.last().unwrap();
        assert_eq!(new["role"], "user");
        let payload = new["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part["text"].as_str())
            .find_map(|s| {
                serde_json::from_str::<Value>(s)
                    .ok()
                    .filter(|x| x == selected)
            });
        assert_eq!(payload.as_ref(), Some(selected));
        assert_eq!(input.len(), point.items().count() + 1);
        assert!(!json!(input).to_string().contains("mask"));
        assert_ne!(host.archive().head(Some(parent)), Some(revision.node));
    }
    if reviewed.is_none() {
        assert!(
            !requests
                .iter()
                .any(|r| json!(r.input).to_string().contains("selected"))
        );
    }
}
fn expected(mode: Mode) -> Result<(Option<u8>, u8), &'static str> {
    match mode {
        Mode::Sequential | Mode::Parallel => Ok((Some(3), 16)),
        Mode::Cancel => Err("incomplete"),
        Mode::Advance | Mode::Edit => Err("stale parent"),
        Mode::Conflict => Err("conflict"),
    }
}

fn main() {
    for mode in [
        Mode::Sequential,
        Mode::Parallel,
        Mode::Cancel,
        Mode::Edit,
        Mode::Advance,
        Mode::Conflict,
    ] {
        let result = run(mode);
        println!("{mode:?} {result:?}");
        assert_eq!(result, expected(mode));
    }
}
#[test]
fn same_slot_and_total_budget() {
    for mode in [Mode::Sequential, Mode::Parallel] {
        assert_eq!(run(mode), expected(mode));
    }
}
#[test]
fn cancel_one_attempt() {
    assert_eq!(run(Mode::Cancel), expected(Mode::Cancel));
}
#[test]
fn edit_invalidates_both_attempts() {
    assert_eq!(run(Mode::Edit), expected(Mode::Edit));
}
#[test]
fn later_commit_invalidates_both_attempts() {
    assert_eq!(run(Mode::Advance), expected(Mode::Advance));
}
#[test]
fn conflict_needs_review() {
    assert_eq!(run(Mode::Conflict), expected(Mode::Conflict));
}
