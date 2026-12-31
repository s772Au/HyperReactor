//! Compare sequential and overlapping local attempts on one committed task.
//! The caller alone drives this closed host. Only the reviewer can signal the
//! parent. The score is slots examined, not elapsed time or model quality.
//! Run with cargo run --offline --locked --example review_attempts.
//! Append `-- --claim` to check one proposed slot from standard input.
//! See research/harness/README.md for the bounded JSON interface.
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

const CLAIM_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Claim {
    free: [u8; 2],
    first: Option<u8>,
}

fn parse_claim(input: impl std::io::Read) -> Result<Claim, &'static str> {
    use std::io::Read;

    // Require an explicit null for "no common slot". A missing answer
    // must not be interpreted as a proposal.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        free: [u8; 2],
        first: Value,
    }
    let mut bytes = Vec::new();
    input
        .take((CLAIM_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "read failed")?;
    if bytes.len() > CLAIM_BYTES || !bytes.trim_ascii_start().starts_with(b"{") {
        return Err("expected one bounded object");
    }
    let Wire { free, first } = serde_json::from_slice(&bytes).map_err(|_| "invalid claim")?;
    let first = if first.is_null() {
        None
    } else {
        let slot = first
            .as_u64()
            .filter(|n| *n < u64::from(BUDGET))
            .ok_or("invalid slot")?;
        Some(slot as u8)
    };
    Ok(Claim { free, first })
}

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

    fn review(
        self,
        host: &Host,
        reports: [Option<Evidence>; 2],
        claim: Option<Claim>,
    ) -> Result<Value, &'static str> {
        if Revision::current(host, self.revision.parent) != Some(self.revision) {
            return Err("stale parent");
        }
        for (report, (_, method)) in reports.into_iter().zip(METHODS) {
            if report.is_some_and(|r| {
                r.base != self.revision || r.method != method || r.checked != BUDGET
            }) {
                return Err("wrong attempt");
            }
        }
        let [Some(a), Some(b)] = reports else {
            return Err("incomplete");
        };
        if a.first != b.first || a.common != b.common {
            return Err("conflict");
        }
        let expected = self.free[0] & self.free[1];
        if a.common != expected || a.first != (0..BUDGET).find(|i| expected & (1 << i) != 0) {
            return Err("invalid evidence");
        }
        if claim.is_some_and(|c| c.free != self.free || c.first != a.first) {
            return Err("claim mismatch");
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
    CancelPublished,
    FailPublished,
    Edit,
    Advance,
    Conflict,
}

// Gates put cancellation and edits between dispatch and completion without
// relying on relative worker speeds. Only the application holds a release.
enum AfterPublish {
    Return,
    Fail,
    Hold(mpsc::Receiver<()>),
}

struct Attempt {
    release: mpsc::Sender<AfterPublish>,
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
        let after = gate
            .lock()
            .unwrap()
            .recv_timeout(TIMEOUT)
            .map_err(|_| "gate timeout")?;
        let choice = (!ctx.cancelled()).then(|| task.solve(method));
        outcome.set(choice).map_err(|_| "duplicate result")?;
        match after {
            AfterPublish::Return => Ok(()),
            AfterPublish::Fail => Err("failed after publishing".into()),
            AfterPublish::Hold(resume) => resume
                .recv_timeout(TIMEOUT)
                .map_err(|_| "settlement timeout".into()),
        }
    });
    assert!(deps.programs.install(program(id as u64, rights, run)));
    Attempt {
        release,
        source,
        result,
    }
}

fn release_attempts(
    host: &mut Host,
    clock: &ManualClock,
    workers: [Handle; 2],
    attempts: &[Attempt; 2],
    mode: Mode,
) {
    let cancel = |host: &mut Host| {
        assert!(
            host.kernel_mut()
                .revoke(None, workers[1], Rights::ALL, |_, _, _| true)
        );
    };
    if mode == Mode::Cancel {
        cancel(host);
    }
    if mode == Mode::CancelPublished {
        let (resume, hold) = mpsc::channel();
        attempts[1].release.send(AfterPublish::Hold(hold)).unwrap();
        attempts[0].release.send(AfterPublish::Return).unwrap();
        // The independent worker must settle even while the other is held
        // between publishing its candidate and returning to the Host.
        drive(host, clock, |h| {
            attempts[1].result.get().is_some()
                && h.bus()
                    .snapshot(0)
                    .iter()
                    .any(|e| e.trigger == Some(workers[0]) && e.kind == EventKind::ProgramFinished)
        });
        cancel(host);
        resume.send(()).unwrap();
    } else {
        let after = if mode == Mode::FailPublished {
            AfterPublish::Fail
        } else {
            AfterPublish::Return
        };
        attempts[1].release.send(after).unwrap();
        attempts[0].release.send(AfterPublish::Return).unwrap();
    }
}

fn settled_reports(
    host: &Host,
    workers: [Handle; 2],
    attempts: [Attempt; 2],
    mode: Mode,
) -> [Option<Evidence>; 2] {
    let mut reports = attempts.map(|a| *a.result.get().unwrap());
    assert!(
        reports[0].is_some(),
        "the first attempt must finish independently"
    );
    assert_eq!(reports[1].is_none(), mode == Mode::Cancel);
    if matches!(mode, Mode::CancelPublished | Mode::FailPublished) {
        // The answer even agrees with the independent worker.
        let [Some(a), Some(b)] = reports else {
            panic!("expected two candidates");
        };
        assert_eq!((a.common, a.first), (b.common, b.first));
    }
    // A value in shared memory alone cannot make the attempt successful.
    let events = host.bus().snapshot(0);
    let mut spans = [(0, 0); 2];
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
        spans[i] = (start.seq, end.seq);
        let settled = match (i, mode) {
            (1, Mode::Cancel | Mode::CancelPublished) => "cancelled",
            (1, Mode::FailPublished) => "failed",
            _ => "finished",
        };
        assert_eq!(end.data["status"], settled);
        let finished = end.data["status"] == "finished";
        let terminal = if finished {
            EventKind::RoundFinished
        } else {
            EventKind::RoundAborted
        };
        assert!(events.iter().any(|e| {
            e.trigger == Some(worker)
                && e.round == start.round
                && e.kind == terminal
                && start.seq < e.seq
                && e.seq < end.seq
        }));
        if end.data["status"] == "cancelled" {
            assert_eq!(end.data["confirmed"], true);
        }
        if !finished {
            reports[i] = None;
        }
    }
    let [(scan_start, scan_end), (mask_start, mask_end)] = spans;
    assert!(scan_start < mask_start);
    if mode == Mode::Sequential {
        assert!(scan_end < mask_start);
    } else {
        assert!(mask_start < scan_end);
        if mode == Mode::CancelPublished {
            assert!(scan_end < mask_end);
        }
    }
    reports
}

fn run(mode: Mode) -> Result<(Option<u8>, u8), &'static str> {
    run_with_claim(mode, None)
}

fn run_with_claim(mode: Mode, claim: Option<Claim>) -> Result<(Option<u8>, u8), &'static str> {
    // The proposed answer stays with the reviewer. Only the two masks
    // enter the scripted reply that supplies the task to both workers.
    let masks = claim.map_or([44, 56], |c| c.free);
    let scripts = [json!(masks).to_string(), "Reviewed".into()].map(|s| {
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
            attempt.release.send(AfterPublish::Return).unwrap();
            drive(&mut host, &clock, idle);
        }
    }
    if mode != Mode::Sequential {
        assert!(attempts.iter().all(|v| v.result.get().is_none()));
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
        release_attempts(&mut host, &clock, workers, &attempts, mode);
        drive(&mut host, &clock, |h| {
            idle(h) && attempts.iter().all(|v| v.result.get().is_some())
        });
    }
    let mut reports = settled_reports(&host, workers, attempts, mode);
    if mode == Mode::Conflict {
        // A conflicting report picks a later, also free slot.
        reports[1].as_mut().unwrap().first = Some(5);
    }
    #[cfg(test)]
    if reports[1].is_none() {
        // A missing peer must not obscure a malformed surviving report.
        let mut short = reports;
        short[0].as_mut().unwrap().checked -= 1;
        assert_eq!(task.review(&host, short, None), Err("wrong attempt"));
    }
    let reviewed = task.review(&host, reports, claim);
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
        Mode::Cancel | Mode::CancelPublished | Mode::FailPublished => Err("incomplete"),
        Mode::Advance | Mode::Edit => Err("stale parent"),
        Mode::Conflict => Err("conflict"),
    }
}

fn compare_claim(claim: Claim) -> Result<Value, &'static str> {
    let a = run_with_claim(Mode::Sequential, Some(claim));
    let b = run_with_claim(Mode::Parallel, Some(claim));
    if a != b {
        return Err("schedules disagree");
    }
    let mut result = json!({"schedules": 2, "slots_per_schedule": 2 * BUDGET});
    match a {
        Ok((first, checked)) => {
            assert_eq!(checked, 2 * BUDGET);
            result["accepted"] = json!(true);
            result["first"] = json!(first);
        }
        Err("claim mismatch") => result["accepted"] = json!(false),
        Err(reason) => return Err(reason),
    }
    Ok(result)
}

fn main() -> std::process::ExitCode {
    use std::process::ExitCode;
    let mut args = std::env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg != "--claim" || args.next().is_some() {
            eprintln!("usage: review_attempts [--claim]");
            return ExitCode::FAILURE;
        }
        return match parse_claim(std::io::stdin().lock()).and_then(compare_claim) {
            Ok(report) => {
                println!("{report}");
                ExitCode::SUCCESS
            }
            Err(reason) => {
                eprintln!("{reason}");
                ExitCode::FAILURE
            }
        };
    }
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
    ExitCode::SUCCESS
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
fn cancelled_after_publishing_cannot_supply_a_vote() {
    assert_eq!(run(Mode::CancelPublished), Err("incomplete"));
}
#[test]
fn failed_after_publishing_cannot_supply_a_vote() {
    assert_eq!(run(Mode::FailPublished), Err("incomplete"));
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

#[test]
fn proposed_slot_is_checked_in_both_schedules() {
    // Both calendars are free at 2 and 7. A later free slot is still wrong.
    for (free, first, accepted) in [
        ([132, 140], Some(2), true),
        ([132, 140], Some(7), false),
        ([132, 140], None, false),
        ([128, 192], Some(7), true),
        ([255, 1], Some(0), true),
        ([5, 10], None, true),
        ([5, 10], Some(1), false),
    ] {
        let result = compare_claim(Claim { free, first }).unwrap();
        assert_eq!(result["accepted"], accepted);
        assert_eq!(result["schedules"], 2);
        assert_eq!(result["slots_per_schedule"], 16);
        if accepted {
            assert_eq!(result.get("first"), Some(&json!(first)));
        } else {
            assert!(result.get("first").is_none());
        }
    }
}

#[test]
fn only_one_bounded_claim_with_an_explicit_answer_is_admitted() {
    let mut full = br#"{"free":[0,255],"first":null}"#.to_vec();
    full.resize(CLAIM_BYTES, b' ');
    assert_eq!(
        parse_claim(&full[..]).unwrap(),
        Claim {
            free: [0, 255],
            first: None
        }
    );
    full.push(b' ');
    assert!(parse_claim(&full[..]).is_err());
    assert_eq!(
        parse_claim(br#"{"free":[128,192],"first":7}"#.as_slice()).unwrap(),
        Claim {
            free: [128, 192],
            first: Some(7),
        }
    );
    for text in [
        "",
        r#"[[1,1],0]"#,
        r#"{"free":[1,1]}"#,
        r#"{"free":[1,1],"first":0,"first":1}"#,
        r#"{"free":[1,1],"first":0,"selected":"scan"}"#,
        r#"{"free":[1,1,1],"first":0}"#,
        r#"{"free":[-1,255],"first":0}"#,
        r#"{"free":[256,1],"first":0}"#,
        r#"{"free":[1,1],"first":8}"#,
        r#"{"free":[1,1],"first":"0"}"#,
        r#"{"free":[1,1],"first":0.5}"#,
        r#"{"free":[1,1],"first":false}"#,
        r#"{"free":[1,1],"first":0} {}"#,
    ] {
        assert!(parse_claim(text.as_bytes()).is_err(), "{text}");
    }
}
