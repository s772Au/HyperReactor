//! F1: a resident model stream always reaches its end.
//!
//! Every case runs the host's own `Host::run` and nothing polls from outside:
//! the loop has to find its next step by itself. A stream that queued several
//! events before the host looked, a stream that closes without a terminal
//! event, and a stream whose last wake lands while the host is inside a step
//! all have to settle on their own.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ProgramRef, RenewMode, SourceKind, TargetKind},
    },
    entries::Access,
    host::{
        Host, HostDeps, MonotonicClock, StopHandle,
        llm::{NORMAL_MODEL_EVENT_QUEUE_CAPACITY, NORMAL_MODEL_EVENT_QUEUE_MAX_BYTES, NORMAL_MODEL_EVENT_QUEUE_MAX_EVENT_BYTES},
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    obs::{EventBus, EventKind, ObsEvent},
    programs::{Limits, Policy},
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const POKER: u64 = 41;

fn limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

fn done() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn text(delta: &str) -> Step {
    Step::Event(TransportEvent::TextDelta(delta.to_owned()))
}

/// A model Trigger on a timer: the resident loop starts it by itself.
fn timed_model() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(0);
    config.source.period_ms = Some(1_000);
    config.target.kind = TargetKind::Llm;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look at the screen".to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = vec!["click".to_owned()];
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(600_000_000);
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Reserved;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

/// A program Trigger that only pokes the host loop: every signal it sends
/// wakes the loop, and nobody subscribes to the name.
fn poker_trigger() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(0);
    config.source.period_ms = Some(5);
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: POKER,
        version: None,
        function: "poke".to_owned(),
    });
    config.limits.max_fires = Some(40);
    config.limits.expires_at_us = Some(600_000_000);
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

struct World {
    host: Host,
    bus: EventBus,
    stop: StopHandle,
    device: Arc<RecordingDevice>,
    model: Option<Handle>,
    log: Arc<Mutex<Vec<String>>>,
}

impl World {
    fn new(scripts: Vec<Vec<Step>>, with_poker: bool) -> Self {
        Self::with_transport(Arc::new(ScriptedTransport::new(scripts)), with_poker)
    }

    fn with_transport(transport: Arc<dyn ModelTransport + Send + Sync>, with_poker: bool) -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let log = Arc::new(Mutex::new(Vec::new()));
        let poke_log = log.clone();
        let poke = Arc::new(move |ctx: &mut ProgramCtx| {
            poke_log.lock().unwrap().push(format!("poke:{}", ctx.event()));
            // Nobody subscribes to this name: the signal only wakes the loop.
            let _ = ctx.signal("poke", json!({"n": ctx.event()}));
            Ok(())
        });
        let mut registry = ProgramRegistry::new();
        registry.install(ProgramSpec::new(POKER, limits()).entry(EntrySpec {
            name: "poke".to_owned(),
            access: Access::Concurrent(4.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(poke),
        }));

        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        let mut policy = hyperreactor_kernel::security::Policy::default();
        for rule in [
            hyperreactor_kernel::security::Rule::TargetIdentity,
            hyperreactor_kernel::security::Rule::HitTestMissing,
            hyperreactor_kernel::security::Rule::HitTestFailed,
            hyperreactor_kernel::security::Rule::UnidentifiedTarget,
        ] {
            policy.set(rule, hyperreactor_kernel::security::Mode::Off);
        }
        config.security.policy = policy;

        let mut deps = HostDeps::new(device.clone());
        deps.output = Arc::new(RecordingOutput::new());
        deps.programs = registry;
        deps.clock = Arc::new(MonotonicClock::new());
        deps.model = Some(transport);
        let mut host = Host::new(config, deps);
        for _ in 0..2_000 {
            if host.scene().observed {
                break;
            }
            host.step(0);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        let bus = host.bus().clone();
        let stop = host.stop_handle();
        let mut world = Self {
            host,
            bus,
            stop,
            device,
            model: None,
            log,
        };
        let model = world
            .host
            .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(timed_model()),
            0,
        )
        .expect("the model instance is registered");
        world.model = Some(model);
        if with_poker {
            world
                .host
                .register(1, Ring::Reactor, Rights::ALL, Arc::new(poker_trigger()), 0)
                .expect("the poker instance is registered");
        }
        world
    }

    /// Run the host's own loop until `done` holds on the bus it writes or a
    /// fixed window passes, then stop it through its own stop handle. Nothing
    /// polls the host from outside: the loop finds its next step by itself,
    /// and the test only reads the bus afterwards.
    fn run_for(&mut self, done: impl Fn(&[ObsEvent]) -> bool + Send + 'static) {
        let bus = self.bus.clone();
        let stop = self.stop.clone();
        let observer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if done(&bus.snapshot(0)) {
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            stop.stop();
        });
        self.host.run();
        observer.join().expect("the observer ended");
    }

    fn events(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.bus
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn model(&self) -> Handle {
        self.model.expect("the model instance")
    }
}

#[test]
fn a_single_completed_event_ends_the_round() {
    let mut world = World::new(vec![vec![done()]], false);
    world.run_for(|events| {
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundFinished)
    });

    assert_eq!(world.events(EventKind::RoundCommitted).len(), 1);
    assert_eq!(world.events(EventKind::RoundFinished).len(), 1);
    assert!(world.events(EventKind::RoundAborted).is_empty());
}

#[test]
fn twelve_fragments_queued_before_the_host_looked_still_commit() {
    // Every event is produced before the host takes its first one: the loop
    // has to find the backlog by itself.
    let mut script: Vec<Step> = (0..12).map(|index| text(&format!("tick {index} "))).collect();
    script.push(Step::Event(TransportEvent::FunctionArgsDone {
        call_id: "c1".to_owned(),
        name: "click".to_owned(),
        arguments: r#"{"x":10,"y":20}"#.to_owned(),
    }));
    script.push(done());
    let mut world = World::new(vec![script], false);
    world.run_for(|events| {
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundFinished)
    });
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 1);
    assert_eq!(world.events(EventKind::RoundFinished).len(), 1);
    assert!(world.events(EventKind::RoundAborted).is_empty());
    // The sealed action ran: it was dispatched, applied and left a receipt.
    assert_eq!(world.events(EventKind::EffectDispatched).len(), 1);
    assert_eq!(world.events(EventKind::EffectApplied).len(), 1);
    assert_eq!(world.device.acts().len(), 1);
    let receipts: Vec<_> = world
        .host
        .kernel()
        .receipts(world.model(), 0, u64::MAX)
        .cloned()
        .collect();
    assert!(
        receipts
            .iter()
            .any(|receipt| receipt.method.name() == "click" && receipt.reported_success),
        "the click left a receipt: {receipts:?}"
    );
    assert!(
        world
            .events(EventKind::Other("intent.refused".to_owned()))
            .is_empty(),
        "nothing was refused"
    );
}

#[test]
fn a_stream_that_closes_without_a_terminal_event_settles() {
    // The audit's own condition: the host goes to sleep first (nothing
    // arrives for 120 ms), then one fragment, then the channel closes without
    // a terminal event. Nothing outside wakes the loop afterwards.
    let mut world = World::new(
        vec![vec![
            Step::Wait(Duration::from_millis(120)),
            text("half a sentence"),
        ]],
        false,
    );
    world.run_for(|events| {
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundAborted)
    });
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert!(
        aborted[0].data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("without a terminal event")),
        "{aborted:?}"
    );
    // Nothing was replayed and no round stays in flight.
    assert!(world.host.llm_rounds().is_empty());
    assert!(world.events(EventKind::EffectDispatched).is_empty());
}

#[test]
fn a_wake_that_lands_inside_the_step_does_not_stall_the_stream() {
    // A program pokes the loop every few milliseconds while the stream runs:
    // its wakes land inside steps, and the stream still has to end by itself.
    let mut script: Vec<Step> = (0..6).map(|index| text(&format!("frag {index} "))).collect();
    script.push(Step::Wait(Duration::from_millis(40)));
    script.push(done());
    let mut world = World::new(vec![script], true);
    world.run_for(|events| {
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundCommitted)
    });
    // The model round committed and ended; the poker's own rounds finished
    // too, so the count is about the model round alone.
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 1);
    let model_round = world
        .events(EventKind::RoundFinished)
        .into_iter()
        .filter(|event| event.trigger == Some(world.model()))
        .count();
    assert_eq!(model_round, 1, "the model round ended");
    assert!(
        world
            .events(EventKind::RoundAborted)
            .into_iter()
            .all(|event| event.trigger != Some(world.model())),
        "the model round was not aborted"
    );
    assert!(
        !world.log.lock().unwrap().is_empty(),
        "the poker really woke the loop"
    );
}

// ---------- Round125 PHASE125: normal LLM rounds use bounded upstream EventSink ----------
const NORMAL_QUEUE_OVERFLOW: &str = "the model transport event queue overflowed its bounded upstream capacity; the step response is incomplete";

#[derive(Clone)]
struct BurstTransport { events: Arc<Mutex<Option<Vec<TransportEvent>>>> }
impl ModelTransport for BurstTransport {
    /// Deliberately sends synchronously on the Host thread (inside stream_into):
    /// bounded try_send must neither block/deadlock nor accept past a bound.
    fn stream_into(&self, _request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        let events = self.events.lock().unwrap().take();
        if let Some(events) = events { for event in events { if !sink.send(event) { break; } } }
    }
}

fn assert_normal_upstream_overflow(tag: &str, events: Vec<TransportEvent>) {
    let transport = Arc::new(BurstTransport { events: Arc::new(Mutex::new(Some(events))) });
    let mut world = World::with_transport(transport, false);
    world.run_for(|events| events.iter().any(|event| event.kind == EventKind::RoundAborted));
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "{tag}: exactly one typed round abort: {aborted:?}");
    assert_eq!(aborted[0].data["reason"], json!(NORMAL_QUEUE_OVERFLOW), "fixed upstream overflow reason, not transport-closed generic: {}", aborted[0].data);
    assert!(aborted[0].data.to_string().len() < 4096, "abort event uses fixed reason, never echoes huge payload");
    assert!(world.events(EventKind::RoundCommitted).is_empty(), "overflow must not commit any partial normal response");
    assert!(world.events(EventKind::EffectDispatched).is_empty(), "no effect from partial overflowed response");
    assert!(world.host.llm_rounds().is_empty(), "aborted round settled, no in-flight retry/deadlock");
    let fired = world.events(EventKind::TriggerFired).len(); assert_eq!(fired, 1, "single-shot normal round started once (no retry request)");
}

#[test]
fn normal_llm_bounded_event_queue_accepts_exact_limits_and_commits_normally() {
    // Exact upstream per-event limit4MiB passes unchanged via real Scripted worker+Host run.
    let big = "n".repeat(NORMAL_MODEL_EVENT_QUEUE_MAX_EVENT_BYTES as usize);
    let mut world = World::new(vec![vec![text(&big), done()]], false);
    world.run_for(|events| events.iter().any(|event| event.kind == EventKind::RoundFinished));
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 1, "exactly max-size normal event accepted and response commits");
    assert_eq!(world.events(EventKind::RoundFinished).len(), 1);
    assert!(world.events(EventKind::RoundAborted).is_empty());
    drop(world);
    // Exact queued payload budget8MiB: eight1MiB events queued by Scripted worker before Host drains.
    let chunk = "q".repeat((NORMAL_MODEL_EVENT_QUEUE_MAX_BYTES / 8) as usize);
    let mut script: Vec<Step> = (0..8).map(|_| text(&chunk)).collect(); script.push(done());
    let mut world = World::new(vec![script], false);
    world.run_for(|events| events.iter().any(|event| event.kind == EventKind::RoundFinished));
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 1, "exact queued-byte budget accepted, normal completion unchanged");
    assert_eq!(world.events(EventKind::RoundFinished).len(), 1);
    assert!(world.events(EventKind::RoundAborted).is_empty());
}

#[test]
fn normal_llm_bounded_event_queue_overflows_fail_closed_without_partial_commit_or_retry() {
    // One event above4MiB: bounded try_send refuses synchronously; Scripted worker stops/closes;
    // Host observes closed+overflowed and aborts with fixed typed reason.
    let over = "x".repeat(NORMAL_MODEL_EVENT_QUEUE_MAX_EVENT_BYTES as usize + 1);
    assert_normal_upstream_overflow("single-4MiB", vec![TransportEvent::TextDelta(over), TransportEvent::Completed { usage: None }]);
    // Event-count bound: exactly8192 zero-payload events accepted; 8193rd refused and closes.
    let mut count_events: Vec<TransportEvent> = (0..=NORMAL_MODEL_EVENT_QUEUE_CAPACITY).map(|_| TransportEvent::ReasoningDelta(String::new())).collect();
    count_events.push(TransportEvent::Completed { usage: None });
    assert_normal_upstream_overflow("count-8192", count_events);
    // Queued payload-byte bound: eight1MiB deltas exactly8MiB accepted; ninth pushes over and is refused.
    // Host drains accepted prefix but no terminal success/commit; overflow abort typed fixed.
    let chunk = "z".repeat((NORMAL_MODEL_EVENT_QUEUE_MAX_BYTES / 8) as usize);
    let mut bytes_events: Vec<TransportEvent> = (0..9).map(|_| TransportEvent::TextDelta(chunk.clone())).collect();
    bytes_events.push(TransportEvent::Completed { usage: None });
    assert_normal_upstream_overflow("bytes-8MiB", bytes_events);
}
