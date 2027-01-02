//! T04 phase 2: the host loop, emergency stop and events.
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{DeviceMessage, DeviceRequest},
    contract::{
        TriggerConfig,
        config::{
            ExternalSpec, Policy as QueuePolicy, ProgramRef, RenewMode, RpmClass, SourceKind,
            TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock, StopHandle,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    obs::EventKind,
    programs::{Limits, Policy},
    triggers::Event,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

#[path = "test_helpers/limits.rs"]
mod test_limits;

#[path = "test_helpers/security_policy.rs"]
mod test_security_policy;

use test_limits::limits;
use test_security_policy::open_policy;

const NOW: u64 = 5_000_000;
const MS: u64 = 1_000;
/// Real-time ceiling for completion conditions that depend on worker, pump,
/// or device threads. A loaded machine can delay a thread beyond a fixed
/// step count, so tests wait on the condition with an explicit timeout.
const WAIT_LIMIT: Duration = Duration::from_secs(20);

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
    gate: Arc<AtomicBool>,
}

impl World {
    fn new() -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let gate = Arc::new(AtomicBool::new(false));
        let program_gate = gate.clone();
        let program = Arc::new(move |ctx: &mut ProgramCtx| {
            while !program_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        let mut registry = ProgramRegistry::new();
        registry.install(ProgramSpec::new(17, limits()).entry(EntrySpec {
            name: "predict".to_owned(),
            access: Access::Concurrent(2.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(program),
        }));
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        let mut deps = HostDeps::new(device.clone());
        deps.programs = registry;
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let host = Host::new(config, deps);
        Self {
            host,
            device,
            clock,
            gate,
        }
    }

    fn step(&mut self) -> usize {
        let now = self.clock.advance(MS);
        self.host.step(now)
    }

    fn events(&self, kind: EventKind) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }
}

fn periodic(first_ms: u64, period_ms: u64) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config
}

fn external_program(channel: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".to_owned(),
    });
    config.target.policy = QueuePolicy::Ordered;
    config.schedule.max_inflight = Some(2);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

#[test]
fn an_idle_host_neither_polls_the_device_nor_wakes_itself() {
    let mut world = World::new();
    // The only device request a fresh host makes is the first scene reading.
    assert_eq!(world.device.requests().len(), 1);
    let started = Instant::now();
    for _ in 0..50 {
        assert_eq!(world.step(), 0);
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a step never waits for a device"
    );
    assert_eq!(world.device.requests().len(), 1, "idle hosts do not poll");
    assert_eq!(world.host.next_wake_us(), None, "nothing is due");
}

#[test]
fn next_wake_is_the_earliest_deadline() {
    let mut world = World::new();
    let late = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(periodic(9_000, 1_000)), NOW)
        .unwrap();
    let early = world
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(periodic(7_000, 1_000)), NOW)
        .unwrap();
    assert_eq!(world.host.kernel().next_due_us(late), Some(NOW + 4_000 * MS));
    assert_eq!(world.host.kernel().next_due_us(early), Some(NOW + 2_000 * MS));
    assert_eq!(world.host.next_wake_us(), Some(NOW + 2_000 * MS));
    // A trigger without a timer does not move the wake.
    world
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(external_program("frames")), NOW)
        .unwrap();
    assert_eq!(world.host.next_wake_us(), Some(NOW + 2_000 * MS));
}

#[test]
fn the_stop_handle_stops_a_running_host() {
    let mut world = World::new();
    let stop = world.host.stop_handle();
    stop.stop();
    world.step();
    assert!(world.host.is_estopped());
    assert_eq!(world.host.estop_reason(), Some("stop handle"));
    assert_eq!(world.device.estops().len(), 1);
}

#[test]
fn an_adapter_estop_stops_the_host_and_cancels_in_flight_rounds() {
    let mut world = World::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(external_program("frames")),
            NOW,
        )
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW + 1,
    );
    for _ in 0..5 {
        world.step();
    }
    assert!(!world.host.rounds().is_empty(), "a program round is in flight");

    world.device.push(DeviceMessage::Estop {
        reason: "the page crashed".to_owned(),
    });
    // The device pump delivers the message and wakes the host.
    let stop_deadline = Instant::now() + WAIT_LIMIT;
    while !world.host.is_estopped() {
        assert!(
            Instant::now() < stop_deadline,
            "the host did not observe the adapter estop within the {}s bounded real wait; events={:?}",
            WAIT_LIMIT.as_secs(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.host.is_estopped());
    assert_eq!(world.host.estop_reason(), Some("the page crashed"));
    assert_eq!(
        world.device.estops(),
        vec!["the page crashed".to_owned()],
        "the adapter is told to stop"
    );
    let releases = world
        .device
        .requests()
        .into_iter()
        .filter(|(_, request, _)| matches!(request, DeviceRequest::Release(_)))
        .count();
    assert_eq!(releases, 1, "held inputs are released");

    // No new round starts after the stop.
    assert_eq!(
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            world.clock.now() + 1,
        ),
        0
    );
    // The in-flight round is aborted and nothing is replayed.
    world.gate.store(true, Ordering::SeqCst);
    let abort_deadline = Instant::now() + WAIT_LIMIT;
    while !world.host.rounds().is_empty() {
        assert!(
            Instant::now() < abort_deadline,
            "the aborted round did not end within the {}s bounded real wait; busy={} events={:?}",
            WAIT_LIMIT.as_secs(),
            world.host.programs_busy(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.host.rounds().is_empty(), "every in-flight round ended");
    assert!(!world.events(EventKind::RoundAborted).is_empty());
    assert_eq!(world.device.acts().len(), 0, "nothing was replayed");
    let _ = handle;
}

#[test]
fn the_panel_entry_stops_the_host_too() {
    let mut world = World::new();
    // The panel's handler is host code: it calls `Host::estop`.
    world.host.estop("panel");
    assert!(world.host.is_estopped());
    assert_eq!(world.host.estop_reason(), Some("panel"));
    assert_eq!(world.device.estops(), vec!["panel".to_owned()]);
    assert_eq!(world.step(), 0, "no round starts after a stop");
}

#[test]
fn event_sequence_numbers_increase_and_cover_the_lifecycle() {
    let mut world = World::new();
    world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(external_program("frames")),
            NOW,
        )
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW + 1,
    );
    for _ in 0..10 {
        world.step();
    }
    world.gate.store(true, Ordering::SeqCst);
    let finish_deadline = Instant::now() + WAIT_LIMIT;
    while world.events(EventKind::ProgramFinished).is_empty() {
        assert!(
            Instant::now() < finish_deadline,
            "the program did not report ProgramFinished within the {}s bounded real wait; events={:?}",
            WAIT_LIMIT.as_secs(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let events = world.host.bus().snapshot(0);
    assert!(
        events.windows(2).all(|w| w[0].seq < w[1].seq),
        "sequence numbers increase"
    );
    for kind in [
        EventKind::TriggerCreated,
        EventKind::TriggerFired,
        EventKind::RoundStarted,
        EventKind::ProgramEnqueued,
        EventKind::ProgramStarted,
        EventKind::ProgramFinished,
        EventKind::RoundFinished,
    ] {
        assert!(!world.events(kind.clone()).is_empty(), "missing {kind}");
    }
}

#[test]
fn a_due_deadline_makes_the_next_step_productive() {
    let mut world = World::new();
    let mut config = periodic(6_000, 100);
    // A program target: a model round would need a model.
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".to_owned(),
    });
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).unwrap();
    // Walk to the deadline without stepping past it.
    while world.clock.now() < due {
        world.clock.advance(1_000);
    }
    assert_eq!(world.host.next_wake_us(), Some(due));
    let started = world.step();
    assert_eq!(started, 1, "the due deadline produced a round");
    assert!(
        world.host.next_wake_us().is_some_and(|at| at > due),
        "the deadline moved on"
    );
}

#[test]
fn a_device_estop_reaches_a_host_with_no_deadline() {
    // The host has no deadline at all: the adapter estop must still reach it
    // and end the loop.
    let mut world = World::new();
    let device = world.device.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        device.push(DeviceMessage::Estop {
            reason: "probe".to_owned(),
        });
    });
    let started = Instant::now();
    world.host.run();
    let elapsed = started.elapsed();
    thread.join().unwrap();
    assert!(
        elapsed < Duration::from_secs(2),
        "the loop ended within the bound ({elapsed:?})"
    );
    assert!(
        world.host.is_estopped(),
        "an adapter estop reached a host with no deadline"
    );
    assert_eq!(world.device.estops(), vec!["probe".to_owned()]);
}

#[test]
fn an_explicit_wake_reaches_a_waiting_loop() {
    // A loop that waits with no deadline returns as soon as it is woken.
    let mut world = World::new();
    let handle = world.host.stop_handle();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        handle.wake();
        std::thread::sleep(Duration::from_millis(20));
        handle.stop();
    });
    let started = Instant::now();
    world.host.run();
    thread.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a wake plus a stop ended the loop"
    );
}

#[test]
fn a_wake_between_the_generation_read_and_the_wait_is_not_lost() {
    // A waiter that read the generation, then got woken before it blocked,
    // must return at once instead of sleeping through the wake.
    for _ in 0..100 {
        let handle = StopHandle::new();
        let seen = handle.generation();
        handle.wake();
        let started = Instant::now();
        handle.wait(None, seen);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "a wake before the wait is not lost"
        );
    }
}

#[test]
fn next_wake_never_offers_a_deadline_that_has_passed() {
    // Four paths that used to hand a past instant to the loop.
    let mut world = World::new();
    // 1. A freshness deadline that has passed while a round is still in flight.
    let mut config = external_program("frames");
    config.validity.max_age_ms = Some(20);
    let handle = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW + 1,
    );
    let _ = handle;
    // 2. A program call deadline that has passed.
    // 3. An expired instance that still has a round in flight.
    // 4. A Grace round the scheduler refuses to start.
    let mut iterations = 0;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Some(at) = world.host.next_wake_us() {
            assert!(
                at > world.host.now(),
                "a deadline in the past is never offered: {at} <= {}",
                world.host.now()
            );
        }
        let now = world.clock.advance(1_000);
        world.host.step(now);
        iterations += 1;
    }
    assert!(
        iterations > 20,
        "the loop kept stepping: {iterations} iterations in one second"
    );
}

#[test]
fn an_idle_host_stays_idle() {
    let mut world = World::new();
    let before = world.device.requests().len();
    // An idle host has no deadline at all, so a real loop would block; a
    // manual driver can step as often as it likes and still see no work.
    for _ in 0..20 {
        assert_eq!(world.host.next_wake_us(), None, "nothing is due");
        let now = world.clock.advance(1_000);
        world.host.step(now);
    }
    assert_eq!(
        world.device.requests().len(),
        before,
        "an idle host sends nothing"
    );
    assert!(world.host.rounds().is_empty());
}

#[test]
fn the_pump_does_not_poll_while_nothing_is_in_flight() {
    let mut world = World::new();
    // Let the host settle and answer the first scene reading.
    let settle_deadline = Instant::now() + WAIT_LIMIT;
    let settle_started = Instant::now();
    while !world.host.scene().observed || settle_started.elapsed() < Duration::from_millis(50) {
        assert!(
            Instant::now() < settle_deadline,
            "the idle pump host did not settle within the {}s bounded real wait; scene_observed={}",
            WAIT_LIMIT.as_secs(),
            world.host.scene().observed
        );
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let before = world.device.polls();
    std::thread::sleep(Duration::from_millis(200));
    let during = world.device.polls() - before;
    assert!(
        during < 60,
        "an idle host polls the device at the idle bound, not at the in-flight rate: {during}"
    );
}

#[test]
fn program_events_carry_the_function() {
    let mut world = World::new();
    world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(external_program("frames")),
            NOW,
        )
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW + 1,
    );
    for _ in 0..10 {
        world.step();
    }
    for kind in [
        EventKind::ProgramEnqueued,
        EventKind::ProgramStarted,
        EventKind::ProgramCancelled,
    ] {
        for event in world.events(kind.clone()) {
            assert!(
                event.data.get("function").is_some(),
                "{kind} carries the function: {}",
                event.data
            );
            assert!(event.data.get("program").is_some());
        }
    }
    assert!(!world.events(EventKind::ProgramEnqueued).is_empty());
}

#[test]
fn an_estop_settles_what_the_kernel_still_holds() {
    let mut world = World::new();
    world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(external_program("frames")),
            NOW,
        )
        .unwrap();
    for _ in 0..3 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            world.clock.now(),
        );
    }
    for _ in 0..5 {
        world.step();
    }
    world.host.estop("panel");
    world.gate.store(true, Ordering::SeqCst);
    let settle_deadline = Instant::now() + WAIT_LIMIT;
    while !world.host.rounds().is_empty() {
        assert!(
            Instant::now() < settle_deadline,
            "the estopped host did not settle its rounds within the {}s bounded real wait; busy={} events={:?}",
            WAIT_LIMIT.as_secs(),
            world.host.programs_busy(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        world.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        world.host.rounds().is_empty(),
        "every round ended, none was dropped with a turn inside"
    );
    assert!(
        world
            .events(EventKind::ProgramCancelled)
            .iter()
            .any(|event| event.data["reason"] == serde_json::json!("panel")),
        "the queued invocations were cancelled"
    );
}

#[test]
fn a_model_trigger_without_a_model_never_charges_admission() {
    let mut world = World::new();
    let mut config = periodic(6_000, 100);
    config.target.kind = TargetKind::Llm;
    world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    for _ in 0..40 {
        world.step();
    }
    assert_eq!(world.host.model_counters(), (0, 0));
    assert_eq!(
        world.host.kernel().admission_charges(),
        (0, 0),
        "the kernel charged no model round"
    );
    assert!(
        world
            .events(EventKind::RoundStarted)
            .iter()
            .all(|event| event.data["target"] != serde_json::json!("llm")),
        "no model round started"
    );
}

#[test]
fn an_unavailable_model_drops_a_fresh_broadcast_with_one_trigger_event_receipt() {
    let mut world = World::new();
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "go".to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    let h = world
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let at = NOW + 10;
    let started = world.host.deliver(
        Event::ExternalChannel {
            channel: "go".to_owned(),
        },
        at,
    );
    assert_eq!(started, 0, "no model round can start without a model");
    let ledger = world.host.kernel().event_ledger(h).expect("event ledger");
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (1, 0, 0, 1, 0)
    );
    assert_eq!(ledger.pending_since_us, None);
    assert_eq!(ledger.pending_superseded, 0);
    let receipts = world.events(EventKind::Other("trigger.event".to_owned()));
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    assert_eq!(receipt.trigger, Some(h));
    assert_eq!(receipt.at_us, at);
    assert_eq!(receipt.data["outcome"], serde_json::json!("dropped"));
    assert_eq!(
        receipt.data["reason"],
        serde_json::json!("host_unavailable")
    );
    assert_eq!(receipt.data["source"], serde_json::json!("external"));
    assert_eq!(receipt.data["name"], serde_json::json!("go"));
    assert_eq!(receipt.data["opportunity_us"], serde_json::json!(at));
    assert_eq!(receipt.data["waited_us"], serde_json::json!(0));
    assert_eq!(receipt.data["attempts"], serde_json::json!(1));
    assert_eq!(receipt.data["merged"], serde_json::json!(0));
    assert!(receipt.data["merged_into"].is_null());
    assert_eq!(world.host.model_counters(), (0, 0));
    assert_eq!(world.host.kernel().admission_charges(), (0, 0));
    assert!(
        world
            .events(EventKind::Other("trigger.tick".to_owned()))
            .is_empty()
    );
    // A later fresh broadcast is a new terminal opportunity, never a retained
    // pending offer that could be retried after a model appears.
    let later = at + 50;
    assert_eq!(
        world.host.deliver(
            Event::ExternalChannel {
                channel: "go".to_owned(),
            },
            later,
        ),
        0
    );
    let ledger = world.host.kernel().event_ledger(h).expect("event ledger");
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.dropped,
            ledger.pending
        ),
        (2, 0, 2, 0)
    );
    let receipts = world.events(EventKind::Other("trigger.event".to_owned()));
    assert_eq!(receipts.len(), 2);
    assert_eq!(
        receipts[1].data["reason"],
        serde_json::json!("host_unavailable")
    );
    assert_eq!(receipts[1].data["opportunity_us"], serde_json::json!(later));
    assert!(!world.host.kernel().has_pending_event(h));
}

// ---------------------------------------------------------------------------
// T04-LOOP: wakes and deadlines of the resident loop.
//
// `Host::run` reads the generation of its stop handle before it steps, so a
// wake that lands while the step looks for work makes the wait that follows
// return at once. `step` consumes every item that is due and can advance, so
// `next_wake_us` never has to offer an instant that has passed.
// ---------------------------------------------------------------------------
use hyperreactor_kernel::adapter::{Caps, Device, Ticket};
use hyperreactor_kernel::host::Clock;
use hyperreactor_kernel::host::config::AdmissionConfig;
use hyperreactor_kernel::host::program::{ProgramFn, ProgramRunner};
use hyperreactor_kernel::obs::ObsEvent;
use hyperreactor_kernel::tools::Action;
use hyperreactor_kernel::transport::ModelTransport;
use hyperreactor_kernel::transport::testing::ScriptedTransport;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// The cases below drive resident loops with wall-clock bounds. They run one
/// at a time, so that none of them starves another.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a loop may take to consume what woke it. The contract is 200 ms
/// and the cases measure a few milliseconds on an idle machine; the bound is
/// kept wide enough for a machine that other builds are using, because a lost
/// wake never completes at all and is what these cases are after.
const BOUND: Duration = Duration::from_secs(10);

/// How long a case waits for work that a broken loop would never consume.
const WATCHDOG: Duration = Duration::from_secs(20);

/// How long the waker thread waits for the loop to open a window and to
/// answer its last wake. Only a swallowed wake, which is never answered, runs
/// into it.
const PATIENCE: Duration = Duration::from_secs(30);

fn concurrent() -> Access {
    Access::Concurrent(2.try_into().unwrap())
}

fn registry_with(entry: &str, access: Access, body: ProgramFn) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(17, limits()).entry(EntrySpec {
        name: entry.to_owned(),
        access,
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
    registry
}

/// A program that stays in flight until the gate opens or the round is
/// cancelled.
fn gated(gate: Arc<AtomicBool>) -> ProgramFn {
    Arc::new(move |ctx: &mut ProgramCtx| {
        while !gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    })
}

/// A host with the tools off, eight slots and a device that reports no element
/// metadata.
fn loop_host_with(
    device: Arc<dyn Device>,
    programs: ProgramRegistry,
    clock: Arc<dyn Clock>,
    model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    tweak: impl FnOnce(&mut HostConfig),
) -> Host {
    loop_host_core(device, programs, clock, model, tweak, None)
}

/// Same host fixture with the test-only `PassProbeRunner` installed. The
/// runner polls on the host thread in every real `Host::step`; it is how
/// `LoopClock` distinguishes a new pass from an optional post-step read.
fn loop_host_probed(
    device: Arc<dyn Device>,
    programs: ProgramRegistry,
    clock: Arc<LoopClock>,
    model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    tweak: impl FnOnce(&mut HostConfig),
) -> Host {
    loop_host_core(device, programs, clock.clone(), model, tweak, Some(clock))
}

fn loop_host_core(
    device: Arc<dyn Device>,
    programs: ProgramRegistry,
    clock: Arc<dyn Clock>,
    model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    tweak: impl FnOnce(&mut HostConfig),
    probe: Option<Arc<LoopClock>>,
) -> Host {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 8;
    config.security.policy = open_policy();
    tweak(&mut config);
    let mut deps = HostDeps::new(device);
    deps.programs = programs;
    deps.clock = clock;
    deps.model = model;
    if let Some(clock) = probe {
        deps.runners.push(Box::new(PassProbeRunner { clock }));
    }
    Host::new(config, deps)
}

fn loop_host(device: Arc<dyn Device>, programs: ProgramRegistry, clock: Arc<dyn Clock>) -> Host {
    loop_host_with(device, programs, clock, None, |_| {})
}

fn program_target(config: &mut TriggerConfig) {
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".to_owned(),
    });
    config.target.policy = QueuePolicy::Ordered;
}

/// A one-shot program Trigger that is due the moment it is registered.
fn once_program() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Once;
    config.source.at_ms = Some(NOW / MS);
    program_target(&mut config);
    config.schedule.max_inflight = Some(2);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

/// A periodic program Trigger that renews only when a round asks for it: the
/// contract default, which leaves a silent instance waiting for a Grace round.
fn explicit_periodic(period_ms: u64) -> TriggerConfig {
    let mut config = periodic(NOW / MS, period_ms);
    program_target(&mut config);
    config.lifecycle.renew_mode = RenewMode::Explicit;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config
}

/// A one-shot model Trigger that is due the moment it is registered.
fn once_model() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Once;
    config.source.at_ms = Some(NOW / MS);
    config.target.kind = TargetKind::Llm;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

/// A device that answers at once and then keeps the caller inside `send` for
/// `delay`: the pump drains the receipt and wakes the loop while the host is
/// still inside its step.
struct SlowSend {
    inner: Arc<RecordingDevice>,
    delay: Duration,
    estop: Option<String>,
}

impl Device for SlowSend {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        let act = matches!(request, DeviceRequest::Act(_));
        let ticket = self.inner.send(request, now_us);
        if let (Some(reason), true) = (&self.estop, act) {
            self.inner.push(DeviceMessage::Estop {
                reason: reason.clone(),
            });
        }
        std::thread::sleep(self.delay);
        ticket
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        self.inner.poll()
    }

    fn cancel(&self, tickets: &[Ticket]) {
        self.inner.cancel(tickets)
    }

    fn estop(&self, reason: &str) {
        self.inner.estop(reason)
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }
}

/// Runs the resident loop until `done` sees what it waits for on the bus, or
/// until a watchdog stops the host. Returns whether the bus ever showed it and
/// how long that took.
fn run_until(
    host: &mut Host,
    watchdog: Duration,
    done: impl Fn(&[ObsEvent]) -> bool + Send + 'static,
) -> (bool, Duration) {
    let bus = host.bus().clone();
    let stop = host.stop_handle();
    let started = Instant::now();
    let found = Arc::new(AtomicBool::new(false));
    let found_at = Arc::new(Mutex::new(Duration::ZERO));
    let monitor_found = found.clone();
    let monitor_at = found_at.clone();
    let monitor = std::thread::spawn(move || {
        let deadline = Instant::now() + watchdog;
        loop {
            if done(&bus.snapshot(0)) {
                *monitor_at.lock().unwrap() = started.elapsed();
                monitor_found.store(true, Ordering::SeqCst);
                stop.stop();
                return;
            }
            if Instant::now() >= deadline {
                stop.stop();
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    host.run();
    monitor.join().unwrap();
    let at = *found_at.lock().unwrap();
    (found.load(Ordering::SeqCst), at)
}

fn count(events: &[ObsEvent], kind: EventKind) -> usize {
    events.iter().filter(|event| event.kind == kind).count()
}

/// The host's first scene reading arrives through the pump. Wait for it, so
/// that no effect is refused for want of an observation.
fn settle_scene(host: &mut Host) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !host.scene().observed {
        assert!(
            Instant::now() < deadline,
            "the host did not observe the scene within the {}s bounded real wait",
            WAIT_LIMIT.as_secs()
        );
        host.step(NOW);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(host.scene().observed, "the host observed the scene");
}

// ---- N1: a wake that lands inside the step --------------------------------

#[test]
fn a_receipt_whose_wake_lands_inside_the_step_is_not_lost() {
    let _serial = serial();
    // The device answers at once and then keeps the host inside its step long
    // enough for the pump to drain the receipt and wake the loop. The wake
    // therefore lands inside the step, and `run()` must still consume it.
    let inner = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let device = Arc::new(SlowSend {
        inner: inner.clone(),
        delay: Duration::from_millis(20),
        estop: None,
    });
    let program: ProgramFn = Arc::new(|ctx: &mut ProgramCtx| {
        let _ = ctx.act(Action::Click { x: 10, y: 20 });
        Ok(())
    });
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host(device, registry_with("predict", concurrent(), program), clock);
    settle_scene(&mut host);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(once_program()), NOW)
        .unwrap();

    let (found, at) = run_until(&mut host, WATCHDOG, |events| {
        count(events, EventKind::EffectApplied) >= 1 && count(events, EventKind::RoundFinished) >= 1
    });
    assert!(
        found,
        "the receipt whose wake landed inside the step was never consumed"
    );
    assert!(
        at < BOUND,
        "the loop consumed it within the bound ({at:?})"
    );
    assert_eq!(inner.acts().len(), 1, "the click reached the adapter once");
}

#[test]
fn an_adapter_estop_that_lands_inside_the_step_reaches_the_loop() {
    let _serial = serial();
    // The adapter pushes its emergency stop while the host is inside the step
    // that dispatches the act. The loop must end on the adapter's reason, not
    // on the watchdog's stop handle.
    let inner = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let device = Arc::new(SlowSend {
        inner: inner.clone(),
        delay: Duration::from_millis(20),
        estop: Some("probe".to_owned()),
    });
    let program: ProgramFn = Arc::new(|ctx: &mut ProgramCtx| {
        let _ = ctx.act(Action::Click { x: 10, y: 20 });
        Ok(())
    });
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host(device, registry_with("predict", concurrent(), program), clock);
    settle_scene(&mut host);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(once_program()), NOW)
        .unwrap();

    let (found, at) = run_until(&mut host, WATCHDOG, |events| {
        events.iter().any(|event| {
            event.kind == EventKind::Estop && event.data["reason"] == serde_json::json!("probe")
        })
    });
    assert!(
        found,
        "the adapter estop never reached the loop: {:?}",
        host.estop_reason()
    );
    assert!(at < BOUND, "within the bound ({at:?})");
    assert_eq!(host.estop_reason(), Some("probe"));
    assert_eq!(inner.estops(), vec!["probe".to_owned()]);
}

// ---- N2: a Grace round that is due and can start ---------------------------

#[test]
fn a_silent_instance_starts_its_grace_round_in_run() {
    let _serial = serial();
    // The contract default `renew_mode = explicit`: a round that ends silently
    // leaves the instance waiting for a Grace round, with no timer of its own.
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let program: ProgramFn = Arc::new(|_ctx: &mut ProgramCtx| Ok(()));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host(device, registry_with("predict", concurrent(), program), clock);
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(explicit_periodic(1_000)),
        NOW,
    )
    .unwrap();

    let (found, at) = run_until(&mut host, WATCHDOG, |events| {
        count(events, EventKind::RoundStarted) >= 2
    });
    assert!(
        found,
        "the Grace round never started: RoundStarted stayed at {}",
        count(&host.bus().snapshot(0), EventKind::RoundStarted)
    );
    assert!(at < BOUND, "within the bound ({at:?})");
}

#[test]
fn a_silent_instance_leaves_no_startable_grace_round_behind_a_step() {
    let _serial = serial();
    // Stepped by hand: once the step that ended the silent round has returned,
    // the Grace round has either started in that step or has a deadline.
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let program: ProgramFn = Arc::new(|_ctx: &mut ProgramCtx| Ok(()));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host(device, registry_with("predict", concurrent(), program), clock.clone());
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(explicit_periodic(1_000)),
        NOW,
    )
    .unwrap();

    let finished_deadline = Instant::now() + WAIT_LIMIT;
    let mut finished = false;
    while !finished {
        let now = clock.advance(1_000);
        host.step(now);
        finished = count(&host.bus().snapshot(0), EventKind::RoundFinished) >= 1;
        if !finished {
            assert!(
                Instant::now() < finished_deadline,
                "the first round did not end within the {}s bounded real wait; events={:?}",
                WAIT_LIMIT.as_secs(),
                host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert!(finished, "the first round ended");
    let started = count(&host.bus().snapshot(0), EventKind::RoundStarted);
    // The step that ended the silent round must start the Grace round it left
    // behind. A later attempt may not be parked behind a quota slot either:
    // the only deadline that may stand in for the start is an immediate one.
    let offered = host
        .next_wake_us()
        .is_some_and(|at| at <= host.now() + 10 * MS);
    assert!(
        started >= 2 || offered,
        "the Grace round is due and can start, yet the step that ended the silent round did not start it and no immediate deadline is offered (next wake {:?}, now {})",
        host.next_wake_us(),
        host.now()
    );
}

// ---- the window between the deadline and the block -------------------------

/// A clock whose second read of a pass — the one `run()` takes after it
/// computed its deadline, before it blocks — pushes an adapter emergency stop
/// and wakes the loop.
struct LateWakeClock {
    inner: ManualClock,
    handle: Arc<OnceLock<StopHandle>>,
    device: Arc<RecordingDevice>,
    armed: AtomicBool,
    reads: AtomicU64,
}

impl Clock for LateWakeClock {
    fn now_us(&self) -> u64 {
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if read.is_multiple_of(2) && self.armed.swap(false, Ordering::SeqCst) {
            self.device.push(DeviceMessage::Estop {
                reason: "late wake".to_owned(),
            });
            if let Some(handle) = self.handle.get() {
                handle.wake();
            }
        }
        self.inner.now_us()
    }
}

#[test]
fn a_wake_after_the_deadline_and_before_the_block_is_not_lost() {
    let _serial = serial();
    let inner = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let handle = Arc::new(OnceLock::new());
    let clock = Arc::new(LateWakeClock {
        inner: ManualClock::new(NOW),
        handle: handle.clone(),
        device: inner.clone(),
        armed: AtomicBool::new(true),
        reads: AtomicU64::new(0),
    });
    let mut host = loop_host_with(
        inner.clone(),
        ProgramRegistry::new(),
        clock,
        None,
        |config| config.clock.idle_wake_us = 60_000_000,
    );
    handle.set(host.stop_handle()).ok();

    let (found, at) = run_until(&mut host, WATCHDOG, |events| {
        events.iter().any(|event| {
            event.kind == EventKind::Estop && event.data["reason"] == serde_json::json!("late wake")
        })
    });
    assert!(
        found,
        "the wake that landed between the deadline and the block was lost: {:?}",
        host.estop_reason()
    );
    assert!(at < BOUND, "within the bound ({at:?})");
    assert_eq!(host.estop_reason(), Some("late wake"));
}

// ---- concurrent windows: 500 wakes each, none lost -------------------------

/// Test-only clock for `Host::run`. A pass count is a *real new pass*: the
/// host thread read the clock and then actually entered `Host::step`, proven
/// by `PassProbeRunner::poll` being called by `Host::drive` on the host thread
/// during that step. The optional second clock read (only when
/// `next_wake_us` offers a deadline) is never counted as another pass.
/// `seen` therefore does not depend on read parity or on how many optional
/// reads a pass happens to make.
///
/// `before_block` runs on the post-step read, immediately before the host
/// computes its remaining time and enters its wait. The waker uses that
/// handshake to reach the wait boundary before issuing its explicit wake.
struct LoopClock {
    now: AtomicU64,
    handle: Arc<OnceLock<StopHandle>>,
    /// Total `now_us` calls (including optional post-step reads), diagnostic only.
    reads: AtomicU64,
    /// Host-thread `Host::step` entries proven by the runner probe's poll.
    passes: AtomicU64,
    /// Highest stop generation observed at the clock read of such a pass.
    seen: AtomicU64,
    last_read: AtomicU64,
    stepped_read: AtomicU64,
    last_read_generation: AtomicU64,
    host_thread: OnceLock<std::thread::ThreadId>,
    before_block: Option<Box<dyn Fn() + Send + Sync>>,
}

impl LoopClock {
    fn new(now_us: u64, before_block: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            now: AtomicU64::new(now_us),
            handle: Arc::new(OnceLock::new()),
            reads: AtomicU64::new(0),
            passes: AtomicU64::new(0),
            seen: AtomicU64::new(0),
            last_read: AtomicU64::new(0),
            stepped_read: AtomicU64::new(0),
            last_read_generation: AtomicU64::new(0),
            host_thread: OnceLock::new(),
            before_block,
        })
    }

    fn passes(&self) -> u64 {
        self.passes.load(Ordering::SeqCst)
    }

    fn seen(&self) -> u64 {
        self.seen.load(Ordering::SeqCst)
    }

    /// Called by `PassProbeRunner::poll` on the host thread. Only the first
    /// runner poll after a new pass-start clock read counts that pass and
    /// publishes the generation that read observed. Calls from other threads
    /// and repeated runner polls in the same step are ignored.
    fn step_polled(&self) {
        if self.host_thread.get().is_none_or(|host| *host != std::thread::current().id()) {
            return;
        }
        let read = self.last_read.load(Ordering::SeqCst);
        if read == 0 || self.stepped_read.load(Ordering::SeqCst) == read {
            return;
        }
        self.stepped_read.store(read, Ordering::SeqCst);
        let generation = self.last_read_generation.load(Ordering::SeqCst);
        self.seen.fetch_max(generation, Ordering::SeqCst);
        self.passes.fetch_add(1, Ordering::SeqCst);
    }
}

impl Clock for LoopClock {
    fn now_us(&self) -> u64 {
        let previous_read = self.last_read.load(Ordering::SeqCst);
        let post_step = previous_read != 0
            && self.stepped_read.load(Ordering::SeqCst) == previous_read;
        let generation = self.handle.get().map_or(0, |handle| handle.generation());
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        self.last_read_generation.store(generation, Ordering::SeqCst);
        self.last_read.store(read, Ordering::SeqCst);
        let _ = self
            .host_thread
            .get_or_init(|| std::thread::current().id());
        if post_step
            && let Some(hook) = &self.before_block
        {
            hook();
        }
        self.now.load(Ordering::SeqCst)
    }
}

/// The host thread announces a window and waits until the waker thread has
/// woken the loop inside it.
struct Handshake {
    inside: Mutex<Sender<()>>,
    woken: Mutex<Receiver<()>>,
}

impl Handshake {
    fn new() -> (Arc<Self>, Receiver<()>, Sender<()>) {
        let (inside, inside_rx) = channel();
        let (woken_tx, woken) = channel();
        (
            Arc::new(Self {
                inside: Mutex::new(inside),
                woken: Mutex::new(woken),
            }),
            inside_rx,
            woken_tx,
        )
    }

    fn enter(&self) {
        let _ = self.inside.lock().unwrap().send(());
        let _ = self
            .woken
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
    }
}

/// A device that lets the waker thread wake the loop while the host is inside
/// the step that dispatches an act.
struct HandshakeSend {
    inner: Arc<RecordingDevice>,
    handshake: Arc<Handshake>,
}

impl Device for HandshakeSend {
    fn send(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        if matches!(request, DeviceRequest::Act(_)) {
            self.handshake.enter();
        }
        self.inner.send(request, now_us)
    }

    fn poll(&self) -> Vec<DeviceMessage> {
        self.inner.poll()
    }

    fn cancel(&self, tickets: &[Ticket]) {
        self.inner.cancel(tickets)
    }

    fn estop(&self, reason: &str) {
        self.inner.estop(reason)
    }

    fn caps(&self) -> Caps {
        self.inner.caps()
    }
}

/// A no-op public `ProgramRunner`: `Host::drive` polls every registered
/// runner on the host thread at the end of a real `Host::step`. This runner
/// has no programs, no deadlines, and does nothing except tell the clock that
/// the step belonging to the latest clock read actually ran. It is test-only
/// instrumentation, not a production hook.
struct PassProbeRunner {
    clock: Arc<LoopClock>,
}

impl ProgramRunner for PassProbeRunner {
    fn programs(&self) -> Vec<u64> {
        Vec::new()
    }

    fn poll(&mut self, _host: &mut Host, _now: u64) {
        self.clock.step_polled();
    }

    fn cancel_all(&mut self, _host: &mut Host, _reason: &str) {}

    fn busy(&self) -> bool {
        false
    }

    fn shutdown(&mut self, _host: &mut Host) {}
}

/// Wakes the loop once per announced window and returns how many wakes the
/// loop never answered with a new pass. Stops the loop when it is done.
fn waker(
    handle: StopHandle,
    clock: Arc<LoopClock>,
    inside: Receiver<()>,
    woken: Sender<()>,
    rounds: usize,
    settle: impl Fn() -> bool + Send + 'static,
) -> std::thread::JoinHandle<usize> {
    std::thread::spawn(move || {
        let mut lost = 0;
        for _ in 0..rounds {
            if inside.recv_timeout(PATIENCE).is_err() {
                // The loop stopped opening windows: it never came back for the
                // wake it was given.
                lost += 1;
                break;
            }
            handle.wake();
            let generation = handle.generation();
            let _ = woken.send(());
            // The loop has to start a pass at or after this wake. A wake it
            // swallowed is never answered; a slow machine is not a lost wake,
            // so the wait is long.
            let deadline = Instant::now() + PATIENCE;
            while clock.seen() < generation {
                if Instant::now() > deadline {
                    lost += 1;
                    break;
                }
                std::thread::sleep(Duration::from_micros(100));
            }
        }
        let settle_by = Instant::now() + PATIENCE;
        while !settle() && Instant::now() < settle_by {
            std::thread::sleep(Duration::from_millis(1));
        }
        handle.stop();
        lost
    })
}

#[test]
fn no_wake_inside_the_step_is_lost_in_five_hundred_passes() {
    let _serial = serial();
    const ROUNDS: usize = 500;
    let inner = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let (handshake, inside, woken) = Handshake::new();
    let clock = LoopClock::new(NOW, None);
    let handshake_send = Arc::new(HandshakeSend {
        inner: inner.clone(),
        handshake,
    });
    let device = handshake_send as Arc<dyn Device>;
    let program: ProgramFn = Arc::new(|ctx: &mut ProgramCtx| {
        for _ in 0..ROUNDS {
            let _ = ctx.act(Action::Click { x: 10, y: 20 });
        }
        Ok(())
    });
    let mut host = loop_host_probed(
        device,
        registry_with("predict", concurrent(), program),
        clock.clone(),
        None,
        |config| {
            config.device.wake_poll_us = 500;
            config.device.idle_poll_us = 1_000;
            // The program waits long for each receipt, so that it never runs
            // ahead of the loop and opens two windows in one pass.
            config.programs.call_timeout_ms = 60_000;
        },
    );
    clock.handle.set(host.stop_handle()).ok();
    settle_scene(&mut host);
    // This probe deliberately submits all 500 clicks from one invocation.
    // A refused click would never enter the wake handshake.
    let mut trigger = once_program();
    trigger.output.max_actions = ROUNDS.try_into().unwrap();
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .unwrap();
    let bus = host.bus().clone();
    let waker = waker(
        host.stop_handle(),
        clock.clone(),
        inside,
        woken,
        ROUNDS,
        move || count(&bus.snapshot(0), EventKind::EffectApplied) >= ROUNDS,
    );
    host.run();
    let lost = waker.join().unwrap();
    let applied = count(&host.bus().snapshot(0), EventKind::EffectApplied);
    assert_eq!(lost, 0, "every wake inside a step was answered by a new pass");
    assert!(
        clock.passes() >= ROUNDS as u64,
        "the loop ran a pass per wake: {}",
        clock.passes()
    );
    assert_eq!(
        applied,
        ROUNDS,
        "every receipt was consumed: acts {}, bridge {:?}, queued {}, dispatched {}, rejected {}, uncertain {}, aborted {}",
        inner.acts().len(),
        host.bridge().stats(),
        count(&host.bus().snapshot(0), EventKind::EffectQueued),
        count(&host.bus().snapshot(0), EventKind::EffectDispatched),
        count(&host.bus().snapshot(0), EventKind::EffectRejected),
        count(&host.bus().snapshot(0), EventKind::EffectUncertain),
        count(&host.bus().snapshot(0), EventKind::RoundAborted),
    );
}

#[test]
fn no_wake_after_the_deadline_is_lost_in_five_hundred_passes() {
    let _serial = serial();
    const ROUNDS: usize = 500;
    let (handshake, inside, woken) = Handshake::new();
    let hook: Box<dyn Fn() + Send + Sync> = Box::new(move || handshake.enter());
    let clock = LoopClock::new(NOW, Some(hook));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut host = loop_host_probed(device, ProgramRegistry::new(), clock.clone(), None, |config| {
        config.clock.idle_wake_us = 60_000_000;
    });
    clock.handle.set(host.stop_handle()).ok();
    let waker = waker(host.stop_handle(), clock.clone(), inside, woken, ROUNDS, || true);
    host.run();
    let lost = waker.join().unwrap();
    assert_eq!(lost, 0, "every wake before the block was answered by a new pass");
    assert!(
        clock.passes() >= ROUNDS as u64,
        "the loop ran a pass per wake: {}",
        clock.passes()
    );
}

// ---- the other producers that wake the loop --------------------------------

#[test]
fn a_program_message_wakes_a_waiting_loop_and_is_served() {
    let _serial = serial();
    let answered = Arc::new(AtomicBool::new(false));
    let served = answered.clone();
    let program: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        // The loop is asleep by now: this message has to wake it.
        std::thread::sleep(Duration::from_millis(30));
        let reply = ctx.signal("ping", serde_json::json!({}));
        served.store(reply.is_ok(), Ordering::SeqCst);
        Ok(())
    });
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host(device, registry_with("predict", concurrent(), program), clock);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(once_program()), NOW)
        .unwrap();

    let (found, at) = run_until(&mut host, WATCHDOG, |events| {
        count(events, EventKind::RoundFinished) >= 1
    });
    assert!(found, "the program message never reached the loop");
    assert!(at < BOUND, "within the bound ({at:?})");
    assert!(answered.load(Ordering::SeqCst), "the host served the signal");
}

#[test]
fn an_explicit_wake_makes_the_loop_step() {
    let _serial = serial();
    // What a transport event or a panel callback does: wake the host's own
    // handle from another thread. A long (60 s) idle deadline puts the loop
    // at the post-step wait boundary, where the hook hands off to the waker;
    // the explicit wake, not that far deadline, is what must produce the next
    // real Host::step within BOUND. The earlier
    // `an_explicit_wake_reaches_a_waiting_loop` keeps the no-deadline wait
    // path covered. No wall-clock sleep guesses when the host is waiting.
    let (at_wait_tx, at_wait_rx) = channel::<()>();
    let hook: Box<dyn Fn() + Send + Sync> = Box::new(move || {
        let _ = at_wait_tx.send(());
    });
    let clock = LoopClock::new(NOW, Some(hook));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut host = loop_host_probed(device, ProgramRegistry::new(), clock.clone(), None, |config| {
        config.clock.idle_wake_us = 60_000_000;
    });
    clock.handle.set(host.stop_handle()).ok();
    let handle = host.stop_handle();
    let observed = clock.clone();
    let thread = std::thread::spawn(move || {
        if at_wait_rx.recv_timeout(BOUND).is_err() {
            handle.stop();
            return false;
        }
        // The host thread has finished its step and reached the post-step
        // clock read immediately before computing remaining time/waiting.
        let before = observed.passes();
        handle.wake();
        let generation = handle.generation();
        let deadline = Instant::now() + BOUND;
        while (observed.seen() < generation || observed.passes() <= before)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        // `passes` is incremented only by a real host-thread ProgramRunner
        // poll (one per Host::step), and `seen` only with the generation
        // captured at that pass-start clock read.
        let stepped = observed.seen() >= generation && observed.passes() > before;
        handle.stop();
        stepped
    });
    host.run();
    assert!(thread.join().unwrap(), "the wake made the loop step within the bound");
}

#[test]
fn the_stop_handle_ends_the_loop_and_stops_the_host() {
    let _serial = serial();
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host(device.clone(), ProgramRegistry::new(), clock);
    let handle = host.stop_handle();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        handle.stop();
    });
    let started = Instant::now();
    host.run();
    let elapsed = started.elapsed();
    thread.join().unwrap();
    assert!(elapsed < BOUND, "the loop ended at once ({elapsed:?})");
    assert!(host.is_estopped(), "the stop handle is an emergency stop");
    assert_eq!(host.estop_reason(), Some("stop handle"));
    assert_eq!(device.estops(), vec!["stop handle".to_owned()]);
}

// ---- no spin: every blocked state offers no deadline that has passed -------

/// Drives `next_wake_us` + `step` the way `run` does, for one second of host
/// time. Every offered deadline must be in the future and the loop must stay
/// bounded. Returns `(passes, idle waits)`.
fn spin_check(host: &mut Host, clock: &ManualClock) -> (u64, u64) {
    let end = clock.now() + 1_000_000;
    let mut passes = 0u64;
    let mut idle = 0u64;
    while clock.now() < end {
        let now = clock.now();
        host.step(now);
        passes += 1;
        match host.next_wake_us() {
            Some(at) => {
                assert!(
                    at > now,
                    "a deadline that has passed was offered: {at} <= {now}"
                );
                clock.set(at);
            }
            None => {
                // A real loop blocks here until something wakes it.
                idle += 1;
                clock.advance(1_000);
            }
        }
        assert!(passes < 100_000, "the loop spun: {passes} passes");
    }
    (passes, idle)
}

struct Blocked {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
}

fn blocked(programs: ProgramRegistry, tweak: impl FnOnce(&mut HostConfig)) -> Blocked {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let host = loop_host_with(device.clone(), programs, clock.clone(), None, tweak);
    Blocked {
        host,
        device,
        clock,
    }
}

fn deliver_frames(host: &mut Host) {
    host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW + 1,
    );
}

#[test]
fn no_blocked_state_offers_a_deadline_that_has_passed() {
    let _serial = serial();
    // 1. A freshness deadline that has passed while a long round is in flight.
    let mut state = blocked(
        registry_with("predict", concurrent(), gated(Arc::new(AtomicBool::new(false)))),
        |_| {},
    );
    let mut config = external_program("frames");
    config.validity.max_age_ms = Some(20);
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = None;
    state
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    deliver_frames(&mut state.host);
    let (_, idle) = spin_check(&mut state.host, &state.clock);
    assert!(idle > 0, "an in-flight round with a spent freshness budget waits for a wake");

    // 2. A program call deadline that has passed.
    let mut state = blocked(
        registry_with("predict", concurrent(), gated(Arc::new(AtomicBool::new(false)))),
        |config| config.programs.call_timeout_ms = 50,
    );
    let mut config = external_program("frames");
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = None;
    state
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    deliver_frames(&mut state.host);
    let (_, idle) = spin_check(&mut state.host, &state.clock);
    assert!(idle > 0, "a timed-out program that has not returned waits for a wake");

    // 3. An expired instance that still has a round in flight.
    let mut state = blocked(
        registry_with("predict", concurrent(), gated(Arc::new(AtomicBool::new(false)))),
        |_| {},
    );
    let mut config = external_program("frames");
    config.limits.expires_at_us = Some(NOW + 10 * MS);
    state
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    deliver_frames(&mut state.host);
    let (_, idle) = spin_check(&mut state.host, &state.clock);
    assert!(idle > 0, "an expired instance with a round in flight waits for a wake");

    // 4. A Grace round the scheduler refuses: the instance has no round left.
    let mut state = blocked(
        registry_with("predict", concurrent(), Arc::new(|_ctx: &mut ProgramCtx| Ok(()))),
        |_| {},
    );
    let mut config = explicit_periodic(1_000);
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = None;
    state
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let (passes, idle) = spin_check(&mut state.host, &state.clock);
    assert_eq!(
        count(&state.host.bus().snapshot(0), EventKind::RoundStarted),
        1
    );
    assert!(idle > 0, "nothing is offered for a Grace round the scheduler refuses");
    assert!(passes <= 1_001, "the loop stays bounded: {passes}");

    // 5. A due timer behind the in-flight ceiling of its instance.
    let mut state = blocked(
        registry_with("predict", concurrent(), gated(Arc::new(AtomicBool::new(false)))),
        |_| {},
    );
    let mut config = explicit_periodic(1_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.schedule.max_inflight = Some(1);
    state
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    let (passes, _) = spin_check(&mut state.host, &state.clock);
    assert_eq!(
        count(&state.host.bus().snapshot(0), EventKind::RoundStarted),
        1
    );
    assert!(passes <= 3, "the next slot is offered, not the one that was skipped: {passes}");

    // 6. A device receipt that has not arrived.
    let gate = Arc::new(AtomicBool::new(false));
    let held = gate.clone();
    let program: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let _ = ctx.submit(Action::Click { x: 10, y: 20 });
        while !held.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    });
    let mut state = blocked(registry_with("predict", concurrent(), program), |_| {});
    settle_scene(&mut state.host);
    state.device.hold_acts(true);
    let mut config = external_program("frames");
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = None;
    state
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    deliver_frames(&mut state.host);
    // The program thread submits the act; the host dispatches it on a step.
    let act_deadline = Instant::now() + WAIT_LIMIT;
    let act_now = state.clock.now();
    while state.device.held() != 1 {
        assert!(
            Instant::now() < act_deadline,
            "the program's act did not reach the held device within the {}s bounded real wait; held={} busy={} events={:?}",
            WAIT_LIMIT.as_secs(),
            state.device.held(),
            state.host.programs_busy(),
            state.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        state.host.step(act_now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(state.device.held(), 1, "the act is in flight at the device");
    let (_, idle) = spin_check(&mut state.host, &state.clock);
    assert!(idle > 0, "a receipt that has not arrived waits for the pump's wake");
    gate.store(true, Ordering::SeqCst);
}

// ---- N4: the retry deadline grows with the attempts ------------------------

#[test]
fn a_full_lane_retries_with_a_growing_backoff() {
    let _serial = serial();
    let gate = Arc::new(AtomicBool::new(false));
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 1.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    };
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(17, limits).entry(EntrySpec {
        name: "predict".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(gated(gate.clone())),
    }));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host_with(device, registry, clock, None, |config| {
        config.programs.retry_us = 1_000;
    });
    let mut config = external_program("frames");
    config.schedule.max_inflight = Some(4);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), NOW)
        .unwrap();
    // One invocation runs, one waits in the lane, the third is handed back.
    for _ in 0..3 {
        host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW,
        );
    }
    assert_eq!(count(&host.bus().snapshot(0), EventKind::RoundStarted), 3);

    let mut delays = Vec::new();
    for _ in 0..8 {
        let at = host
            .next_wake_us()
            .expect("a handed-back invocation has a retry deadline");
        assert!(at > host.now(), "the retry deadline is in the future");
        delays.push(at - host.now());
        // Half-way there the invocation is not retried yet.
        let half = host.now() + (at - host.now()) / 2;
        host.step(half);
        assert_eq!(host.next_wake_us(), Some(at), "the deadline does not move");
        host.step(at);
    }
    assert_eq!(
        delays,
        vec![1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000]
    );
    assert!(
        host.bus().snapshot(0).iter().any(|event| {
            event.kind == EventKind::RoundAborted
                && event.data["reason"] == serde_json::json!("the program lane stayed full")
        }),
        "the eighth attempt fails the round explicitly"
    );
    gate.store(true, Ordering::SeqCst);
}

// ---- N5: a due round the admission refused ---------------------------------

#[test]
fn an_admission_refused_round_is_retried_after_the_penalty() {
    let _serial = serial();
    // One model round per minute: the second one-shot instance is refused by
    // admission and stays due. The host must offer the instant admission can
    // admit it again, not sleep until something else wakes it.
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host_with(
        device,
        ProgramRegistry::new(),
        clock.clone(),
        Some(Arc::new(ScriptedTransport::new(Vec::new()))),
        |config| {
            config.concurrency.admission = Some(AdmissionConfig {
                base_rpm: 1,
                hard_rpm: 1,
                voice_rpm: 0,
                concurrency: 1,
                voice_slots: 0,
            });
        },
    );
    let _first = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(once_model()), NOW)
        .unwrap();
    let second = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(once_model()), NOW)
        .unwrap();

    host.step(NOW);
    // The first One-shot starts and its scripted transport fails at once, so
    // the slot is released in this very step. The released slot re-offers the
    // waiting second One-shot, which is refused again -- now for the spent
    // RPM -- so one round was charged and the same handle was refused twice.
    let waits: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::AdmissionWait)
        .collect();
    assert_eq!(waits.len(), 2, "both refusals are reported: {waits:?}");
    assert!(waits.iter().all(|event| event.trigger == Some(second)));
    assert!(waits.iter().all(|event| event.at_us == NOW));
    assert_eq!(waits[0].data["reason"], serde_json::json!("concurrency limit reached"));
    assert_eq!(waits[1].data["reason"], serde_json::json!("per-minute quota spent"));
    assert_eq!(
        host.kernel().admission_charges(),
        (1, 2),
        "one charged; refused for the slot, then for the RPM after the release"
    );
    assert_eq!(host.model_counters().0, 1);
    assert_eq!(
        host.next_wake_us(),
        Some(NOW + 60_000_000),
        "the release did not move the RPM penalty earlier: it is the instant the per-minute pool refunds a slot"
    );

    let at = host.next_wake_us().expect("the refused round still has its penalty");
    assert_eq!(at, NOW + 60_000_000, "the penalty did not move");
    host.step(at);
    assert_eq!(
        host.model_counters().0,
        2,
        "the refused round started after the penalty"
    );
    assert_eq!(
        host.kernel().admission_charges(),
        (2, 2),
        "the second round is charged once at the refund; no refusal is repeated"
    );
    let starts: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundStarted)
        .collect();
    assert!(
        starts
            .iter()
            .any(|event| event.trigger == Some(second) && event.at_us == at),
        "the second Trigger starts at the refund: {:?}",
        starts
            .iter()
            .map(|event| (event.at_us, event.trigger))
            .collect::<Vec<_>>()
    );
}

// ---- nothing sleeps for ever: every kind of round reaches an end -----------

#[test]
fn a_program_round_and_a_model_round_end_without_outside_input() {
    let _serial = serial();
    let program: ProgramFn = Arc::new(|_ctx: &mut ProgramCtx| Ok(()));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut host = loop_host_with(
        device,
        registry_with("predict", concurrent(), program),
        clock,
        Some(Arc::new(ScriptedTransport::new(Vec::new()))),
        |_| {},
    );
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(once_program()), NOW)
        .unwrap();
    host.register(1, Ring::Reactor, Rights::ALL, Arc::new(once_model()), NOW)
        .unwrap();

    let (found, at) = run_until(&mut host, WATCHDOG, |events| {
        count(events, EventKind::RoundFinished) >= 1 && count(events, EventKind::RoundAborted) >= 1
    });
    assert!(found, "a round never reached its end");
    assert!(at < BOUND, "within the bound ({at:?})");
    let events = host.bus().snapshot(0);
    assert!(
        events.iter().any(|event| {
            event.kind == EventKind::RoundAborted
                && event.data["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.contains("NoObservation"))
        }),
        "the model round ended with its reason: the unified host assembles a \
         real model round, and one without any observation is refused before a \
         request is sent"
    );
}

// ---- device.act_ttl_ms: the adapter ceiling and the round validity cap ------

#[test]
fn device_act_ttl_ceiling_is_parsed_or_null_from_config() {
    // docs/CONFIG.md: device.act_ttl_ms is a nullable uint that defaults to
    // null ("the device decides"). The field was documented and registered
    // but no test pinned either the default or the JSON forms.
    assert_eq!(HostConfig::default().device.act_ttl_ms, None);
    let configured =
        HostConfig::from_json_str(r#"{"device":{"url":"page.html","act_ttl_ms":250}}"#)
            .expect("a device act_ttl_ms ceiling parses");
    assert_eq!(configured.device.act_ttl_ms, Some(250));
    let cleared = HostConfig::from_json_str(r#"{"device":{"url":"page.html","act_ttl_ms":null}}"#)
        .expect("an explicit null act_ttl_ms parses");
    assert_eq!(cleared.device.act_ttl_ms, None);
}

#[test]
fn act_ttl_carries_the_device_ceiling_capped_by_round_validity() {
    let _serial = serial();
    // The bridge hands the adapter the earlier of the round's remaining
    // validity deadline and the host-wide device.act_ttl_ms ceiling, or None
    // when neither applies (docs/CONFIG.md device.act_ttl_ms).
    let cases: [(Option<u64>, Option<u64>, Option<u64>); 4] = [
        (None, None, None),
        (None, Some(40), Some(40)),
        (Some(250), None, Some(250)),
        (Some(250), Some(40), Some(40)),
    ];
    for (ceiling_ms, max_age_ms, expected) in cases {
        let label = format!("ceiling={ceiling_ms:?} max_age={max_age_ms:?}");
        let inner = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let program: ProgramFn = Arc::new(|ctx: &mut ProgramCtx| {
            let _ = ctx.act(Action::Click { x: 10, y: 20 });
            Ok(())
        });
        let clock = Arc::new(ManualClock::new(NOW));
        let mut host = loop_host_with(
            inner.clone(),
            registry_with("predict", concurrent(), program),
            clock,
            None,
            |config| config.device.act_ttl_ms = ceiling_ms,
        );
        settle_scene(&mut host);
        let mut trigger = once_program();
        trigger.validity.max_age_ms = max_age_ms;
        host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
            .unwrap();

        let (found, at) = run_until(&mut host, WATCHDOG, |events| {
            count(events, EventKind::EffectApplied) >= 1
                && count(events, EventKind::RoundFinished) >= 1
        });
        assert!(found, "{label}: the click was never applied");
        assert!(at < BOUND, "{label}: within the bound ({at:?})");
        let acts = inner.acts();
        assert_eq!(acts.len(), 1, "{label}: one act reached the adapter");
        assert_eq!(
            acts[0].ttl_ms, expected,
            "{label}: the adapter sees the capped act ttl_ms"
        );
    }
}
