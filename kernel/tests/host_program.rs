//! T04 phase 2: program rounds.
//!
//! Every case runs the real scheduler, the real kernel lanes and the real
//! device bridge with in-process trusted programs on their own threads. No
//! browser, no network, no model.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            ExternalSpec, Policy as QueuePolicy, ProgramRef, RenewMode, SignalSpec, SourceKind,
            TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    obs::EventKind,
    programs::{Limits, Policy},
    tools::Action,
    triggers::{Event, RegisterError, TargetError},
};
use serde_json::json;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

const NOW: u64 = 1_000_000;
const MS: u64 = 1_000;
/// Real-time ceiling for a test waiting on a worker, pump, or device thread.
/// Simulated time is separate: a loaded machine may delay a thread far past
/// a few hundred host steps, so completion conditions are bounded by wall
/// time with an explicit failure instead of a fixed iteration count.
const WAIT_LIMIT: Duration = Duration::from_secs(20);

fn wait_condition(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_LIMIT;
    loop {
        if ready() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what} did not become true within the {}s bounded real wait",
            WAIT_LIMIT.as_secs()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    program: &'static str,
    function: &'static str,
    event: u64,
    source: Handle,
}

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    output: Arc<RecordingOutput>,
    clock: Arc<ManualClock>,
    log: Arc<Mutex<Vec<Entry>>>,
    gate: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
}

fn limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

impl World {
    fn new() -> Self {
        Self::build(Vec::new(), |_| {})
    }

    /// The same world with extra program revisions and a host configuration
    /// the case tunes.
    fn build(extra: Vec<ProgramSpec>, tune: impl FnOnce(&mut HostConfig)) -> Self {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let log = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(AtomicBool::new(true));
        let running = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));

        let predict_log = log.clone();
        let predict_gate = gate.clone();
        let predict_running = running.clone();
        let predict_peak = peak.clone();
        let predict = Arc::new(move |ctx: &mut ProgramCtx| {
            predict_log.lock().unwrap().push(Entry {
                program: "p17",
                function: "predict",
                event: ctx.event(),
                source: ctx.source(),
            });
            let now = predict_running.fetch_add(1, Ordering::SeqCst) + 1;
            predict_peak.fetch_max(now, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !predict_gate.load(Ordering::SeqCst)
                && !ctx.cancelled()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            predict_running.fetch_sub(1, Ordering::SeqCst);
            ctx.reply(json!({"event": ctx.event(), "program": "p17"}));
            Ok(())
        });

        let reset_log = log.clone();
        let reset = Arc::new(move |ctx: &mut ProgramCtx| {
            reset_log.lock().unwrap().push(Entry {
                program: "p17",
                function: "reset",
                event: ctx.event(),
                source: ctx.source(),
            });
            ctx.reply(json!({"reset": true}));
            Ok(())
        });

        let run_log = log.clone();
        let run = Arc::new(move |ctx: &mut ProgramCtx| {
            run_log.lock().unwrap().push(Entry {
                program: "p18",
                function: "run",
                event: ctx.event(),
                source: ctx.source(),
            });
            let mut ticks = 0u64;
            while !ctx.cancelled() && ticks < 10_000 {
                ticks += 1;
                let _ = ctx.act(Action::Display {
                    text: format!("tick {ticks}"),
                });
                if ticks == 1 {
                    let _ = ctx.signal("msg", json!({"from": "p18"}));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });

        let mut registry = ProgramRegistry::new();
        // The same gated body, one round at a time: a lane test that must not
        // depend on how many rounds a concurrent entry lets through.
        let predict_one = predict.clone();
        registry.install(
            ProgramSpec::new(17, limits())
                .entry(EntrySpec {
                    name: "predict".to_owned(),
                    access: Access::Concurrent(2.try_into().unwrap()),
                    default: Policy::Parallel,
                    rights: Rights::ALL,
                    body: Body::Thread(predict),
                })
                .entry(EntrySpec {
                    name: "reset".to_owned(),
                    access: Access::Exclusive,
                    default: Policy::Ordered,
                    // A restricted entry: a Trigger that asks for more than
                    // this cannot bind it.
                    rights: Rights::FIRE | Rights::RUN,
                    body: Body::Thread(reset),
                }),
        );
        registry.install(ProgramSpec::new(18, limits()).entry(EntrySpec {
            name: "run".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(run),
        }));
        registry.install(ProgramSpec::new(21, limits()).entry(EntrySpec {
            name: "predict_one".to_owned(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(predict_one),
        }));
        for spec in extra {
            registry.install(spec);
        }

        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        tune(&mut config);
        let output = Arc::new(RecordingOutput::new());
        let mut deps = HostDeps::new(device.clone());
        deps.output = output.clone();
        deps.programs = registry;
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::new(config, deps);
        // The device pump delivers the first scene reading. Wait for the
        // observed condition on real time rather than a short fixed step count.
        let scene_deadline = Instant::now() + WAIT_LIMIT;
        while !host.scene().observed {
            assert!(
                Instant::now() < scene_deadline,
                "the host did not observe the scene within the {}s bounded real wait",
                WAIT_LIMIT.as_secs()
            );
            host.step(NOW);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        Self {
            host,
            device,
            output,
            clock,
            log,
            gate,
            peak,
        }
    }

    fn register(&mut self, slot: usize, config: TriggerConfig) -> Result<Handle, RegisterError> {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), self.clock.now())
    }

    fn register_with(
        &mut self,
        slot: usize,
        rights: Rights,
        config: TriggerConfig,
    ) -> Result<Handle, RegisterError> {
        self.host
            .register(slot, Ring::Reactor, rights, Arc::new(config), self.clock.now())
    }

    /// Advance the clock and step the host until `until` microseconds passed.
    fn pump_until(&mut self, until: u64) {
        while self.clock.now() < until {
            let now = self.clock.advance(MS);
            self.host.step(now);
        }
    }

    /// Step the host a fixed number of times without moving time much.
    fn pump(&mut self, times: usize) {
        for _ in 0..times {
            let now = self.clock.advance(100);
            self.host.step(now);
        }
    }

    /// Step until `expected` program entries were logged. Program bodies run
    /// on their own threads, so the count is reached asynchronously; bound
    /// the wait by real time and fail explicitly instead of by a step count.
    fn pump_until_entries(&mut self, expected: usize) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while self.entries().len() < expected {
            assert!(
                Instant::now() < deadline,
                "waited {}s bounded real time for {expected} program entries, saw {}",
                WAIT_LIMIT.as_secs(),
                self.entries().len()
            );
            let now = self.clock.advance(100);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Step until an event of `kind` was emitted; same bounded real-time
    /// contract and explicit failure as [`World::pump_until_entries`].
    fn pump_until_event(&mut self, kind: EventKind) {
        let deadline = Instant::now() + WAIT_LIMIT;
        while self.events(kind.clone()).is_empty() {
            assert!(
                Instant::now() < deadline,
                "waited {}s bounded real time for a {kind:?} event",
                WAIT_LIMIT.as_secs()
            );
            let now = self.clock.advance(100);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn entries(&self) -> Vec<Entry> {
        self.log.lock().unwrap().clone()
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
    config.limits.expires_at_us = Some(600_000_000);
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Reserved;
    config
}

fn signal(name: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: name.to_owned(),
    });
    config.limits.expires_at_us = Some(600_000_000);
    config
}

/// A signal source that also answers a handle-addressed call: the kernel only
/// lets a call (arguments, reply, authenticated sender) reach a signal
/// instance whose name is `*` or empty.
fn callable_signal() -> TriggerConfig {
    signal("*")
}

fn external(channel: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.limits.expires_at_us = Some(600_000_000);
    config
}

fn once(at_ms: u64) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Once;
    config.source.at_ms = Some(at_ms);
    config.limits.expires_at_us = Some(600_000_000);
    config
}

fn to_function(mut config: TriggerConfig, id: u64, function: &str) -> TriggerConfig {
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id,
        version: None,
        function: function.to_owned(),
    });
    // A program target draws from the shared pool, never from the model's.
    config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    // An event-driven program Trigger keeps running: a round that ends
    // without a renewal must not schedule a confirmation round.
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

#[test]
fn latest_keeps_only_the_newest_event_and_ordered_keeps_the_order() {
    let mut world = World::new();
    // Predict is gated: nothing returns until the test opens the gate.
    world.gate.store(false, Ordering::SeqCst);
    let mut latest = to_function(external("frames"), 17, "predict");
    latest.target.policy = QueuePolicy::Latest;
    latest.schedule.max_inflight = Some(4);
    // Exactly three fires, so the end state is fixed: the running round and
    // whatever the lane kept.
    latest.limits.max_fires = Some(3);
    let latest = world.register(0, latest).unwrap();
    let mut ordered = to_function(signal("msg"), 17, "predict");
    ordered.target.policy = QueuePolicy::Ordered;
    ordered.schedule.max_inflight = Some(4);
    let ordered = world.register(1, ordered).unwrap();

    // Three events on the Latest lane while the first one is still running.
    for at in 1..=3 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW + at,
        );
    }
    // The first event has to be running before the later ones land: wait for
    // the condition, not for a number of steps.
    world.pump_until_entries(1);
    // Two ordered events on the other lane.
    world.host.deliver(
        Event::Signal {
            name: "msg".to_owned(),
        },
        NOW + 4,
    );
    world.host.deliver(
        Event::Signal {
            name: "msg".to_owned(),
        },
        NOW + 5,
    );
    world.pump_until_entries(2);

    let started = world.entries();
    assert_eq!(started.len(), 2, "one Latest event and one Ordered event run");
    assert_eq!(started[0].source, latest);
    assert_eq!(started[1].source, ordered);

    // Open the gate: the queued events follow in order.
    world.gate.store(true, Ordering::SeqCst);
    world.pump_until_entries(4);
    world.pump(20);
    let entries = world.entries();
    let latest_events: Vec<u64> = entries
        .iter()
        .filter(|entry| entry.source == latest)
        .map(|entry| entry.event)
        .collect();
    let ordered_events: Vec<u64> = entries
        .iter()
        .filter(|entry| entry.source == ordered)
        .map(|entry| entry.event)
        .collect();
    assert_eq!(
        latest_events.len(),
        2,
        "Latest dropped the superseded events: {latest_events:?}"
    );
    // Three events were delivered on that lane; the first one was already
    // running, so the survivor is the newest one, not the middle one.
    assert_eq!(
        latest_events,
        vec![1, 3],
        "the newest event survived: {latest_events:?}"
    );
    assert_eq!(ordered_events.len(), 2, "Ordered kept every event");
    assert!(
        ordered_events.windows(2).all(|w| w[0] < w[1]),
        "ordered events run in order: {ordered_events:?}"
    );
}

#[test]
fn a_periodic_latest_lane_keeps_only_the_newest_slot() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    // 10 Hz on the Latest lane, one round at a time: with a concurrent entry
    // the queued slot may already have started, which is a race, not a
    // property.
    let mut latest = to_function(periodic(1_000, 100), 21, "predict_one");
    latest.target.policy = QueuePolicy::Latest;
    latest.schedule.max_inflight = Some(4);
    world.register(0, latest).unwrap();
    world.pump_until(NOW);
    // The first round has to be running before the later fires land: wait for
    // the condition, not for a number of steps.
    world.pump_until_entries(1);
    world.pump_until(NOW + 100 * MS);
    world.pump_until(NOW + 200 * MS);
    world.pump(4);
    // While the gate is closed, the running round and at most the newest slot
    // may have started: a round that is cancelled makes room for the queued
    // one, so the exact count is a race. What is not a race is the end state.
    assert!(
        world.entries().len() <= 2,
        "the running round and at most the newest slot: {:?}",
        world.entries()
    );
    world.gate.store(true, Ordering::SeqCst);
    world.pump_until_entries(2);
    // Let everything that can still start, start: the trigger is exhausted
    // after three fires, so the count is final.
    world.pump(60);
    let events: Vec<u64> = world.entries().iter().map(|entry| entry.event).collect();
    assert_eq!(events.first().copied(), Some(1), "the first round ran: {events:?}");
    assert_eq!(
        events.last().copied(),
        Some(3),
        "the newest slot is the last fire: {events:?}"
    );
    assert!(
        events.len() <= 3,
        "the lane never kept more than the newest slot: {events:?}"
    );
}

#[test]
fn predict_runs_two_at_a_time_and_never_more() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    let mut parallel = to_function(external("frames"), 17, "predict");
    parallel.target.policy = QueuePolicy::Parallel;
    parallel.schedule.max_inflight = Some(4);
    world.register(0, parallel).unwrap();
    for _ in 0..4 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW,
        );
    }
    world.pump_until_entries(2);
    assert_eq!(world.entries().len(), 2, "the entry allows two at a time");
    assert_eq!(world.peak.load(Ordering::SeqCst), 2);
    world.gate.store(true, Ordering::SeqCst);
    world.pump_until_entries(4);
    assert_eq!(world.entries().len(), 4, "the queued two follow");
    assert_eq!(world.peak.load(Ordering::SeqCst), 2, "never more than two");
}

#[test]
fn reset_is_refused_without_authorization_and_exclusive_with_it() {
    let mut world = World::new();
    // The default rights of an instance ask for more than `reset` grants.
    let refused = world.register_with(
        0,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN,
        to_function(signal("reset"), 17, "reset"),
    );
    assert!(
        matches!(refused, Err(RegisterError::Target(TargetError::EntryRights))),
        "an unauthorized Trigger cannot bind reset: {refused:?}"
    );

    // The host root may bind it with exactly what the entry grants.
    world.gate.store(false, Ordering::SeqCst);
    let mut parallel = to_function(external("frames"), 17, "predict");
    parallel.target.policy = QueuePolicy::Parallel;
    parallel.schedule.max_inflight = Some(4);
    world.register(1, parallel).unwrap();
    let reset = world
        .register_with(2, Rights::FIRE | Rights::RUN, to_function(signal("reset"), 17, "reset"))
        .expect("the host root may bind the restricted entry");

    // Two predicts are in flight; reset queues behind them and the next
    // predict may not overtake it.
    for _ in 0..2 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW,
        );
    }
    world.pump_until_entries(2);
    assert_eq!(world.entries().len(), 2);
    world.host.deliver(
        Event::Signal {
            name: "reset".to_owned(),
        },
        NOW + 10,
    );
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW + 11,
    );
    world.pump(4);
    assert_eq!(world.entries().len(), 2, "reset waits for the in-flight calls");
    world.gate.store(true, Ordering::SeqCst);
    world.pump_until_entries(4);
    let entries = world.entries();
    let order: Vec<&str> = entries.iter().map(|entry| entry.function).collect();
    assert_eq!(
        order,
        vec!["predict", "predict", "reset", "predict"],
        "reset runs before the predict that queued after it: {order:?}"
    );
    assert!(entries.iter().any(|entry| entry.source == reset));
}

#[test]
fn a_once_trigger_keeps_a_long_program_running_and_producing_effects() {
    let mut world = World::new();
    // The signal Trigger the long program wakes must exist first.
    let mut msg = to_function(signal("msg"), 17, "predict");
    msg.target.policy = QueuePolicy::Ordered;
    world.register(1, msg).unwrap();
    let mut config = to_function(once(1_000), 18, "run");
    config.lifecycle.renew_mode = RenewMode::Auto;
    let handle = world.register(0, config).unwrap();
    world.pump_until(NOW + 1_000 * MS);
    world.pump_until_entries(2);
    assert!(
        world.entries().iter().any(|entry| entry.program == "p18"),
        "the long program started"
    );
    assert!(
        !world.output.displayed().is_empty(),
        "the program produced effects"
    );
    assert_eq!(world.host.model_counters(), (0, 0), "no model round, zero RPM");

    // A signal from the program woke the signal Trigger of another instance.
    assert!(
        world.entries().iter().any(|entry| entry.program == "p17"),
        "the program's signal started a round on the signal Trigger"
    );

    // Revoking RUN ends the long program and the host confirms it.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::RUN, |_, _, _| true));
    // Wait on real time at one simulated instant: a loaded worker must not
    // be detached merely because host steps ran faster than it was scheduled.
    let cancel_now = world.clock.now();
    let finish_deadline = Instant::now() + WAIT_LIMIT;
    while !world
        .events(EventKind::ProgramFinished)
        .iter()
        .any(|event| event.data["status"] == json!("cancelled"))
    {
        assert!(
            Instant::now() < finish_deadline,
            "the revoked long program did not report a cancelled finish within the {}s bounded real wait; busy={} events={:?}",
            WAIT_LIMIT.as_secs(),
            world.host.programs_busy(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        world.host.step(cancel_now);
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished: Vec<_> = world
        .events(EventKind::ProgramFinished)
        .into_iter()
        .filter(|event| event.data["status"] == json!("cancelled"))
        .collect();
    assert!(!finished.is_empty(), "the cancelled program is confirmed to have ended");
    assert_eq!(finished[0].data["confirmed"], json!(true));
}

#[test]
fn revoking_one_caller_does_not_stop_the_other() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    let mut a = to_function(external("a"), 17, "predict");
    a.target.policy = QueuePolicy::Parallel;
    a.schedule.max_inflight = Some(2);
    let a = world.register(0, a).unwrap();
    let mut b = to_function(external("b"), 17, "predict");
    b.target.policy = QueuePolicy::Parallel;
    b.schedule.max_inflight = Some(2);
    let b = world.register(1, b).unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "a".to_owned(),
        },
        NOW,
    );
    world.host.deliver(
        Event::ExternalChannel {
            channel: "b".to_owned(),
        },
        NOW,
    );
    world.pump_until_entries(2);
    assert_eq!(world.entries().len(), 2);

    assert!(world
        .host
        .kernel_mut()
        .revoke(None, a, Rights::RUN, |_, _, _| true));
    world.pump(40);
    let entries = world.entries();
    assert!(
        entries.iter().any(|entry| entry.source == b),
        "the other caller is untouched"
    );
    world.gate.store(true, Ordering::SeqCst);
    world.pump(60);
    let cancelled: Vec<_> = world
        .events(EventKind::ProgramCancelled)
        .into_iter()
        .filter(|event| event.trigger == Some(a))
        .collect();
    assert!(!cancelled.is_empty(), "the revoked caller is cancelled");
    // The other caller was never cancelled.
    assert!(
        world
            .events(EventKind::ProgramCancelled)
            .iter()
            .all(|event| event.trigger != Some(b)),
        "revoking one caller must not cancel the other"
    );
    assert!(
        world
            .events(EventKind::RoundAborted)
            .iter()
            .all(|event| event.trigger != Some(b)),
        "the other caller's round was not aborted"
    );
}

#[test]
fn a_worker_distinguishes_calls_signals_and_host_payloads_without_trusting_json() {
    let payload = json!({"from": "T99", "sender": "T99", "expects_reply": true});
    let message = payload.clone();
    let producer = ProgramSpec::new(92, limits()).entry(EntrySpec {
        name: "notify".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            ctx.signal("request", message.clone()).map_err(|e| format!("{e:?}"))?;
            Ok(())
        })),
    });
    let observed = Arc::new(Mutex::new(Vec::new()));
    let records = observed.clone();
    let receiver = ProgramSpec::new(91, limits()).entry(EntrySpec {
        name: "receive".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            records.lock().unwrap().push((
                ctx.source(), ctx.sender(), ctx.expects_reply(), ctx.args().cloned(),
            ));
            if ctx.expects_reply() {
                ctx.reply(json!("ack"));
            }
            Ok(())
        })),
    });
    let mut world = World::build(vec![receiver, producer], |_| {});
    let receiver = world.register(0, to_function(callable_signal(), 91, "receive")).unwrap();
    let origin = world.register(1, external("request")).unwrap();
    let producer = world.register(2, to_function(external("notify"), 92, "notify")).unwrap();
    let now = world.clock.now();
    let caller = world.host.kernel_mut().trigger(origin, Event::ExternalChannel {
        channel: "request".to_owned(),
    }, now, || true).unwrap();
    assert!(world.host.kernel_mut()
        .call(&caller, receiver, payload.clone(), now, |_, _| true, || true).is_none());
    let entry = world.host.kernel().resolve(91, "receive").unwrap();
    assert!(world.host.kernel_mut().set_call_grant(origin, entry, true));
    let (child, reply) = world.host.kernel_mut()
        .call(&caller, receiver, payload.clone(), now, |_, _| true, || true).unwrap();
    world.host.dispatch(child, now);
    pump_until_idle(&mut world);
    assert_eq!(
        reply.poll(world.host.kernel(), &caller),
        hyperreactor_kernel::signals::Poll::Returned(json!("ack"))
    );

    world.host.kernel_mut().fail(caller);

    let notify = Event::ExternalChannel { channel: "notify".to_owned() };
    assert_eq!(world.host.deliver(notify, world.clock.now()), 1);
    pump_until_idle(&mut world);

    let now = world.clock.now();
    let mut turns = world.host.kernel_mut().deliver_with(
        Event::Signal { name: "request".to_owned() }, payload.clone(), now, |_| true,
    ).unwrap();
    assert_eq!(turns.len(), 1);
    world.host.dispatch(turns.pop().unwrap(), now);
    pump_until_idle(&mut world);
    assert_eq!(*observed.lock().unwrap(), [
        (receiver, Some(origin), true, Some(payload.clone())),
        (receiver, Some(producer), false, Some(payload.clone())),
        (receiver, None, false, Some(payload)),
    ]);
}

#[test]
fn a_program_calls_another_entry_and_gets_the_reply() {
    let mut world = World::new();
    let mut msg = to_function(signal("msg"), 17, "predict");
    msg.target.policy = QueuePolicy::Ordered;
    world.register(0, msg).unwrap();

    // The caller is a program that calls `msg` and waits for the reply. The
    // target handle is bound after the host that runs it exists.
    let seen = Arc::new(Mutex::new(None));
    let target_cell = Arc::new(Mutex::new(None));
    let caller_seen = seen.clone();
    let caller_target = target_cell.clone();
    let caller = Arc::new(move |ctx: &mut ProgramCtx| {
        let target = caller_target
            .lock()
            .unwrap()
            .expect("the target is bound before the round starts");
        let value = ctx
            .call_and_wait(target, json!({"ask": 1}))
            .map_err(|e| format!("{e:?}"))?;
        *caller_seen.lock().unwrap() = Some(value);
        Ok(())
    });
    let mut registry = world.host.programs().clone();
    registry.install(ProgramSpec::new(19, limits()).entry(EntrySpec {
        name: "ask".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(caller),
    }));
    // The program table is bound when the host is built, so this case runs in
    // a second host that also carries the caller.
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    let mut msg_config = to_function(callable_signal(), 17, "predict");
    msg_config.target.policy = QueuePolicy::Ordered;
    let target = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(msg_config), NOW)
        .unwrap();
    *target_cell.lock().unwrap() = Some(target);
    let mut caller_config = to_function(external("ask"), 19, "ask");
    caller_config.target.policy = QueuePolicy::Ordered;
    let caller_handle = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(caller_config), NOW)
        .unwrap();
    // The caller needs a grant for the named entry it calls.
    let entry = host.kernel().resolve(17, "predict").unwrap();
    assert!(host.kernel_mut().set_call_grant(caller_handle, entry, true));

    host.deliver(
        Event::ExternalChannel {
            channel: "ask".to_owned(),
        },
        NOW + 1,
    );
    // The caller runs on its own thread and waits for the reply of the entry
    // it calls: wait for the reply itself, not for a number of steps.
    let mut waited = 0;
    while seen.lock().unwrap().is_none() {
        assert!(waited < 5_000, "the caller received no reply in {waited} steps");
        let now = clock.advance(100);
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
        waited += 1;
    }
    let value = seen.lock().unwrap().clone();
    let value = value.expect("the caller received a reply");
    assert_eq!(value["program"], json!("p17"));
    assert!(value["event"].is_number(), "the reply names the event: {value}");
}

#[test]
fn program_call_pins_one_frame_and_relays_only_a_narrower_region() {
    check_frame_chain(false);
}

#[test]
fn revoking_source_view_stops_a_live_delegated_reader() {
    check_frame_chain(true);
}

fn check_frame_chain(revoke: bool) {
    use hyperreactor_kernel::{host::program::ProgramFn, media::frame::StoredFrame, roi::Roi};
    let targets = Arc::new(Mutex::new(Vec::<Handle>::new()));
    let finished = Arc::new(Mutex::new(None));
    let mut registry = ProgramRegistry::new();
    let mut install = |id, body: ProgramFn| {
        registry.install(ProgramSpec::new(id, limits()).entry(EntrySpec {
            name: "run".into(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        }));
    };
    let first = Roi::new(11, 20, 2, 1).unwrap();
    let last = Roi::new(12, 20, 1, 1).unwrap();
    let wide = Roi::new(10, 20, 3, 1).unwrap();
    let ids = targets.clone();
    let done = finished.clone();
    let pinned = Arc::new(AtomicBool::new(false));
    let ready = pinned.clone();
    let changed = Arc::new(AtomicBool::new(false));
    let updated = changed.clone();
    let blocked = Arc::new(AtomicBool::new(false));
    let waiting = blocked.clone();
    let revoked = Arc::new(AtomicBool::new(false));
    let released = revoked.clone();
    let token = Arc::new(Mutex::new(None));
    let shared = token.clone();
    let stopped = finished.clone();
    install(17, Arc::new(move |ctx| {
        let next = ids.lock().unwrap()[1];
        let pin = ctx.pin_frame(Some(first)).ok_or("missing source")?;
        let same = ctx.pin_frame(Some(first)).ok_or("second pin")?;
        if !std::ptr::eq(same.frame(), pin.frame()) { return Err("duplicate crop".into()); }
        *shared.lock().unwrap() = Some(pin.clone());
        ready.store(true, Ordering::SeqCst);
        while !updated.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let newer = ctx.pin_frame(Some(first)).ok_or("new frame")?;
        if newer.frame().sequence != 2 || newer.frame().pixels != [99; 8] {
            return Err("stale crop reused".into());
        }
        let too_wide = ctx.pin_frame(None).ok_or("missing full pin")?;
        if ctx.call_with_frame(next, json!({}), &too_wide).is_ok() {
            return Err("receiver feed bound was ignored".into());
        }
        let ticket = ctx.call_with_frame(next, json!({}), &pin).map_err(|e| format!("{e:?}"))?;
        let answer = ctx.wait_call(ticket).map_err(|e| format!("{e:?}"))?;
        if !revoke { *done.lock().unwrap() = Some(answer); }
        Ok(())
    }));
    use hyperreactor_kernel::roi::RoiPlan;
    let overlap = Roi::new(12, 20, 2, 1).unwrap();
    let plan = Arc::new(RoiPlan::new(&[wide, first, last, overlap]).unwrap());
    let shared_tile = Arc::new(Mutex::new(None));
    let parent_tile = shared_tile.clone();
    let parent_plan = plan.clone();
    let ids = targets.clone();
    install(18, Arc::new(move |ctx| {
        let next = ids.lock().unwrap()[2];
        let tiles = ctx.received_tiles(parent_plan.clone()).ok_or("missing tiles")?;
        if tiles.len() != 2 || tiles[0].pixels != [5,6,7,8] || tiles[1].geometry != last {
            return Err("tile outside authorized frame".into());
        }
        *parent_tile.lock().unwrap() = Some(tiles[1].clone());
        if ctx.received_tiles(Arc::new(RoiPlan::new(&[wide]).unwrap())).is_some() {
            return Err("a wider plan was accepted".into());
        }
        if revoke {
            waiting.store(true, Ordering::SeqCst);
            while !released.load(Ordering::SeqCst) && !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let denied = ctx.received_frame().is_none()
                && ctx.received_tiles(parent_plan.clone()).is_none();
            *stopped.lock().unwrap() = Some(json!(denied));
            return Ok(());
        }
        let frame = ctx.received_frame().ok_or("no delegated frame")?;
        let foreign = token.lock().unwrap().clone().unwrap();
        if ctx.call_with_frame(next, json!({}), &foreign).is_ok() {
            return Err("foreign pin was accepted".into());
        }
        let isolated = frame.geometry == first && frame.pixels == [5,6,7,8,9,10,11,12]
            && frame.sequence == 1 && ctx.latest_frame().is_none()
            && ctx.forward_frame(next, json!({}), Some(wide)).is_err();
        let ticket = ctx.forward_frame(next, json!({}), Some(last)).map_err(|e| format!("{e:?}"))?;
        let result = ctx.wait_call(ticket).map_err(|e| format!("{e:?}"))?;
        let consumed = ctx.received_frame().is_none()
            && ctx.received_tiles(parent_plan.clone()).is_none()
            && ctx.forward_frame(next, json!({}), None).is_err();
        ctx.reply(json!([isolated, consumed, result]));
        Ok(())
    }));
    install(19, Arc::new(move |ctx| {
        let frame = ctx.received_frame().ok_or("missing relay")?;
        let again = ctx.received_frame().ok_or("second read failed")?;
        let tiles = ctx.received_tiles(plan.clone()).ok_or("missing relay tile")?;
        let held = shared_tile.lock().unwrap();
        let isolated = tiles.len() == 1 && Arc::ptr_eq(&frame, &tiles[0])
            && Arc::ptr_eq(&frame, held.as_ref().unwrap()) && Arc::ptr_eq(&frame, &again)
            && frame.geometry == last && frame.pixels == [9,10,11,12]
            && frame.sequence == 1 && ctx.latest_frame().is_none();
        ctx.reply(json!(isolated));
        Ok(())
    }));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com", 1, 1))));
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    let restricted = Rights::FIRE | Rights::RUN | Rights::SIGNAL | Rights::COMMIT
        | Rights::RENEW | Rights::DELEGATE_FRAME;
    for i in 0..3 {
        let source = if i == 0 { external("go") } else { callable_signal() };
        let mut c = to_function(source, 17 + i as u64, "run");
        c.target.policy = QueuePolicy::Ordered;
        if i == 1 {
            use hyperreactor_kernel::contract::config::{FeedSpec, FeedWindow, LatestWindow};
            c.capture.feeds.push(FeedSpec {
                id: 1,
                roi: Some(hyperreactor_kernel::contract::config::Roi { x: 11, y: 20, w: 2, h: 1 }),
                window: FeedWindow {
                    latest: Some(LatestWindow { count: 1, max_age_ms: 1_000 }),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let rights = if i == 0 { Rights::ALL } else { restricted };
        let h = host.register(i, Ring::Reactor, rights, Arc::new(c), NOW).unwrap();
        targets.lock().unwrap().push(h);
    }
    for i in 0..2 {
        let entry = host.kernel().resolve(18 + i as u64, "run").unwrap();
        assert!(host.kernel_mut().set_call_grant(targets.lock().unwrap()[i], entry, true));
    }
    let publish = |host: &Host, sequence| {
        host.frames().publish(Arc::new(StoredFrame {
            id: sequence, width: 3, height: 1, encoded: false, captured_us: NOW, sequence,
            scene: 1, geometry: wide,
            pixels: if sequence == 1 { (1..=12).collect() } else { vec![99; 12] },
        }));
    };
    publish(&host, 1);
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 1), 1);
    let start = Instant::now();
    while finished.lock().unwrap().is_none() && start.elapsed() < Duration::from_secs(4) {
        host.step(clock.advance(100));
        if blocked.load(Ordering::SeqCst) && !revoked.load(Ordering::SeqCst) {
            let source = targets.lock().unwrap()[0];
            assert!(host.kernel_mut().revoke(None, source, Rights::VIEW, |_, _, _| true));
            revoked.store(true, Ordering::SeqCst);
        }
        if pinned.load(Ordering::SeqCst) && !changed.load(Ordering::SeqCst) {
            publish(&host, 2);
            changed.store(true, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    changed.store(true, Ordering::SeqCst);
    revoked.store(true, Ordering::SeqCst);
    let expected = if revoke { json!(true) } else { json!([true,true,true]) };
    assert_eq!(*finished.lock().unwrap(), Some(expected));
}

#[test]
fn a_full_lane_returns_the_invocation_and_the_host_fails_it_explicitly() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    let mut config = to_function(external("frames"), 17, "predict");
    config.target.policy = QueuePolicy::Ordered;
    // The scheduler may start many rounds; the lane itself is bounded by
    // `pending_per_trigger`, so the overflow comes back to the host.
    config.schedule.max_inflight = Some(16);
    let handle = world.register(0, config).unwrap();
    for _ in 0..14 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW,
        );
    }
    world.pump(80);
    let aborted = world
        .events(EventKind::RoundAborted)
        .into_iter()
        .filter(|event| event.trigger == Some(handle))
        .count();
    assert!(aborted > 0, "a refused invocation is failed, never dropped silently");
    world.gate.store(true, Ordering::SeqCst);
    world.pump(60);
}

#[test]
fn a_program_without_a_runner_never_dispatches() {
    let mut world = World::new();
    // Program 23 is not in the registry: the kernel refuses to bind a Trigger
    // to a revision the host cannot run.
    let refused = world.register(0, to_function(external("frames"), 23, "predict"));
    assert!(
        matches!(
            refused,
            Err(RegisterError::Target(TargetError::ProgramNotInstalled(23)))
        ),
        "{refused:?}"
    );
    assert!(world.entries().is_empty());
}

#[test]
fn a_kernel_program_round_runs_through_the_lane_and_reaches_the_device() {
    use hyperreactor_kernel::contract::config::KERNEL_PROGRAM_ID;
    use hyperreactor_kernel::entries::Builtin;
    use hyperreactor_kernel::signals::CallArgs;

    let mut world = World::new();
    // A signal Trigger whose target is the Kernel Program `capture`.
    let mut capture = signal("cap");
    capture.target.kind = TargetKind::Program;
    capture.target.program = Some(ProgramRef {
        id: KERNEL_PROGRAM_ID,
        version: None,
        function: "capture".to_owned(),
    });
    capture.lifecycle.renew_mode = RenewMode::Auto;
    capture.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    let capture_handle = world.register(0, capture).unwrap();
    world.host.deliver(
        Event::Signal {
            name: "cap".to_owned(),
        },
        NOW + 1,
    );
    let capture_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let finished = world
            .events(EventKind::RoundFinished)
            .into_iter()
            .any(|event| event.trigger == Some(capture_handle));
        if finished && world.host.rounds().is_empty() {
            break;
        }
        assert!(
            Instant::now() < capture_deadline,
            "the builtin capture round did not complete within the 20s bounded real wait; busy={} events={:?}",
            world.host.programs_busy(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        let now = world.clock.advance(100);
        world.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    let captures = world
        .device
        .requests()
        .into_iter()
        .filter(|(_, request, _)| {
            matches!(request, hyperreactor_kernel::adapter::DeviceRequest::Capture(_))
        })
        .count();
    assert_eq!(captures, 1, "the builtin capture reached the device");
    assert!(
        !world.events(EventKind::RoundFinished).is_empty(),
        "the Kernel Program round completed"
    );

    // Three more builtins, invoked by a call that carries their arguments.
    let mut caller = TriggerConfig::default();
    caller.source.kind = SourceKind::External;
    caller.source.external = Some(ExternalSpec {
        channel: "caller".to_owned(),
    });
    caller.target.kind = TargetKind::Llm;
    caller.limits.expires_at_us = Some(u64::MAX / 2);
    let caller = world.register(1, caller).unwrap();
    for (slot, (name, builtin, args)) in [
        (2, ("move", Builtin::Move, json!({"x": 10, "y": 20, "restore": false}))),
        (3, ("speak", Builtin::Speak, json!({"text": "hello"}))),
        (4, ("display", Builtin::Display, json!({"text": "on screen"}))),
    ] {
        let mut config = callable_signal();
        config.target.kind = TargetKind::Program;
        config.target.program = Some(ProgramRef {
            id: KERNEL_PROGRAM_ID,
            version: None,
            function: name.to_owned(),
        });
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
        let target = world.register(slot, config).unwrap();
        let turn = world
            .host
            .kernel_mut()
            .trigger(
                caller,
                Event::ExternalChannel {
                    channel: "caller".to_owned(),
                },
                world.clock.now(),
                || true,
            )
            .expect("the caller round starts");
        assert!(
            world
                .host
                .kernel_mut()
                .set_call_grant(caller, hyperreactor_kernel::triggers::Target::Kernel(builtin), true)
        );
        let now = world.clock.now();
        let model = world.host.model_configured();
        let (child, _reply) = world
            .host
            .kernel_mut()
            .call(&turn, target, CallArgs::from(args), now, |_, _| true, || model)
            .expect("the call reaches the builtin");
        world.host.dispatch(child, world.clock.now());
        let settle_deadline = Instant::now() + Duration::from_secs(20);
        while !world.host.rounds().is_empty() {
            assert!(
                Instant::now() < settle_deadline,
                "the kernel builtin call did not settle within the 20s bounded real wait; busy={} events={:?}",
                world.host.programs_busy(),
                world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
            );
            let now = world.clock.advance(100);
            world.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        world.host.kernel_mut().fail(turn);
    }
    let finished = world.events(EventKind::RoundFinished);
    assert_eq!(finished.len(), 4);
    for event in finished {
        assert_eq!(event.data["effect_ledger"], json!({
            "queued": 1, "dispatched": 1, "applied": 1, "rejected": 0, "uncertain": 0
        }), "each capture, move, speak and display owns one application: {event:?}");
        let queued = world.events(EventKind::EffectQueued);
        let own: Vec<_> = queued.iter().filter(|e| e.round == event.round).collect();
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].data["effect_id"], 1);
    }
    assert_eq!(world.device.acts().len(), 1, "the move reached the device");
    assert_eq!(world.output.spoken(), vec!["hello".to_owned()]);
    assert_eq!(world.output.displayed(), vec!["on screen".to_owned()]);
    // A pure program configuration: no model round, no admission charge.
    assert_eq!(world.host.model_counters(), (0, 0));
    assert_eq!(world.host.kernel().admission_charges(), (0, 0));
}

#[test]
fn a_program_signal_never_starts_a_model_round_without_a_model() {
    let mut world = World::new();
    // An LLM Trigger subscribed to the signal the program emits.
    let mut llm = signal("wake");
    llm.target.kind = TargetKind::Llm;
    llm.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    llm.limits.expires_at_us = Some(u64::MAX / 2);
    world.register(0, llm).unwrap();
    // The emitter is a long program that signals `wake`.
    let seen = Arc::new(Mutex::new(false));
    let emitter_seen = seen.clone();
    let emitter = Arc::new(move |ctx: &mut ProgramCtx| {
        let _ = ctx.signal("wake", json!({"from": "p20"}));
        *emitter_seen.lock().unwrap() = true;
        Ok(())
    });
    let mut registry = world.host.programs().clone();
    registry.install(ProgramSpec::new(20, limits()).entry(EntrySpec {
        name: "emit".to_owned(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(emitter),
    }));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    config.concurrency.admission = Some(Default::default());
    let mut deps = HostDeps::new(device);
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    let mut llm = signal("wake");
    llm.target.kind = TargetKind::Llm;
    llm.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    llm.limits.expires_at_us = Some(u64::MAX / 2);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(llm), NOW)
        .unwrap();
    let mut emitter_config = to_function(external("emit"), 20, "emit");
    emitter_config.target.policy = QueuePolicy::Ordered;
    host.register(1, Ring::Reactor, Rights::ALL, Arc::new(emitter_config), NOW)
        .unwrap();
    host.deliver(
        Event::ExternalChannel {
            channel: "emit".to_owned(),
        },
        NOW + 1,
    );
    let now = clock.advance(100);
    let emitted_deadline = Instant::now() + WAIT_LIMIT;
    while !*seen.lock().unwrap() {
        assert!(
            Instant::now() < emitted_deadline,
            "the program did not emit its signal within the {}s bounded real wait",
            WAIT_LIMIT.as_secs()
        );
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(*seen.lock().unwrap(), "the program emitted its signal");
    assert_eq!(host.model_counters(), (0, 0), "no model round started");
    assert_eq!(
        host.kernel().admission_charges(),
        (0, 0),
        "the kernel charged no model round"
    );
}

#[test]
fn a_missing_entry_returns_the_turn_to_the_kernel() {
    use hyperreactor_kernel::triggers::{Source, Target, Trigger};
    let mut world = World::new();
    // A program with no exported entry, reached through a legacy Trigger.
    assert!(world.host.kernel_mut().install_program(24, limits()));
    let handle = world
        .host
        .kernel_mut()
        .register_trigger(
            3,
            Rights::ALL,
            Trigger {
                target: Target::Program(24),
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: 10.try_into().unwrap(),
                policy: None,
            },
        )
        .expect("a legacy trigger on a whole-program target");
    let turn = world
        .host
        .kernel_mut()
        .trigger(handle, Event::External, world.clock.now(), || true)
        .expect("the round starts");
    world.host.dispatch(turn, world.clock.now());
    for _ in 0..50 {
        let now = world.clock.advance(100);
        world.host.step(now);
    }
    let cancelled = world
        .events(EventKind::ProgramCancelled)
        .into_iter()
        .find(|event| event.data["reason"] == json!("no runner is installed"));
    assert!(cancelled.is_some(), "the invocation ended with a clear reason");
    assert!(world.host.rounds().is_empty(), "no round is left behind");
    // The turn went back: the instance holds no round and the program lane is
    // empty.
    assert_eq!(
        world.host.kernel().state(handle).map(|s| s.inflight()),
        Some(0),
        "no round is left in flight"
    );
}

#[test]
fn an_exclusive_instance_is_confirmed_to_end_after_revocation() {
    let mut world = World::new();
    let mut config = to_function(external("frames"), 17, "predict");
    config.target.policy = QueuePolicy::Ordered;
    config.target.exclusive_instance = true;
    let handle = world.register(0, config).unwrap();
    world.gate.store(false, Ordering::SeqCst);
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW,
    );
    world.pump(10);
    assert!(world.host.rounds().iter().any(|round| round.exclusive));

    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::RUN, |_, _, _| true));
    // The invocation ends on its own thread; the host confirms it with an
    // event. Wait for that event.
    world.pump_until_event(EventKind::ProgramFinished);
    let confirmed = world
        .events(EventKind::ProgramFinished)
        .into_iter()
        .find(|event| event.data["status"] == json!("cancelled"));
    assert!(confirmed.is_some(), "the exclusive invocation is confirmed to have ended");
    assert_eq!(confirmed.unwrap().data["exclusive"], json!(true));
    world.gate.store(true, Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// P1-E: program bodies run on the resident pool
// ---------------------------------------------------------------------------

/// The body of a thread program.
type ProgramBody = Arc<dyn Fn(&mut ProgramCtx) -> Result<(), String> + Send + Sync>;

/// Step until no program round is in flight; bounded by real time, not a
/// fixed step count.
fn pump_until_idle(world: &mut World) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while !world.host.rounds().is_empty() || world.host.programs_busy() {
        assert!(
            Instant::now() < deadline,
            "the host did not become idle within the {}s bounded real wait; rounds={} busy={}",
            WAIT_LIMIT.as_secs(),
            world.host.rounds().len(),
            world.host.programs_busy()
        );
        let now = world.clock.advance(100);
        world.host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_warm_pool_creates_no_thread_for_a_new_invocation() {
    let mut world = World::new();
    let before = world.host.program_pool_metrics().expect("the runner has a pool");
    assert_eq!(before.long_threads_created, 0, "no long thread before the first call");
    // `reset` returns at once: twenty invocations, one after the other.
    world.register_with(0, Rights::FIRE | Rights::RUN, to_function(external("frames"), 17, "reset")).unwrap();
    for round in 0..20u64 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW + round,
        );
        world.pump_until_entries(round as usize + 1);
        pump_until_idle(&mut world);
    }
    let after = world.host.program_pool_metrics().expect("the runner has a pool");
    assert_eq!(after.submitted, 20, "twenty invocations went through the pool");
    assert_eq!(
        after.long_threads_created, 1,
        "one long thread served twenty invocations"
    );
    assert_eq!(
        after.threads_created,
        before.threads_created + 1,
        "no thread was created for a new invocation"
    );
    assert_eq!(after.finished, 20, "every task reached its terminal state once");
}

#[test]
fn a_panicking_program_fails_its_round_once_and_leaves_nothing_running() {
    let boom: ProgramBody = Arc::new(|_ctx: &mut ProgramCtx| panic!("boom"));
    let mut world = World::build(
        vec![ProgramSpec::new(22, limits()).entry(EntrySpec {
            name: "boom".to_owned(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(boom),
        })],
        |_| {},
    );
    world.register(0, to_function(external("frames"), 22, "boom")).unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW,
    );
    world.pump_until_event(EventKind::ProgramFinished);
    pump_until_idle(&mut world);
    let finished = world.events(EventKind::ProgramFinished);
    assert_eq!(finished.len(), 1, "one terminal state, handed out once");
    assert_eq!(finished[0].data["status"], json!("failed"));
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "the round is aborted once");
    assert!(
        aborted[0].data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("panicked")),
        "the reason names the panic: {:?}",
        aborted[0].data
    );
    assert!(world.host.rounds().is_empty(), "no round is left behind");
    assert!(!world.host.programs_busy(), "no invocation is left running");
    // The worker survived the panic: the pool serves the next call.
    world
        .register_with(
            1,
            Rights::FIRE | Rights::RUN,
            to_function(external("other"), 17, "reset"),
        )
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "other".to_owned(),
        },
        NOW + 1,
    );
    world.pump_until_entries(1);
    pump_until_idle(&mut world);
    let metrics = world.host.program_pool_metrics().expect("a pool");
    assert_eq!(metrics.panicked, 1, "the pool counted the panic once");
    assert_eq!(metrics.finished, 2, "both tasks left their bodies");
}

#[test]
fn a_cancelled_program_ends_once_and_leaves_nothing_running() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    let mut config = to_function(external("frames"), 17, "predict");
    config.target.policy = QueuePolicy::Ordered;
    let handle = world.register(0, config).unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW,
    );
    world.pump_until_entries(1);
    assert!(world.host.programs_busy(), "the invocation is running");
    // The round is cancelled while its body runs: the pool token follows.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::RUN, |_, _, _| true));
    world.pump_until_event(EventKind::ProgramFinished);
    pump_until_idle(&mut world);
    let finished = world.events(EventKind::ProgramFinished);
    assert_eq!(finished.len(), 1, "one terminal state");
    assert_eq!(finished[0].data["status"], json!("cancelled"));
    assert_eq!(finished[0].data["confirmed"], json!(true));
    assert!(world.host.rounds().is_empty());
    assert!(!world.host.programs_busy(), "no invocation is left running");
    world.gate.store(true, Ordering::SeqCst);
}

#[test]
fn a_timed_out_in_process_program_cannot_submit_a_new_effect() {
    let allow_submit = Arc::new(AtomicBool::new(false));
    let submit_done = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let submit_result: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let body_allow = allow_submit.clone();
    let body_done = submit_done.clone();
    let body_entered = entered.clone();
    let body_release = release.clone();
    let body_result = submit_result.clone();
    let body: ProgramBody = Arc::new(move |ctx: &mut ProgramCtx| {
        body_entered.store(true, Ordering::SeqCst);
        // Wait until the host has processed the timeout before trying to
        // submit, so this is a late submission from an already-timed-out round.
        while !body_allow.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let result = match ctx.submit(Action::Move { x: 10, y: 20, restore: false }) {
            Ok(ticket) => format!("ok:{}", ticket.id()),
            Err(error) => format!("{error:?}"),
        };
        *body_result.lock().unwrap() = Some(result);
        body_done.store(true, Ordering::SeqCst);
        // Ignore cancellation until the assertion has checked the terminal
        // limitation, then let the detached thread finish.
        while !body_release.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(())
    });
    let mut world = World::build(
        vec![ProgramSpec::new(32, limits()).entry(EntrySpec {
            name: "late".to_owned(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        })],
        |config| {
            config.programs.call_timeout_ms = 50;
        },
    );
    world
        .register(0, to_function(external("late"), 32, "late"))
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "late".to_owned(),
        },
        NOW,
    );
    world.pump_until_event(EventKind::ProgramStarted);
    wait_condition("the timed-out program body entered", || {
        entered.load(Ordering::SeqCst)
    });
    assert!(entered.load(Ordering::SeqCst), "the program body started");

    // Advance past the simulated call deadline while the body is still
    // suspended inside the function.
    let timed_out = world.clock.advance(60_000);
    world.host.step(timed_out);
    let cancelled = world.events(EventKind::ProgramCancelled);
    assert_eq!(cancelled.len(), 1, "the timeout is reported once");
    assert_eq!(cancelled[0].data["reason"], json!("timeout"));
    assert!(
        world.events(EventKind::ProgramFinished).is_empty(),
        "the invocation is not terminal before the body returns or detaches"
    );

    // The body now submits a Move after the timeout. The submission token is
    // cancelled and the host also refuses late requests: no act is queued,
    // dispatched or applied.
    allow_submit.store(true, Ordering::SeqCst);
    wait_condition("ctx.submit returned to the timed-out body", || {
        submit_done.load(Ordering::SeqCst)
    });
    assert!(submit_done.load(Ordering::SeqCst), "ctx.submit returned");
    assert_eq!(
        submit_result.lock().unwrap().clone().as_deref(),
        Some("Cancelled"),
        "the late submit observes cancellation"
    );
    let no_device = world.clock.advance(100);
    world.host.step(no_device);
    assert!(
        world.device.acts().is_empty(),
        "the timed-out program must not reach the device: {:?}",
        world.device.acts()
    );
    assert!(
        world.events(EventKind::EffectQueued).is_empty(),
        "no late effect was queued: {:?}",
        world.events(EventKind::EffectQueued)
    );
    assert!(world.events(EventKind::EffectDispatched).is_empty());
    assert!(world.events(EventKind::EffectApplied).is_empty());

    // Past the in-process grace the host reports one non-preemptible terminal
    // state with the limitation, never a second terminal event.
    let detached_at = world.clock.advance(100_001);
    world.host.step(detached_at);
    let finished = world.events(EventKind::ProgramFinished);
    assert_eq!(finished.len(), 1, "one terminal event: {finished:?}");
    assert_eq!(finished[0].data["status"], json!("cancelled"));
    assert_eq!(finished[0].data["confirmed"], json!(false));
    assert_eq!(finished[0].data["detached"], json!(true));
    assert!(
        finished[0].data["limitation"]
            .as_str()
            .is_some_and(|text| text.contains("cannot be preempted")),
        "the limitation is preserved: {:?}",
        finished[0].data
    );
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1);
    world.pump(5);
    assert_eq!(world.events(EventKind::ProgramFinished).len(), 1, "no duplicate terminal");
    assert!(world.device.acts().is_empty(), "still no device act after detach");
    release.store(true, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(20));
}

// ---------------------------------------------------------------------------
// Program lifecycle: whole-program exclusive lanes and revocation boundaries
// ---------------------------------------------------------------------------

#[test]
fn an_exclusive_lane_holds_the_program_against_other_triggers() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    let mut a = to_function(external("a"), 17, "predict");
    a.target.policy = QueuePolicy::Exclusive;
    a.schedule.max_inflight = Some(2);
    let a = world.register(0, a).unwrap();
    let mut b = to_function(external("b"), 17, "predict");
    b.target.policy = QueuePolicy::Parallel;
    b.schedule.max_inflight = Some(2);
    let b = world.register(1, b).unwrap();
    // A first exclusive call is running and held at the gate.
    world.host.deliver(Event::ExternalChannel { channel: "a".to_owned() }, NOW);
    world.pump_until_entries(1);
    assert_eq!(world.entries()[0].source, a);
    // A second call of the exclusive lane and a parallel call of another
    // Trigger both queue behind it. Neither may enter while it runs.
    world.host.deliver(Event::ExternalChannel { channel: "a".to_owned() }, NOW);
    world.host.deliver(Event::ExternalChannel { channel: "b".to_owned() }, NOW);
    world.pump(60);
    assert_eq!(world.entries().len(), 1, "an exclusive lane holds the whole program");
    world.gate.store(true, Ordering::SeqCst);
    world.pump_until_entries(3);
    let entries = world.entries();
    assert_eq!(entries.len(), 3, "all three calls eventually ran: {entries:?}");
    assert_eq!(entries[0].source, a);
    assert_eq!(entries[1].source, a, "the exclusive lane keeps its FIFO position");
    assert_eq!(entries[2].source, b, "the parallel Trigger did not overtake the exclusive lane");
    world.pump(60);
}

#[test]
fn delivered_frame_and_effect_survive_revocation_but_unexecuted_calls_do_not() {
    use hyperreactor_kernel::{media::frame::StoredFrame, roi::Roi};
    let started = Arc::new(AtomicU64::new(0));
    let entered = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let frame_seen: Arc<Mutex<Option<(u64, u32, u32)>>> = Arc::new(Mutex::new(None));
    let after_frame = Arc::new(Mutex::new(None));
    let before_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let call_result: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let after_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let target_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));

    let body_started = started.clone();
    let body_entered = entered.clone();
    let body_done = done.clone();
    let body_frame = frame_seen.clone();
    let body_after_frame = after_frame.clone();
    let body_before = before_status.clone();
    let body_call = call_result.clone();
    let body_after = after_status.clone();
    let body_target = target_cell.clone();
    let body: ProgramBody = Arc::new(move |ctx: &mut ProgramCtx| {
        body_started.fetch_add(1, Ordering::SeqCst);
        // Resources delivered before the revocation: a frame and one settled
        // effect. Neither can be taken back from the program after it saw them.
        let frame = ctx.latest_frame();
        *body_frame.lock().unwrap() = frame.map(|frame| (frame.id, frame.width, frame.height));
        let status = ctx.act(Action::Display { text: "before".to_owned() });
        *body_before.lock().unwrap() = Some(format!("{status:?}"));
        body_entered.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ctx.cancelled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        // Everything after the revocation is an unexecuted call: a new frame
        // read returns nothing and a cross-program call never reaches its
        // target. The effect attempt is refused locally, not sent.
        *body_after_frame.lock().unwrap() = ctx.latest_frame().map(|frame| frame.id);
        let target = *body_target.lock().unwrap();
        if let Some(target) = target {
            let value = ctx
                .call_and_wait(target, json!({"after": "revocation"}))
                .map(|_| "returned".to_owned());
            *body_call.lock().unwrap() = Some(format!("{value:?}"));
        }
        let status = ctx.act(Action::Display { text: "after".to_owned() });
        *body_after.lock().unwrap() = Some(format!("{status:?}"));
        body_done.store(true, Ordering::SeqCst);
        Ok(())
    });
    let mut world = World::build(
        vec![ProgramSpec::new(40, limits()).entry(EntrySpec {
            name: "observe".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        })],
        |_| {},
    );
    // The target of the cross-program call: a gated program entry that would
    // log an entry if it were ever invoked.
    let mut callee = to_function(signal("*"), 17, "predict");
    callee.target.policy = QueuePolicy::Ordered;
    let callee = world.register(0, callee).unwrap();
    *target_cell.lock().unwrap() = Some(callee);
    let mut observer = to_function(external("probe"), 40, "observe");
    observer.target.policy = QueuePolicy::Ordered;
    observer.schedule.max_inflight = Some(2);
    let observer = world.register(1, observer).unwrap();
    let entry = world.host.kernel().resolve(17, "predict").unwrap();
    assert!(world.host.kernel_mut().set_call_grant(observer, entry, true));

    let frame = StoredFrame {
        id: 77,
        width: 8,
        height: 6,
        pixels: vec![9u8; 8 * 6 * 4],
        encoded: false,
        captured_us: NOW,
        sequence: 1,
        scene: 1,
        geometry: Roi::new(0, 0, 8, 6).unwrap(),
    };
    world.host.frames().publish(Arc::new(frame));

    // Two invocations are admitted; the first runs, the second waits in the
    // ordered lane and never executes.
    assert_eq!(world.host.deliver(Event::ExternalChannel { channel: "probe".to_owned() }, NOW), 1);
    assert_eq!(world.host.deliver(Event::ExternalChannel { channel: "probe".to_owned() }, NOW), 1);
    let entered_now = world.clock.advance(100);
    let entered_deadline = Instant::now() + WAIT_LIMIT;
    while !entered.load(Ordering::SeqCst) {
        assert!(
            Instant::now() < entered_deadline,
            "the observer did not reach its settled effect within the {}s bounded real wait; started={}",
            WAIT_LIMIT.as_secs(),
            started.load(Ordering::SeqCst)
        );
        world.host.step(entered_now);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(entered.load(Ordering::SeqCst), "the first invocation reached its settled effect");
    assert_eq!(started.load(Ordering::SeqCst), 1, "only the first invocation runs");
    assert_eq!(*frame_seen.lock().unwrap(), Some((77, 8, 6)), "the frame was delivered before revocation");
    assert_eq!(before_status.lock().unwrap().as_deref(), Some("Ok(Success)"));
    assert_eq!(world.output.displayed(), vec!["before".to_owned()], "the settled effect reached the output");

    // Revoke the observer's RUN while it waits and while the second invocation
    // is still queued.
    assert!(world.host.kernel_mut().revoke(None, observer, Rights::RUN, |_, _, _| true));
    let cancel_now = world.clock.now();
    let settled_deadline = Instant::now() + WAIT_LIMIT;
    loop {
        world.host.step(cancel_now);
        let finished = world
            .events(EventKind::ProgramFinished)
            .into_iter()
            .any(|event| event.trigger == Some(observer));
        if done.load(Ordering::SeqCst) && finished && world.host.rounds().is_empty() {
            break;
        }
        assert!(
            Instant::now() < settled_deadline,
            "the revoked observer did not settle within the {}s bounded real wait; done={} finished={} rounds={} busy={} events={:?}",
            WAIT_LIMIT.as_secs(),
            done.load(Ordering::SeqCst),
            finished,
            world.host.rounds().len(),
            world.host.programs_busy(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.trigger, event.data.clone())).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(done.load(Ordering::SeqCst), "the cooperative body observed the cancellation and returned");
    assert_eq!(started.load(Ordering::SeqCst), 1, "the queued second invocation never ran");
    assert_eq!(*after_frame.lock().unwrap(), None, "a frame read after revocation returns nothing");
    assert_eq!(call_result.lock().unwrap().as_deref(), Some("Err(Cancelled)"), "the cross-program call after revocation is not executed");
    assert_eq!(after_status.lock().unwrap().as_deref(), Some("Err(Cancelled)"), "the effect after revocation is not sent");
    assert_eq!(world.output.displayed(), vec!["before".to_owned()], "no side effect appeared after revocation");
    assert!(world.entries().is_empty(), "the callee never ran: {:?}", world.entries());
    // Delivered data stays with the program; the host can only stop new work.
    assert_eq!(*frame_seen.lock().unwrap(), Some((77, 8, 6)), "delivered frame bytes are not retractable");
    let finished: Vec<_> = world
        .events(EventKind::ProgramFinished)
        .into_iter()
        .filter(|event| event.trigger == Some(observer))
        .collect();
    assert_eq!(finished.len(), 1, "the running invocation ends exactly once: {finished:?}");
    assert_eq!(finished[0].data["status"], json!("cancelled"));
    assert_eq!(finished[0].data["confirmed"], json!(true));
    assert_eq!(finished[0].data["detached"], json!(false));
    assert!(
        world.host.rounds().is_empty(),
        "no round stays open: {:?}; events={:?}",
        world
            .host
            .rounds()
            .iter()
            .map(|round| (round.id, round.phase, round.source, round.target))
            .collect::<Vec<_>>(),
        world
            .events(EventKind::ProgramCancelled)
            .into_iter()
            .map(|event| (event.trigger, event.round, event.data))
            .collect::<Vec<_>>()
    );
    assert!(!world.host.programs_busy(), "no invocation stays running");
}


#[test]
fn one_program_serves_latest_and_ordered_lanes_and_an_exclusive_entry() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    // P17.predict is concurrent (limit 2), P17.reset is exclusive. The two
    // predict Triggers receive screen-channel and signal events with Latest
    // and Ordered policy; reset belongs to the same program revision.
    let mut frames = to_function(external("frames"), 17, "predict");
    frames.target.policy = QueuePolicy::Latest;
    frames.schedule.max_inflight = Some(4);
    frames.limits.max_fires = Some(3);
    let frames = world.register(0, frames).unwrap();
    let mut ordered = to_function(signal("ordered"), 17, "predict");
    ordered.target.policy = QueuePolicy::Ordered;
    ordered.schedule.max_inflight = Some(4);
    ordered.limits.max_fires = Some(2);
    let ordered = world.register(1, ordered).unwrap();
    let mut reset = to_function(signal("reset"), 17, "reset");
    reset.target.policy = QueuePolicy::Ordered;
    reset.schedule.max_inflight = Some(4);
    reset.limits.max_fires = Some(1);
    let reset = world
        .register_with(2, Rights::FIRE | Rights::RUN, reset)
        .unwrap();
    // A caller asking for the default (predict-level) rights cannot bind reset.
    let refused = world.register_with(
        3,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN,
        to_function(signal("reset2"), 17, "reset"),
    );
    assert!(matches!(
        refused,
        Err(RegisterError::Target(TargetError::EntryRights))
    ));

    for at in 1..=3 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW + at,
        );
    }
    for at in 4..=5 {
        world.host.deliver(
            Event::Signal {
                name: "ordered".to_owned(),
            },
            NOW + at,
        );
    }
    world.host.deliver(
        Event::Signal {
            name: "reset".to_owned(),
        },
        NOW + 6,
    );
    world.pump_until_entries(2);
    let running = world.entries();
    assert_eq!(running.len(), 2, "two predict calls run at once, reset waits");
    assert!(running.iter().all(|entry| entry.function == "predict"));
    assert_eq!(world.peak.load(Ordering::SeqCst), 2, "never above the entry limit");

    world.gate.store(true, Ordering::SeqCst);
    world.pump_until_entries(5);
    world.pump(20);
    let entries = world.entries();
    let predict: Vec<_> = entries.iter().filter(|e| e.function == "predict").collect();
    assert_eq!(predict.len(), 4, "one Latest survivor + newest + two Ordered: {entries:?}");
    assert_eq!(entries.iter().filter(|e| e.function == "reset").count(), 1);
    assert!(entries.iter().any(|e| e.source == frames));
    assert_eq!(entries.iter().filter(|e| e.source == ordered).count(), 2);
    assert_eq!(entries.last().unwrap().source, reset, "reset is exclusive and last");
    assert_eq!(world.peak.load(Ordering::SeqCst), 2);
    assert_eq!(world.host.model_counters(), (0, 0));
}

#[test]
fn a_hung_in_process_program_reports_its_non_preemptible_limit_once() {
    let release = Arc::new(AtomicBool::new(false));
    let body_release = release.clone();
    let entered = Arc::new(AtomicBool::new(false));
    let body_entered = entered.clone();
    let hung: ProgramBody = Arc::new(move |_ctx: &mut ProgramCtx| {
        // Deliberately ignores ctx.cancelled(): an in-process thread cannot be
        // preempted, so the host must report that limitation instead of waiting
        // forever. The test releases it after the assertion so the process
        // leaves no live worker behind.
        body_entered.store(true, Ordering::SeqCst);
        while !body_release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    });
    let mut world = World::build(
        vec![ProgramSpec::new(30, limits()).entry(EntrySpec {
            name: "hang".to_owned(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(hung),
        })],
        |_| {},
    );
    let handle = world
        .register_with(0, Rights::FIRE | Rights::RUN, to_function(external("hang"), 30, "hang"))
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "hang".to_owned(),
        },
        NOW,
    );
    world.pump_until_event(EventKind::ProgramStarted);
    // ProgramStarted means the host scheduled the invocation; the worker may
    // still be queued. Wait until the body really entered: a task cancelled
    // before it starts is confirmed cancelled immediately (no thread to
    // detach), which is a different, correct terminal state.
    wait_condition("the hung body entered its function", || {
        entered.load(Ordering::SeqCst)
    });
    assert!(
        entered.load(Ordering::SeqCst),
        "the hung body has entered its function before revocation"
    );
    assert!(world.host.programs_busy(), "the hung body is running");

    // Revoke the long-running program: new effects are blocked at once, then
    // the non-preemptible thread is reported as detached after the grace.
    assert!(world
        .host
        .kernel_mut()
        .revoke(None, handle, Rights::RUN, |_, _, _| true));
    let first = world.clock.advance(1);
    world.host.step(first);
    assert_eq!(world.events(EventKind::ProgramCancelled).len(), 1);
    assert!(
        world.events(EventKind::ProgramFinished).is_empty(),
        "the host waits out the cancellation grace before declaring the limit"
    );
    let later = world.clock.advance(100_000);
    world.host.step(later);
    let finished = world.events(EventKind::ProgramFinished);
    assert_eq!(finished.len(), 1, "one terminal event, never a duplicate");
    assert_eq!(finished[0].data["status"], json!("cancelled"));
    assert_eq!(finished[0].data["confirmed"], json!(false));
    assert_eq!(finished[0].data["detached"], json!(true));
    assert!(
        finished[0].data["limitation"]
            .as_str()
            .is_some_and(|text| text.contains("cannot be preempted")),
        "the limit is explicit: {:?}",
        finished[0].data
    );
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1);
    assert_eq!(world.host.rounds().len(), 0, "the round is settled");
    assert!(!world.host.programs_busy(), "the host no longer waits on the detached body");
    // Nothing new can start on the revoked instance.
    world.host.deliver(
        Event::ExternalChannel {
            channel: "hang".to_owned(),
        },
        NOW + 500,
    );
    world.pump(3);
    assert_eq!(
        world.events(EventKind::ProgramStarted).len(),
        1,
        "the detached program starts no new invocation"
    );
    release.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(20));
}

#[test]
fn a_waiting_program_call_ends_once_on_the_host_deadline_or_revocation() {
    for revoke in [false, true] {
        let target_cell = Arc::new(Mutex::new(None));
        let seen = Arc::new(Mutex::new(None));
        let caller_seen = seen.clone();
        let caller_target = target_cell.clone();
        let caller_in_wait = Arc::new(AtomicBool::new(false));
        let caller_waiting = caller_in_wait.clone();
        let caller: ProgramBody = Arc::new(move |ctx: &mut ProgramCtx| {
            let target = caller_target
                .lock()
                .unwrap()
                .expect("the target is bound before the round starts");
            let error = match ctx.call(target, json!({"ask": 1})) {
                Ok(ticket) => {
                    // The host has already accepted the call and delivered
                    // CallStarted. Only now is the caller really about to
                    // block in wait_call; publishing the flag before call()
                    // would let the test cancel during the call handshake.
                    caller_waiting.store(true, Ordering::SeqCst);
                    match ctx.wait_call(ticket) {
                        Ok(value) => format!("returned {value}"),
                        Err(error) => format!("{error:?}"),
                    }
                }
                Err(error) => format!("{error:?}"),
            };
            *caller_seen.lock().unwrap() = Some(error);
            Ok(())
        });
        // The callee never replies on its own: the waiting caller must be
        // ended by the host deadline or by revoking its RUN right.
        let callee_entered = Arc::new(AtomicBool::new(false));
        let callee_started = callee_entered.clone();
        let callee: ProgramBody = Arc::new(move |ctx: &mut ProgramCtx| {
            callee_started.store(true, Ordering::SeqCst);
            let until = Instant::now() + Duration::from_secs(5);
            while !ctx.cancelled() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        let mut registry = ProgramRegistry::new();
        registry.install(
            ProgramSpec::new(17, limits()).entry(EntrySpec {
                name: "predict".to_owned(),
                access: Access::Concurrent(2.try_into().unwrap()),
                default: Policy::Parallel,
                rights: Rights::ALL,
                body: Body::Thread(callee),
            }),
        );
        registry.install(ProgramSpec::new(19, limits()).entry(EntrySpec {
            name: "ask".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(caller),
        }));
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        // Large enough that the simulated host deadline wins over the
        // program-side wall clock wait while the worker gets scheduled.
        config.programs.call_timeout_ms = 500;
        let mut deps = HostDeps::new(device);
        deps.programs = registry;
        let clock = Arc::new(ManualClock::new(NOW));
        deps.clock = clock.clone();
        let mut host = Host::new(config, deps);
        let mut target = to_function(callable_signal(), 17, "predict");
        target.target.policy = QueuePolicy::Ordered;
        let target = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(target), NOW)
            .unwrap();
        *target_cell.lock().unwrap() = Some(target);
        let mut ask = to_function(external("ask"), 19, "ask");
        ask.target.policy = QueuePolicy::Ordered;
        let caller_handle = host
            .register(1, Ring::Reactor, Rights::ALL, Arc::new(ask), NOW)
            .unwrap();
        let entry = host.kernel().target(target).unwrap();
        assert!(host.kernel_mut().set_call_grant(caller_handle, entry, true));
        host.deliver(
            Event::ExternalChannel {
                channel: "ask".to_owned(),
            },
            NOW + 1,
        );
        // Wait for both the caller body and the callee round to start, so the
        // caller has consumed CallStarted and is about to wait on the call
        // before we cancel it.
        // Hold the simulated clock fixed while waiting for the OS threads: a
        // loaded scheduler must not make the call deadline expire while it is
        // merely slow to start the worker. This is a bounded real-time wait
        // with an explicit failure, not a fixed number of fast host steps.
        let ready_deadline = Instant::now() + Duration::from_secs(20);
        let now = clock.advance(100);
        loop {
            host.step(now);
            let bus = host.bus().snapshot(0);
            let caller_up = bus
                .iter()
                .any(|e| e.kind == EventKind::ProgramStarted && e.data["program"] == json!(19));
            let callee_up = bus
                .iter()
                .any(|e| e.kind == EventKind::ProgramStarted && e.data["program"] == json!(17));
            if caller_up
                && callee_up
                && caller_in_wait.load(Ordering::SeqCst)
                && callee_entered.load(Ordering::SeqCst)
            {
                break;
            }
            assert!(
                Instant::now() < ready_deadline,
                "caller and callee threads did not become ready within the 20s bounded wait: caller_up={caller_up} callee_up={callee_up} caller_in_wait={} callee_entered={} events={:?}",
                caller_in_wait.load(Ordering::SeqCst),
                callee_entered.load(Ordering::SeqCst),
                bus.iter().map(|e| (e.kind.clone(), e.data.clone())).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            caller_in_wait.load(Ordering::SeqCst) && callee_entered.load(Ordering::SeqCst),
            "the caller is waiting on a call whose callee body has entered"
        );
        if revoke {
            assert!(host
                .kernel_mut()
                .revoke(None, caller_handle, Rights::RUN, |_, _, _| true));
        }
        // Advance simulated time only until the host has actually issued the
        // cancellation (revoke is immediate; deadline needs simulated time to
        // pass). Stop at that step so the in-process cancel grace does not
        // expire merely because this test can run host steps faster than the
        // worker thread is scheduled.
        let mut cancel_now = clock.now();
        let mut host_cancelled = false;
        for _ in 0..400 {
            cancel_now = clock.advance(5_000);
            host.step(cancel_now);
            if host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::ProgramCancelled && event.trigger == Some(caller_handle)
            }) {
                host_cancelled = true;
                break;
            }
        }
        assert!(host_cancelled, "the host issued the deadline/revoke cancellation");
        // The cancellation response is already queued. Wait on real time (and
        // keep servicing the host at the same simulated instant) until the
        // worker has observed it and the caller has settled once. The host
        // must not mark the thread detached just because its worker was slow
        // to get CPU; that would turn a confirmed cancellation into a false
        // non-preemptible limitation.
        let worker_deadline = Instant::now() + Duration::from_secs(20);
        while seen.lock().unwrap().is_none() {
            assert!(
                Instant::now() < worker_deadline,
                "the waiting worker did not observe cancellation within the 20s bounded wait; programs_busy={} events={:?}",
                host.programs_busy(),
                host.bus().snapshot(0).iter().map(|e| (e.kind.clone(), e.data.clone())).collect::<Vec<_>>()
            );
            host.step(cancel_now);
            if seen.lock().unwrap().is_some() { break; }
            std::thread::sleep(Duration::from_millis(1));
        }
        let outcome = seen.lock().unwrap().clone();
        let expected = if revoke {
            "Refused(\"the call was cancelled\")"
        } else {
            "Cancelled"
        };
        assert_eq!(
            outcome.as_deref(),
            Some(expected),
            "the wait ends with cancellation; events={:?}",
            host.bus()
                .snapshot(0)
                .iter()
                .map(|e| (e.kind.clone(), e.data.clone()))
                .collect::<Vec<_>>()
        );
        let caller_finished_deadline = Instant::now() + Duration::from_secs(20);
        while !host.bus().snapshot(0).iter().any(|event| {
            event.kind == EventKind::ProgramFinished && event.trigger == Some(caller_handle)
        }) {
            assert!(
                Instant::now() < caller_finished_deadline,
                "the caller did not settle after its worker observed cancellation within the 20s bounded wait; programs_busy={} rounds={} events={:?}",
                host.programs_busy(),
                host.rounds().len(),
                host.bus().snapshot(0).iter().map(|e| (e.kind.clone(), e.data.clone())).collect::<Vec<_>>()
            );
            host.step(cancel_now);
            std::thread::sleep(Duration::from_millis(1));
        }
        let cleanup_deadline = Instant::now() + Duration::from_secs(20);
        while host.programs_busy() || !host.rounds().is_empty() {
            assert!(
                Instant::now() < cleanup_deadline,
                "the cancelled call did not clean up within the 20s bounded wait; programs_busy={} rounds={} events={:?}",
                host.programs_busy(),
                host.rounds().len(),
                host.bus().snapshot(0).iter().map(|e| (e.kind.clone(), e.data.clone())).collect::<Vec<_>>()
            );
            let now = clock.advance(5_000);
            host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        let finished: Vec<_> = host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::ProgramFinished && e.trigger == Some(caller_handle))
            .collect();
        assert_eq!(finished.len(), 1, "one terminal event for the caller: {finished:?}");
        assert_eq!(finished[0].data["program"], json!(19));
        assert_eq!(finished[0].data["status"], json!("cancelled"));
        assert_eq!(finished[0].data["confirmed"], json!(true));
        assert!(
            host.rounds().is_empty(),
            "no round is left behind; busy={} events={:?}",
            host.programs_busy(),
            host.bus()
                .snapshot(0)
                .iter()
                .map(|e| (e.kind.clone(), e.trigger, e.data.clone()))
                .collect::<Vec<_>>()
        );
        assert!(!host.programs_busy());
    }
}


#[test]
fn a_full_pool_fails_the_round_with_the_reason_and_returns_the_turn() {
    // No long thread may exist: every invocation is refused by the pool.
    let mut world = World::build(Vec::new(), |config| {
        config.programs.pool_long_workers = 0;
    });
    let handle = world.register_with(0, Rights::FIRE | Rights::RUN, to_function(external("frames"), 17, "reset")).unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "frames".to_owned(),
        },
        NOW,
    );
    world.pump(5);
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "the round failed once");
    assert!(
        aborted[0].data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("no program thread")),
        "the reason says why: {:?}",
        aborted[0].data
    );
    assert!(world.events(EventKind::ProgramStarted).is_empty(), "nothing started");
    assert!(world.host.rounds().is_empty(), "no round is left behind");
    assert!(world.entries().is_empty(), "the body never ran");
    // The turn went back: the instance holds no round, and it fires again.
    assert_eq!(
        world.host.kernel().state(handle).map(|state| state.inflight()),
        Some(0),
        "no round is left in flight"
    );
    assert!(
        world
            .host
            .kernel_mut()
            .trigger(
                handle,
                Event::ExternalChannel {
                    channel: "frames".to_owned(),
                },
                world.clock.now(),
                || true,
            )
            .is_some(),
        "the Trigger starts a next round"
    );
}

#[test]
fn an_emergency_stop_cancels_every_running_invocation() {
    let mut world = World::new();
    world.gate.store(false, Ordering::SeqCst);
    let mut config = to_function(external("frames"), 17, "predict");
    config.target.policy = QueuePolicy::Parallel;
    config.schedule.max_inflight = Some(4);
    world.register(0, config).unwrap();
    for at in 0..2 {
        world.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            NOW + at,
        );
    }
    world.pump_until_entries(2);
    assert!(world.host.programs_busy(), "two invocations are running");
    world.host.estop("the test stops the host");
    pump_until_idle(&mut world);
    let cancelled: Vec<_> = world
        .events(EventKind::ProgramFinished)
        .into_iter()
        .filter(|event| event.data["status"] == json!("cancelled"))
        .collect();
    assert_eq!(cancelled.len(), 2, "both invocations were cancelled");
    assert!(world.host.rounds().is_empty());
    assert!(!world.host.programs_busy(), "no invocation is left running");
    world.gate.store(true, Ordering::SeqCst);
}

#[test]
fn a_timed_out_program_withdraws_an_accepted_but_unstarted_effect_without_replay() {
    let accepted = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let first_result: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let body_accepted = accepted.clone();
    let body_release = release.clone();
    let body_result = first_result.clone();
    let body: ProgramBody = Arc::new(move |ctx: &mut ProgramCtx| {
        let result = match ctx.submit(Action::Move {
            x: 10,
            y: 20,
            restore: false,
        }) {
            Ok(ticket) => format!("ok:{}", ticket.id()),
            Err(error) => format!("{error:?}"),
        };
        *body_result.lock().unwrap() = Some(result);
        body_accepted.store(true, Ordering::SeqCst);
        while !body_release.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(())
    });
    let mut world = World::build(
        vec![ProgramSpec::new(33, limits()).entry(EntrySpec {
            name: "held".to_owned(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        })],
        |config| {
            config.programs.call_timeout_ms = 50;
        },
    );
    world.device.hold_acts(true);
    world
        .register(0, to_function(external("held"), 33, "held"))
        .unwrap();
    world.host.deliver(
        Event::ExternalChannel {
            channel: "held".to_owned(),
        },
        NOW,
    );
    world.pump_until_event(EventKind::ProgramStarted);
    // Let the accepted Move reach the device, where it is held unstarted.
    // Hold simulated time fixed while waiting for the program/device threads:
    // advancing it in a fast loop would fire the 50ms timeout before the
    // worker was scheduled and would test a different failure.
    let accepted_now = world.clock.now();
    let accepted_deadline = Instant::now() + WAIT_LIMIT;
    while !(accepted.load(Ordering::SeqCst) && !world.device.acts().is_empty()) {
        assert!(
            Instant::now() < accepted_deadline,
            "the accepted Move did not reach the device within the {}s bounded real wait; accepted={} acts={}",
            WAIT_LIMIT.as_secs(),
            accepted.load(Ordering::SeqCst),
            world.device.acts().len()
        );
        world.host.step(accepted_now);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        first_result.lock().unwrap().clone().as_deref(),
        Some("ok:1"),
        "the effect was accepted before the timeout"
    );
    assert_eq!(world.device.acts().len(), 1, "the Move reached the device before timeout");

    // Timeout now: the accepted but unstarted act is withdrawn, its single
    // receipt is a rejection, and no retry is sent.
    let timed_out = world.clock.advance(60_000);
    world.host.step(timed_out);
    assert_eq!(world.events(EventKind::ProgramCancelled).len(), 1);
    assert_eq!(world.events(EventKind::ProgramCancelled)[0].data["reason"], json!("timeout"));
    // The held act's cancel/rejection receipt arrives through the device
    // pump. Wait on real time (fixed simulated instant) instead of a 20-step
    // budget that a CPU-starved worker/pump can miss; one rejection only.
    let rejected_deadline = Instant::now() + WAIT_LIMIT;
    while world.events(EventKind::EffectRejected).is_empty() {
        assert!(
            Instant::now() < rejected_deadline,
            "the withdrawn unstarted act did not report rejection within the {}s bounded real wait; cancels={} events={:?}",
            WAIT_LIMIT.as_secs(),
            world.device.cancels().len(),
            world.host.bus().snapshot(0).iter().map(|event| (event.kind.clone(), event.data.clone())).collect::<Vec<_>>()
        );
        world.host.step(timed_out);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(
        !world.device.cancels().is_empty(),
        "the bridge cancelled the unstarted act for this stream"
    );
    let rejected = world.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1, "one terminal rejection for the accepted effect");
    assert!(world.events(EventKind::EffectApplied).is_empty());
    assert!(world.events(EventKind::EffectUncertain).is_empty());
    assert_eq!(world.device.acts().len(), 1, "the effect is never replayed");

    // Still one detached terminal with the limitation once grace elapses.
    let detached_at = world.clock.advance(100_001);
    world.host.step(detached_at);
    let finished = world.events(EventKind::ProgramFinished);
    assert_eq!(finished.len(), 1, "one terminal event: {finished:?}");
    assert_eq!(finished[0].data["status"], json!("cancelled"));
    assert_eq!(finished[0].data["confirmed"], json!(false));
    assert_eq!(finished[0].data["detached"], json!(true));
    assert_eq!(world.device.acts().len(), 1, "no act appeared after detach");
    world.pump(5);
    assert_eq!(world.events(EventKind::ProgramFinished).len(), 1);
    assert_eq!(world.device.acts().len(), 1);
    release.store(true, Ordering::SeqCst);
    std::thread::sleep(std::time::Duration::from_millis(20));
}

#[test]
fn builtin_terminal_ledgers_distinguish_refusal_from_unknown_and_success() {
    use hyperreactor_kernel::contract::config::KERNEL_PROGRAM_ID;
    use hyperreactor_kernel::entries::Builtin;
    use hyperreactor_kernel::host::testing::ActScript;
    use hyperreactor_kernel::signals::CallArgs;
    use hyperreactor_kernel::triggers::Target;

    let mut world = World::build(Vec::new(), |c| c.device.scene_max_age_us = 1_000_000);
    let mut caller = external("caller");
    caller.target.kind = TargetKind::Llm;
    let caller = world.register(1, caller).unwrap();
    let mut config = callable_signal();
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: KERNEL_PROGRAM_ID,
        version: None,
        function: "move".to_owned(),
    });
    config.lifecycle.renew_mode = RenewMode::Auto;
    let target = world.register(2, config).unwrap();
    assert!(
        world
            .host
            .kernel_mut()
            .set_call_grant(caller, Target::Kernel(Builtin::Move), true)
    );
    for (script, applied, rejected, uncertain, advance, dispatched) in [
        (ActScript::rejected("fixture"), 0, 1, 0, 100, 1),
        (ActScript::uncertain("fixture"), 0, 0, 1, 100, 1),
        (ActScript::applied(), 1, 0, 0, 100, 1),
        // A stale observation reaches the bridge but must never reach
        // the device. This rejection has no device receipt to count.
        (ActScript::applied(), 0, 1, 0, 2_000_000, 1),
        // A guard veto before bridge submission has no dispatched event.
        (ActScript::applied(), 0, 1, 0, 100, 0),
    ] {
        if dispatched == 0 {
            assert!(
                world
                    .host
                    .kernel_mut()
                    .set_guard(target, Builtin::Move, |_, _| {})
            );
        }
        world.device.script([script]);
        let now = world.clock.advance(advance);
        let turn = world
            .host
            .kernel_mut()
            .trigger(
                caller,
                Event::ExternalChannel {
                    channel: "caller".into(),
                },
                now,
                || true,
            )
            .unwrap();
        let (child, _reply) = world
            .host
            .kernel_mut()
            .call(
                &turn,
                target,
                CallArgs::from(json!({"x": 10, "y": 20, "restore": false})),
                now,
                |_, _| true,
                || false,
            )
            .unwrap();
        let id = world.host.dispatch(child, now);
        let deadline = Instant::now() + WAIT_LIMIT;
        while world.host.round(id).is_some() {
            assert!(Instant::now() < deadline, "builtin did not settle");
            world.host.step(world.clock.advance(100));
            std::thread::yield_now();
        }
        let events = world.host.bus().snapshot(0);
        let own: Vec<_> = events
            .iter()
            .filter(|e| e.round == Some(id.get()))
            .collect();
        let terminal: Vec<_> = own
            .iter()
            .filter(|e| matches!(e.kind, EventKind::RoundAborted | EventKind::RoundFinished))
            .collect();
        assert_eq!(terminal.len(), 1, "{own:?}");
        assert_eq!(
            terminal[0].data["effect_ledger"],
            json!({
                "queued": 1, "dispatched": dispatched, "applied": applied,
                "rejected": rejected, "uncertain": uncertain
            }),
            "{own:?}"
        );
        assert_eq!(
            own.iter()
                .filter(|e| e.kind == EventKind::EffectQueued)
                .count(),
            1
        );
        assert_eq!(
            own.iter()
                .filter(|e| matches!(
                    e.kind,
                    EventKind::EffectApplied
                        | EventKind::EffectRejected
                        | EventKind::EffectUncertain
                ))
                .count(),
            1
        );
        world.host.kernel_mut().fail(turn);
    }
    assert_eq!(world.device.acts().len(), 3);
}

#[cfg(windows)]
#[test]
fn managed_roi_from_program_ctx() {
    managed_roi_case("single");
}

#[cfg(windows)]
#[test]
fn managed_exclusive_refusal_returns_one_cancellation_before_copying_roi() {
    managed_roi_case("exclusive_denied");
}

#[cfg(windows)]
#[test]
fn managed_roi_tiles_and_relay() {
    for mode in [
        "forward",
        "second_worker",
        "no_grant",
        "no_delegate",
        "widen",
        "swapped",
        "revoke",
    ] {
        managed_roi_case(mode);
    }
}

#[cfg(windows)]
fn managed_roi_case(mode: &'static str) {
    let denied = mode == "exclusive_denied";
    let tiled = !denied && mode != "single";
    use hyperreactor_kernel::{
        entries::Entry,
        host::program::{ManagedRunner, ProgramRunner},
        managed::{Deployer, Phase, Runtime, TrustLevel},
        media::frame::StoredFrame,
        roi::Roi,
    };
    use std::{cell::RefCell, rc::Rc};
    struct Driver(Rc<RefCell<ManagedRunner>>);
    impl ProgramRunner for Driver {
        fn programs(&self) -> Vec<u64> {
            self.0.borrow().programs()
        }
        fn poll(&mut self, host: &mut Host, now: u64) {
            let mut runner = self.0.borrow_mut();
            runner.poll(host, now);
            runner.pump(host);
        }
        fn cancel_all(&mut self, host: &mut Host, why: &str) {
            self.0.borrow_mut().cancel_all(host, why);
        }
        fn busy(&self) -> bool {
            self.0.borrow().busy()
        }
        fn shutdown(&mut self, host: &mut Host) {
            self.0.borrow_mut().shutdown(host);
        }
    }
    let root = std::env::temp_dir().join(format!(
        "hrt-pin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut d = Deployer::new(&root, limits(), Runtime::TrustedLowIntegrity, 10000)
        .unwrap()
        .with_roi_protocol();
    if tiled {
        d = d.with_roi_relay();
        let plan = hyperreactor_kernel::roi::RoiPlan::new(&[
            Roi::new(11, 20, 2, 1).unwrap(),
            Roi::new(12, 20, 1, 1).unwrap(),
        ])
        .unwrap();
        assert!(plan.split());
        d.set_roi_plan(Some(plan));
    }
    let reserve =
        hyperreactor_kernel::frames::RoiReserve::start(&[Roi::new(11, 20, 1, 1).unwrap()]).unwrap();
    d.set_roi_reserve(Some(reserve.clone()));
    wait_condition("fresh mapped page", || reserve.ready() == 1);
    let worker = r#"
use std::io::{self,BufRead};
use crate::hrt_roi::*;
fn main() {
    println!("ready");
    for line in io::stdin().lock().lines() {
        let line = line.unwrap();
        if line.starts_with("ROI2 ") {
            let f: Vec<_> = line.splitn(19,' ').collect();
            assert_eq!(f[1],"2");
            for (i, x, bytes) in [(2,"11",[7,6,5,8]), (10,"12",[11,10,9,12])] {
                assert_eq!(&f[i+2..i+7], &[x,"20","1","1","7"]);
                let h = f[i+1].parse().unwrap();
                unsafe {
                    assert!(MapViewOfFile(h,2,0,0,4).is_null());
                    let p = MapViewOfFile(h,4,0,0,4);
                    assert!(!p.is_null());
                    assert_eq!(std::slice::from_raw_parts(p,4), &bytes);
                    assert_ne!(UnmapViewOfFile(p),0);
                    assert_ne!(CloseHandle(h),0);
                }
            }
            if f[18] == "\"swapped\"" {
                println!("ROI2 {} {} true", f[10], f[2]);
            } else {
                let x = if f[18] == "\"widen\"" { 10 } else { 12 };
                println!("ROI2 {} {} FWD1 {{\"to\":\"T3\",\"roi\":[{},20,1,1],\"args\":42}}", f[2],f[10],x);
            }
            continue;
        }
        let f: Vec<_> = line.splitn(10,' ').collect();
        assert_eq!(f[0],"ROI1");
        let relay = f[9] == "42";
        assert_eq!(&f[3..8], &[if relay { "12" } else { "11" },"20","1","1","7"]);
        let h = f[2].parse().unwrap();
        unsafe {
            let p = MapViewOfFile(h,4,0,0,4);
            assert!(!p.is_null());
            assert!(MapViewOfFile(h,2,0,0,4).is_null());
            let expected = if relay { [11,10,9,12] } else { [7,6,5,8] };
            assert_eq!(std::slice::from_raw_parts(p,4), &expected);
            assert_ne!(UnmapViewOfFile(p),0);
            assert_ne!(CloseHandle(h),0);
        }
        println!("ROI1 {} {}",f[1],if relay { "42" } else { "true" });
    }
}
"#;
    let id = d
        .submit(worker, "rust", limits(), TrustLevel::Trusted)
        .unwrap();
    let status = d.wait(id, Duration::from_secs(60)).unwrap();
    assert_eq!(status.phase, Phase::Ready, "{status:?}");
    let runner = Rc::new(RefCell::new(ManagedRunner::new(d)));
    let recipient = Arc::new(Mutex::new(None::<Handle>));
    let to = recipient.clone();
    let done = Arc::new(Mutex::new(None));
    let result = done.clone();
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene(
        "https://example.com",
        1,
        1,
    ))));
    deps.runners.push(Box::new(Driver(runner.clone())));
    let mut sink_id = 19;
    // A fresh, exactly sized probe would be consumed if the downstream
    // deployment copied the already mapped second tile again.
    let probe = hyperreactor_kernel::frames::RoiReserve::start(&[Roi::new(12, 20, 1, 1).unwrap()]).unwrap();
    let downstream = (mode == "second_worker").then(|| {
        wait_condition("sink page ready", || probe.ready() == 1);
        let mut d = Deployer::new(
            &root.join("sink"),
            limits(),
            Runtime::TrustedLowIntegrity,
            20000,
        )
        .unwrap()
        .with_roi_protocol();
        d.set_roi_reserve(Some(probe.clone()));
        let id = d
            .submit(worker, "rust", limits(), TrustLevel::Trusted)
            .unwrap();
        let status = d.wait(id, Duration::from_secs(60)).unwrap();
        assert_eq!(status.phase, Phase::Ready, "{status:?}");
        let downstream = Rc::new(RefCell::new(ManagedRunner::new(d)));
        deps.runners.push(Box::new(Driver(downstream.clone())));
        sink_id = id.0;
        (id, downstream)
    });
    deps.programs
        .install(ProgramSpec::new(17, limits()).entry(EntrySpec {
            name: "run".into(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx| {
                let next = to.lock().unwrap().unwrap();
                let pin = ctx
                    .pin_frame(Roi::new(11, 20, if tiled { 2 } else { 1 }, 1))
                    .ok_or("no pin")?;
                let answer = ctx
                    .call_with_frame(next, json!(mode), &pin)
                    .and_then(|t| ctx.wait_call(t));
                *result.lock().unwrap() = Some(answer);
                Ok(())
            })),
        }));
    let seen = Arc::new(AtomicU64::new(0));
    let count = seen.clone();
    deps.programs
        .install(ProgramSpec::new(19, limits()).entry(EntrySpec {
            name: "read".into(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx| {
                assert_eq!(ctx.args(), Some(&json!(42)));
                count.fetch_add(1, Ordering::SeqCst);
                if mode == "revoke" {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !ctx.cancelled() && Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                    if ctx.cancelled() {
                        count.store(2, Ordering::SeqCst);
                    }
                    return Ok(());
                }
                let frame = ctx.received_frame().ok_or("no delegated pixels")?;
                assert_eq!(frame.geometry, Roi::new(12, 20, 1, 1).unwrap());
                assert_eq!(frame.pixels, [9, 10, 11, 12]);
                ctx.reply(json!(true));
                Ok(())
            })),
        }));
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(HostConfig::default(), deps);
    runner
        .borrow_mut()
        .deployer_mut()
        .switch(host.kernel_mut(), id)
        .unwrap();
    let entry = host
        .kernel_mut()
        .export(
            id.0,
            "run",
            Entry {
                access: Access::Concurrent(1.try_into().unwrap()),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .unwrap();
    let register = |host: &mut Host, i, source, program, rights| {
        let mut c = to_function(source, program, "run");
        c.target.exclusive_instance = denied && i == 1;
        c.target.policy = QueuePolicy::Ordered;
        host.register(i, Ring::Reactor, rights, Arc::new(c), NOW)
            .unwrap()
    };
    let caller = register(&mut host, 0, external("go"), 17, Rights::ALL);
    *recipient.lock().unwrap() = Some(register(
        &mut host,
        1,
        callable_signal(),
        id.0,
        Rights::FIRE
            | Rights::RUN
            | Rights::SIGNAL
            | Rights::COMMIT
            | Rights::RENEW
            | if tiled && mode != "no_delegate" {
                Rights::DELEGATE_FRAME
            } else {
                Rights::RUN
            },
    ));
    if let Some((id, downstream)) = &downstream {
        downstream
            .borrow_mut()
            .deployer_mut()
            .switch(host.kernel_mut(), *id)
            .unwrap();
        host.kernel_mut()
            .export(
                sink_id,
                "read",
                Entry {
                    access: Access::Concurrent(1.try_into().unwrap()),
                    default: Policy::Ordered,
                    rights: Rights::ALL,
                },
            )
            .unwrap();
    }
    if denied {
        // Dynamic registrations can share a revision even though a static
        // hr-host config would reject this combination before deployment.
        register(&mut host, 3, external("unrelated"), id.0, Rights::FIRE | Rights::RUN);
    }
    let mut next = to_function(callable_signal(), sink_id, "read");
    next.target.policy = QueuePolicy::Ordered;
    host.register(
        2,
        Ring::Reactor,
        Rights::FIRE | Rights::RUN | Rights::SIGNAL | Rights::COMMIT | Rights::RENEW,
        Arc::new(next),
        NOW,
    )
    .unwrap();
    let sink = host.kernel().resolve(sink_id, "read").unwrap();
    if mode != "no_grant" {
        assert!(
            host.kernel_mut()
                .set_call_grant(recipient.lock().unwrap().unwrap(), sink, true)
        );
    }
    assert!(host.kernel_mut().set_call_grant(caller, entry, true));
    host.frames().publish(Arc::new(StoredFrame {
        id: 1,
        width: 3,
        height: 1,
        pixels: (1..=12).collect(),
        encoded: false,
        captured_us: NOW,
        sequence: 7,
        scene: 1,
        geometry: Roi::new(10, 20, 3, 1).unwrap(),
    }));
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "go".into()
            },
            NOW + 1
        ),
        1
    );
    let mut revoked = false;
    wait_condition("managed ROI reply", || {
        host.step(clock.advance(100));
        if mode == "revoke" && !revoked && seen.load(Ordering::SeqCst) == 1 {
            assert!(
                host.kernel_mut()
                    .revoke(None, caller, Rights::VIEW, |_, _, _| true)
            );
            revoked = true;
        }
        done.lock().unwrap().is_some() && (mode != "revoke" || seen.load(Ordering::SeqCst) == 2)
    });
    let answer = done.lock().unwrap().take().unwrap();
    if let Some((_, downstream)) = downstream {
        assert_eq!(answer.unwrap(), json!(42));
        downstream.borrow_mut().shutdown(&mut host);
    } else if denied {
        assert!(answer.is_err());
        let events = host.bus().snapshot(0);
        let cancelled: Vec<_> = events.iter().filter(|e|
            e.kind == EventKind::ProgramCancelled && e.data["program"] == id.0).collect();
        assert_eq!(cancelled.len(), 1);
        let refusal = cancelled[0];
        assert!(refusal.round.is_some());
        assert!(refusal.data["reason"].as_str().unwrap().contains("exclusive instance unavailable"));
        assert!(refusal.data["event"].is_u64());
        assert!(refusal.data.get("call").is_none());
        assert!(!events.iter().any(|e| e.kind == EventKind::ProgramStarted && e.data["program"] == id.0));
        assert_eq!(events.iter().filter(|e|
            e.kind == EventKind::RoundAborted && e.round == refusal.round).count(), 1);
    } else if !tiled || mode == "forward" {
        assert_eq!(answer.unwrap(), json!(true), "{mode}");
    } else {
        assert!(answer.is_err(), "{mode}: {answer:?}");
    }
    assert_eq!(
        seen.load(Ordering::SeqCst),
        if mode == "revoke" {
            2
        } else {
            u64::from(mode == "forward")
        }
    );
    if mode == "second_worker" {
        assert_eq!(probe.hits(), 0, "the same physical tile was copied twice");
    }
    if denied {
        assert_eq!(reserve.hits(), 0, "no ROI grant should have been prepared");
    } else {
        assert!((1..=2).contains(&reserve.hits()));
    }
    wait_condition("reserve refill", || reserve.ready() == 1);
    runner.borrow_mut().shutdown(&mut host);
    let _ = std::fs::remove_dir_all(root);
}
