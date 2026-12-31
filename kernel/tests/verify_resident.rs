//! T-VER1: independent black-box acceptance for the resident host loop,
//! managed programs, revocation and emergency stop.
//!
//! The cases drive a real `Host` (and, for managed programs, the real
//! `hr-host` process as well as `ManagedRunner` in process). The transport,
//! device and clock are the scripted, recording and manual doubles of
//! `host::testing` / `transport::testing`; no test opens a network, calls a
//! real model or controls a browser. Every expectation is parsed from the
//! event bus or from the files and summaries the host process writes.
//!
//! Case identifiers (`R-*`, `P-*`, `V-*`, `E-*`, `M-*`, `X-*`) match
//! `docs/VERIFY-RESIDENT.md`.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, ActRequest, DeviceMessage, DeviceRequest, Viewport},
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, ProgramRef, Protocol,
            RpmClass, SourceKind, TargetKind,
        },
        state::Status,
    },
    entries::{Access, Entry},
    host::{
        Clock, Host, HostDeps, ManualClock, MonotonicClock,
        config::HostConfig,
        preroll::{BlockRequest, PreparedBlock},
        program::{Body, EntrySpec, ProgramCtx, ProgramFn, ProgramRegistry, ProgramSpec},
        testing::{ActScript, RecordingDevice, SyntheticFrames, scene},
    },
    obs::{EventBus, EventKind, ObsEvent},
    programs::{Limits, Policy},
    security::Policy as SecurityPolicy,
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

#[path = "test_helpers/limits.rs"]
mod test_limits;

#[path = "test_helpers/security_policy.rs"]
mod test_security_policy;

use test_limits::limits;
use test_security_policy::open_policy;

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
/// Generous wall-clock bound for a loop pass, event delivery or process exit
/// on a machine that other builds are using. A broken loop never completes.
const BOUND: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// shared fixtures
// ---------------------------------------------------------------------------

fn concurrent() -> Access {
    Access::Concurrent(2.try_into().unwrap())
}

fn program_target(config: &mut TriggerConfig, id: u64, function: &str) {
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id,
        version: None,
        function: function.to_owned(),
    });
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

fn once_model() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Once;
    config.source.at_ms = Some(0);
    config.target.kind = TargetKind::Llm;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look at the screen".to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = vec!["click".to_owned(), "speak".to_owned()];
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(600_000_000);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    config
}

fn external_program(channel: &str, id: u64, function: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    program_target(&mut config, id, function);
    config.target.policy = hyperreactor_kernel::contract::config::Policy::Ordered;
    config.schedule.max_inflight = Some(8);
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config
}

fn registry_with(id: u64, entry: &str, access: Access, body: ProgramFn) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(id, limits()).entry(EntrySpec {
        name: entry.to_owned(),
        access,
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
    registry
}

fn events(bus: &EventBus, kind: EventKind) -> Vec<ObsEvent> {
    bus.snapshot(0)
        .into_iter()
        .filter(|event| event.kind == kind)
        .collect()
}

fn count(bus: &EventBus, kind: EventKind) -> usize {
    events(bus, kind).len()
}

/// Wait until `done` sees the bus, then stop the host's own handle. Nothing
/// polls the host: `run()` finds its next step by itself.
fn run_until(
    host: &mut Host,
    watchdog: Duration,
    done: impl Fn(&[ObsEvent]) -> bool + Send + 'static,
) -> bool {
    let bus = host.bus().clone();
    let stop = host.stop_handle();
    let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = reached.clone();
    let observer = std::thread::spawn(move || {
        let deadline = Instant::now() + watchdog;
        loop {
            if done(&bus.snapshot(0)) {
                flag.store(true, Ordering::SeqCst);
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        stop.stop();
    });
    host.run();
    observer.join().expect("the observer ended");
    reached.load(Ordering::SeqCst)
}

/// A manual model stream: the test sends events through the sink it holds.
#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, _req: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.sinks.lock().unwrap().push(sink);
    }
}

impl ManualTransport {
    fn sink(&self, index: usize) -> EventSink {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(sink) = self.sinks.lock().unwrap().get(index) {
                return sink.clone();
            }
            assert!(Instant::now() < deadline, "stream {index} did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn sealed(call_id: &str, name: &str, arguments: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

/// Step a host on its manual clock until `done` holds or the wall bound runs
/// out; returns whether the condition held.
fn step_until(
    host: &mut Host,
    clock: &ManualClock,
    deadline: Duration,
    mut done: impl FnMut(&Host) -> bool,
) -> bool {
    let end = Instant::now() + deadline;
    loop {
        if done(host) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        let now = clock.advance(MS);
        host.step(now);
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A model host whose transport is driven by the test and whose device
/// answers from a script. The scene is observed before the fixture returns,
/// so an effect is never refused for want of an observation.
struct ModelRig {
    host: Host,
    transport: ManualTransport,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
}

impl ModelRig {
    fn new(config: HostConfig, device: RecordingDevice, policy: SecurityPolicy) -> Self {
        Self::with_programs(config, device, policy, ProgramRegistry::new())
    }

    fn with_programs(
        mut config: HostConfig,
        device: RecordingDevice,
        policy: SecurityPolicy,
        programs: ProgramRegistry,
    ) -> Self {
        config.security.policy = policy;
        let device = Arc::new(device);
        let transport = ManualTransport::default();
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone());
        deps.programs = programs;
        deps.model = Some(Arc::new(transport.clone()) as Arc<dyn ModelTransport + Send + Sync>);
        deps.clock = clock.clone();
        let mut host = Host::new(config, deps);
        for _ in 0..500 {
            if host.scene().observed {
                break;
            }
            let now = clock.advance(MS);
            host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(host.scene().observed, "the host observed the scene");
        Self {
            host,
            transport,
            device,
            clock,
        }
    }

    fn step(&mut self) {
        let now = self.clock.advance(MS);
        self.host.step(now);
    }

    fn until(&mut self, bound: Duration, done: impl FnMut(&Host) -> bool) -> bool {
        let host = &mut self.host;
        let clock = self.clock.clone();
        step_until(host, &clock, bound, done)
    }

    fn register(&mut self, slot: usize, ring: Ring, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, ring, Rights::ALL, Arc::new(config), NOW)
            .expect("the instance is registered")
    }
}

fn model_trigger(channel: &str, actions: &[&str]) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look at the screen".to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = actions.iter().map(|name| (*name).to_owned()).collect();
    config.limits.max_fires = Some(20);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    config
}

fn fire(host: &mut Host, clock: &ManualClock, channel: &str) -> usize {
    host.deliver(
        Event::ExternalChannel {
            channel: channel.to_owned(),
        },
        clock.now(),
    )
}

fn panel_style_host(
    config: HostConfig,
    registry: ProgramRegistry,
    clock: Arc<ManualClock>,
) -> (Host, Arc<RecordingDevice>) {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    deps.clock = clock;
    let host = Host::new(config, deps);
    (host, device)
}

fn loop_config() -> HostConfig {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 8;
    config.security.policy = open_policy();
    config
}

// ===========================================================================
// R: resident loop under the real `Host::run`
// ===========================================================================

/// A clock that counts reads. `run()` reads the clock once at the top of a
/// pass and once after the step for its deadline, so the read count bounds
/// the number of passes a sleeping loop made.
struct CountingClock {
    inner: MonotonicClock,
    reads: AtomicU64,
}

impl CountingClock {
    fn new() -> Self {
        Self {
            inner: MonotonicClock::new(),
            reads: AtomicU64::new(0),
        }
    }

    fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }
}

impl Clock for CountingClock {
    fn now_us(&self) -> u64 {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.now_us()
    }
}

#[test]
fn r1_an_idle_run_does_not_busy_poll() {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(CountingClock::new());
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    let mut host = Host::new(loop_config(), deps);
    let stop = host.stop_handle();
    let watcher = std::thread::spawn(move || {
        // The window has to be real wall time; the loop is idle for all of it.
        std::thread::sleep(Duration::from_millis(250));
        stop.stop();
    });
    let started = Instant::now();
    host.run();
    let elapsed = started.elapsed();
    watcher.join().unwrap();
    assert!(
        elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(5),
        "the idle loop stayed asleep for the window and ended promptly: {elapsed:?}"
    );
    assert!(
        clock.reads() <= 30,
        "an idle resident loop does not busy-poll: {} clock reads in {elapsed:?}",
        clock.reads()
    );
    // The only scene request a fresh host makes is the first observation; the
    // stop's full release is the only other request an idle host sends.
    let requests = device.requests();
    let scenes = requests
        .iter()
        .filter(|(_, request, _)| matches!(request, DeviceRequest::Scene))
        .count();
    assert_eq!(scenes, 1, "one initial scene observation, no polling");
    assert!(
        requests.iter().all(|(_, request, _)| matches!(
            request,
            DeviceRequest::Scene | DeviceRequest::Release(_)
        )),
        "an idle host sends neither acts nor captures: {requests:?}"
    );
    assert!(host.is_estopped());
    assert_eq!(host.estop_reason(), Some("stop handle"));
}

#[test]
fn r2_a_single_external_event_self_terminates_under_run() {
    let program: ProgramFn = Arc::new(|_ctx: &mut ProgramCtx| Ok(()));
    let registry = registry_with(17, "predict", concurrent(), program);
    let clock = Arc::new(ManualClock::new(NOW));
    let mut config = loop_config();
    // run() uses its own wall clock, not the manual one; the trigger's timer
    // is irrelevant here because the event is delivered before run starts.
    config.programs.call_timeout_ms = 5_000;
    let (mut host, device) = panel_style_host(config, registry, clock);
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(external_program("work", 17, "predict")),
        NOW,
    )
    .unwrap();
    // One event, delivered before the loop starts; nothing steps the host
    // afterwards except `run()` itself.
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "work".to_owned(),
            },
            NOW + 1,
        ),
        1
    );
    let reached = run_until(&mut host, BOUND, |bus| {
        bus.iter()
            .any(|event| event.kind == EventKind::RoundFinished)
    });
    assert!(
        reached,
        "the single external event ended its round by itself"
    );
    assert_eq!(count(host.bus(), EventKind::RoundStarted), 1);
    assert_eq!(count(host.bus(), EventKind::RoundFinished), 1);
    assert_eq!(count(host.bus(), EventKind::RoundAborted), 0);
    assert_eq!(count(host.bus(), EventKind::ProgramFinished), 1);
    assert_eq!(
        device.acts().len(),
        0,
        "a program that acts on nothing never touches the device"
    );
}

#[test]
fn r3_twelve_fragments_then_a_sealed_click_commits_under_run() {
    let mut script: Vec<Step> = (0..12)
        .map(|index| Step::Event(TransportEvent::TextDelta(format!("tick {index} "))))
        .collect();
    script.push(Step::Event(sealed("c1", "click", r#"{"x":10,"y":20}"#)));
    script.push(Step::Event(TransportEvent::Completed { usage: None }));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let transport = ScriptedTransport::new(vec![script]);
    let clock = Arc::new(MonotonicClock::new());
    let mut deps = HostDeps::new(device.clone());
    deps.model = Some(Arc::new(transport) as Arc<dyn ModelTransport + Send + Sync>);
    deps.clock = clock;
    let mut host = Host::new(loop_config(), deps);
    for _ in 0..1_000 {
        if host.scene().observed {
            break;
        }
        host.step(0);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(host.scene().observed, "the host observed the scene");
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(once_model()), 0)
        .unwrap();
    let reached = run_until(&mut host, Duration::from_secs(6), |bus| {
        bus.iter()
            .any(|event| event.kind == EventKind::RoundFinished)
    });
    assert!(
        reached,
        "the stream with twelve fragments ended under run()"
    );
    assert_eq!(count(host.bus(), EventKind::RoundCommitted), 1);
    assert_eq!(count(host.bus(), EventKind::RoundFinished), 1);
    assert_eq!(count(host.bus(), EventKind::RoundAborted), 0);
    assert_eq!(
        count(host.bus(), EventKind::Other("intent.refused".to_owned())),
        0,
        "no fragment or sealed call was refused"
    );
    // The click behind the twelve fragments reached the device in the same
    // resident loop, once, and left a successful receipt.
    let acts: Vec<ActRequest> = device.acts();
    assert_eq!(acts.len(), 1, "exactly one click reached the device");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert_eq!(count(host.bus(), EventKind::EffectDispatched), 1);
    assert_eq!(count(host.bus(), EventKind::EffectApplied), 1);
    let receipts: Vec<_> = host
        .kernel()
        .receipts(handle, 0, u64::MAX)
        .cloned()
        .collect();
    assert!(
        receipts
            .iter()
            .any(|receipt| receipt.method.name() == "click" && receipt.reported_success),
        "the click left a successful receipt: {receipts:?}"
    );
}

#[test]
fn r4_a_stream_that_closes_without_a_terminal_event_settles_under_run() {
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let transport = ScriptedTransport::new(vec![vec![
        Step::Wait(Duration::from_millis(120)),
        Step::Event(TransportEvent::TextDelta("half a sentence".to_owned())),
    ]]);
    let clock = Arc::new(MonotonicClock::new());
    let mut deps = HostDeps::new(device.clone());
    deps.model = Some(Arc::new(transport) as Arc<dyn ModelTransport + Send + Sync>);
    deps.clock = clock;
    let mut host = Host::new(loop_config(), deps);
    for _ in 0..1_000 {
        if host.scene().observed {
            break;
        }
        host.step(0);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(host.scene().observed);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(once_model()), 0)
        .unwrap();
    let started = Instant::now();
    let reached = run_until(&mut host, Duration::from_secs(8), |bus| {
        bus.iter()
            .any(|event| event.kind == EventKind::RoundAborted)
    });
    assert!(
        reached,
        "closing the stream without a terminal event settled the round"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    let aborted = events(host.bus(), EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "the stream ended in exactly one abort");
    assert_eq!(count(host.bus(), EventKind::RoundFinished), 0);
    assert!(
        aborted[0].data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("without a terminal event")),
        "the abort names the closed stream: {}",
        aborted[0].data
    );
    assert!(host.llm_rounds().is_empty());
    assert!(device.acts().is_empty(), "nothing was replayed or invented");
}

#[test]
fn r5_stop_handle_stop_ends_run_promptly() {
    let clock = Arc::new(CountingClock::new());
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock;
    let mut host = Host::new(loop_config(), deps);
    let handle = host.stop_handle();
    let stopped_at = Arc::new(Mutex::new(None));
    let mark = stopped_at.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        *mark.lock().unwrap() = Some(Instant::now());
        handle.stop();
    });
    host.run();
    let returned = Instant::now();
    thread.join().unwrap();
    let stopped = stopped_at.lock().unwrap().expect("the stop was recorded");
    let after = returned.saturating_duration_since(stopped);
    assert!(
        after < Duration::from_secs(1),
        "StopHandle::stop ended run() at once: {after:?}"
    );
    assert!(host.is_estopped());
    assert_eq!(host.estop_reason(), Some("stop handle"));
    assert_eq!(device.estops(), vec!["stop handle".to_owned()]);
}

#[test]
fn r6_an_adapter_estop_reaches_a_waiting_run_without_a_deadline() {
    // A gated program keeps the host busy with no timer or deadline at all.
    let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let released = gate.clone();
    let program: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        while !released.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    });
    let registry = registry_with(17, "predict", concurrent(), program);
    let clock = Arc::new(ManualClock::new(NOW));
    let (mut host, device) = panel_style_host(loop_config(), registry, clock.clone());
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(external_program("work", 17, "predict")),
        NOW,
    )
    .unwrap();
    assert_eq!(fire(&mut host, &clock, "work"), 1);
    assert_eq!(count(host.bus(), EventKind::RoundStarted), 1);
    let pusher = device.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        pusher.push(DeviceMessage::Estop {
            reason: "probe".to_owned(),
        });
    });
    let started = Instant::now();
    host.run();
    let elapsed = started.elapsed();
    thread.join().unwrap();
    assert!(
        elapsed < Duration::from_secs(3),
        "the adapter estop reached a host with no deadline: {elapsed:?}"
    );
    assert!(host.is_estopped());
    assert_eq!(host.estop_reason(), Some("probe"));
    assert_eq!(device.estops(), vec!["probe".to_owned()]);
    // A run that leaves on the estop may still have a cooperative program to
    // settle; later steps only settle and never plan.
    assert!(
        step_until(&mut host, &clock, Duration::from_secs(5), |host| host
            .rounds()
            .is_empty()
            && !host.programs_busy()),
        "the in-flight program round settled after the estop"
    );
    assert_eq!(count(host.bus(), EventKind::RoundAborted), 1);
    assert_eq!(count(host.bus(), EventKind::RoundFinished), 0);
    assert_eq!(count(host.bus(), EventKind::ProgramCancelled), 1);
    assert!(
        events(host.bus(), EventKind::ProgramFinished)
            .iter()
            .any(|event| event.data["status"] == json!("cancelled")),
        "the program finished as cancelled"
    );
    assert_eq!(
        fire(&mut host, &clock, "work"),
        0,
        "no new round starts after an estop"
    );
    assert!(device.acts().is_empty());
    gate.store(true, Ordering::SeqCst);
}

#[test]
fn r7_a_sequential_program_loop_reuses_one_resident_worker() {
    let program: ProgramFn = Arc::new(|_ctx: &mut ProgramCtx| Ok(()));
    let registry = registry_with(17, "tick", concurrent(), program);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let clock = Arc::new(MonotonicClock::new());
    let mut config = loop_config();
    config.programs.pool_long_workers = 1;
    config.programs.call_timeout_ms = 5_000;
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    deps.clock = clock;
    let mut host = Host::new(config, deps);
    let mut trigger = periodic(0, 5);
    program_target(&mut trigger, 17, "tick");
    trigger.limits.max_fires = Some(6);
    trigger.limits.budget.rpm_class = RpmClass::Shared;
    trigger.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), 0)
        .unwrap();
    let reached = run_until(&mut host, Duration::from_secs(10), |bus| {
        bus.iter()
            .filter(|event| event.kind == EventKind::RoundFinished)
            .count()
            >= 6
    });
    assert!(reached, "six periodic program rounds finished");
    assert_eq!(count(host.bus(), EventKind::RoundAborted), 0);
    assert_eq!(count(host.bus(), EventKind::RoundFinished), 6);
    let metrics = host
        .program_pool_metrics()
        .expect("the in-process runner exposes its pool");
    assert_eq!(
        metrics.long_threads_created, 1,
        "six sequential calls created one long worker, not six threads: {metrics:?}"
    );
    assert!(
        metrics.threads_created <= 2,
        "one short worker plus one long worker: {metrics:?}"
    );
    assert!(metrics.started >= 6, "the pool ran every call: {metrics:?}");
    assert!(
        metrics.finished >= 6,
        "the pool returned every call: {metrics:?}"
    );
    host.shutdown();
    let after = host
        .program_pool_metrics()
        .expect("metrics remain readable");
    assert!(
        after.threads_exited >= 1,
        "shutting the host down reaped its pool workers: {after:?}"
    );
}

// ===========================================================================
// V: revocation
// ===========================================================================

#[test]
fn v1_a_revoke_command_on_the_stream_blocks_a_later_click_at_commit() {
    let mut rig = ModelRig::new(
        loop_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let handle = rig.register(0, Ring::System, model_trigger("a", &["click", "speak"]));
    rig.host
        .harness_mut()
        .allow(handle, handle, "hid")
        .expect("the Trigger may take its own HID away");
    assert_eq!(fire(&mut rig.host, &rig.clock, "a"), 1);
    let sink = rig.transport.sink(0);

    // First click: reached the device and was applied.
    assert!(sink.send(sealed("c1", "click", r#"{"x":10,"y":20}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::EffectApplied) == 1
        }),
        "the first click was applied"
    );
    assert_eq!(rig.device.acts().len(), 1);
    assert!(rig.host.kernel().permits(handle, Rights::HID));

    // Mid-stream management command: revoke the Trigger's own HID.
    assert!(sink.send(sealed("c2", "tg", r#"{"cmd":"revoke T1 hid"}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            !host.kernel().permits(handle, Rights::HID)
        }),
        "the revoke command executed on the open stream"
    );
    let refused_commands = events(
        &rig.host.bus(),
        EventKind::Other("intent.refused".to_owned()),
    );
    assert!(
        refused_commands
            .iter()
            .all(|event| event.data["op"] != json!("tg")),
        "the revoke command itself was accepted: {refused_commands:?}"
    );

    // A second click sealed after the revocation is queued in the kernel and
    // stopped at the dispatch point: it is never handed to the device bridge.
    assert!(sink.send(sealed("c3", "click", r#"{"x":30,"y":40}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::EffectQueued) == 2
        }),
        "the second click was sealed and queued in the kernel"
    );
    for _ in 0..10 {
        rig.step();
    }
    assert_eq!(rig.device.acts().len(), 1, "the later click was never sent");
    assert_eq!(count(&rig.host.bus(), EventKind::EffectDispatched), 1);
    assert_eq!(count(&rig.host.bus(), EventKind::EffectApplied), 1);
    let rejected = events(&rig.host.bus(), EventKind::EffectRejected);
    assert_eq!(
        rejected.len(),
        1,
        "the kernel-denied click has one terminal rejection: {rejected:?}"
    );
    let denied = &rejected[0];
    let queued = events(&rig.host.bus(), EventKind::EffectQueued);
    assert_eq!(denied.round, queued[0].round);
    assert_eq!(
        denied.data["effect_id"],
        json!(2),
        "the queued id of the later click is kept"
    );
    assert_eq!(denied.data["op"], json!("click"));
    assert!(
        denied.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("denied before dispatch")),
        "the rejection explains the kernel denial: {denied:?}"
    );
    assert!(
        denied.data.get("ticket").is_none(),
        "a job stopped before the bridge has no device ticket: {denied:?}"
    );
    assert_eq!(rig.host.bridge().stats().dispatched, 1);
    assert_eq!(rig.host.bridge().stats().denied, 0);
    assert_eq!(count(&rig.host.bus(), EventKind::EffectQueued), 2);
    assert!(!rig.host.kernel().permits(handle, Rights::HID));

    assert!(sink.send(TransportEvent::Completed { usage: None }));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::RoundFinished) == 1
        }),
        "the round committed after the rejected click"
    );
    assert_eq!(count(&rig.host.bus(), EventKind::RoundAborted), 0);
    assert_eq!(rig.device.acts().len(), 1, "nothing was replayed");
    let receipts: Vec<_> = rig
        .host
        .kernel()
        .receipts(handle, 0, u64::MAX)
        .cloned()
        .collect();
    assert_eq!(receipts.len(), 1, "only the applied click has a receipt");
    assert!(receipts[0].reported_success);
}

/// A model host with a 64x48 scene and synthetic frames, for pre-roll cases.
struct PrerollRig {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
}

impl PrerollRig {
    fn new() -> Self {
        let mut info = scene("https://example.com/app", 1, 1);
        info.viewport = Viewport {
            w: 64,
            h: 48,
            dpr: 1.0,
        };
        let device = Arc::new(RecordingDevice::new(info));
        device.set_frames(SyntheticFrames::new(64, 48).with_step(0));
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 8;
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone());
        deps.clock = clock.clone();
        Self {
            host: Host::new(config, deps),
            device,
            clock,
        }
    }

    fn step(&mut self) {
        let now = self.clock.advance(10 * MS);
        self.host.step(now);
        std::thread::sleep(Duration::from_millis(2));
    }

    fn steps(&mut self, times: usize) {
        for _ in 0..times {
            self.step();
        }
    }

    fn captures(&self) -> usize {
        self.device
            .requests()
            .iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
            .count()
    }

    fn take(&mut self, request: &BlockRequest) -> Option<PreparedBlock> {
        let mut preroll = std::mem::take(self.host.preroll_mut());
        let bus = self.host.bus().clone();
        let taken = preroll.take(self.host.kernel(), request, self.clock.now(), &bus);
        *self.host.preroll_mut() = preroll;
        taken
    }
}

fn prerecorded_trigger(first_ms: u64, period_ms: u64, preroll_ms: u64, fps: f64) -> TriggerConfig {
    let mut config = periodic(first_ms, period_ms);
    config.target.kind = TargetKind::Llm;
    config.target.program = None;
    config.capture.feeds = vec![FeedSpec {
        id: 1,
        window: FeedWindow {
            preroll_ms: Some(preroll_ms),
            fps: Some(fps),
            ..FeedWindow::default()
        },
        formats: vec!["raw".to_owned()],
        ..FeedSpec::default()
    }];
    config
}

#[test]
fn v2_kernel_revoke_view_stops_preroll_and_refuses_a_prepared_block() {
    let mut rig = PrerollRig::new();
    let handle = rig
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(prerecorded_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = rig.host.kernel().next_due_us(handle).expect("a timer");
    while rig.clock.now() < due {
        rig.step();
    }
    let mut prepared = None;
    for _ in 0..400 {
        if let Some(block) = rig
            .host
            .preroll()
            .prepared()
            .iter()
            .find(|block| block.deadline_us == due)
            .cloned()
        {
            prepared = Some(block);
            break;
        }
        rig.step();
    }
    assert!(prepared.is_some(), "a block was prepared and encoded");
    let captures = rig.captures();
    let submitted = rig.host.preroll().submitted();
    assert!(captures > 0 && submitted > 0);

    // Kernel path: the host's own Kernel::revoke takes VIEW away.
    assert!(
        rig.host
            .kernel_mut()
            .revoke(None, handle, Rights::VIEW, |_, _, _| true)
    );
    assert!(!rig.host.kernel().permits(handle, Rights::VIEW));

    // Cross the next window without the reader: nothing is captured or
    // encoded for it.
    while rig.clock.now() < due + 1_050 * MS {
        rig.step();
    }
    assert_eq!(
        rig.captures(),
        captures,
        "no capture after VIEW was revoked"
    );
    assert_eq!(
        rig.host.preroll().submitted(),
        submitted,
        "no block was submitted to the encoder after VIEW was revoked"
    );
    // The block already prepared before the revocation is not handed out.
    let request = BlockRequest {
        trigger: handle,
        version: 1,
        deadline_us: due,
        feed_id: "1".to_owned(),
        geometry: None,
        allow_unknown_geometry: false,
    };
    assert!(
        rig.take(&request).is_none(),
        "a prepared block is not served to a revoked reader"
    );
    assert!(
        events(&rig.host.bus(), EventKind::FrameMissing)
            .iter()
            .any(|event| event.data["reason"] == json!("view revoked")),
        "the refusal says why: {:?}",
        events(&rig.host.bus(), EventKind::FrameMissing)
    );
}

fn callable_trigger(id: u64, function: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(hyperreactor_kernel::contract::config::SignalSpec {
        name: "*".to_owned(),
    });
    program_target(&mut config, id, function);
    config.limits.max_fires = Some(16);
    config.limits.expires_at_us = Some(600_000_000);
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    config
}

#[test]
fn v3_a_queued_call_after_signal_revocation_is_refused_and_does_not_restore_the_grant() {
    const ANSWER: u64 = 32;
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let answer_log = log.clone();
    let answer: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        answer_log
            .lock()
            .unwrap()
            .push(format!("answer:{}", ctx.event()));
        ctx.reply(json!({"answer": 42}));
        Ok(())
    });
    let registry = registry_with(ANSWER, "answer", concurrent(), answer);
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = ModelRig::with_programs(loop_config(), device, open_policy(), registry);
    let model = rig.register(0, Ring::Reactor, model_trigger("a", &["click", "speak"]));
    let callee = rig
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(callable_trigger(ANSWER, "answer")),
            NOW,
        )
        .unwrap();
    // The callee is bound as the `any` tool: the binding is the authorization,
    // so no harness grant exists, while the host's start_call path still
    // authorizes the named entry through its call grant.
    rig.host.bind_tool_handle("any", callee);
    assert!(!rig.host.harness().has(model, callee, "signal"));
    assert!(
        matches!(
            rig.host.kernel().target(callee),
            Some(hyperreactor_kernel::triggers::Target::Function(_))
        ),
        "the callee is a named entry, so the call-grant path is exercised"
    );
    assert!(rig.host.kernel().permits(model, Rights::SIGNAL));

    assert_eq!(fire(&mut rig.host, &rig.clock, "a"), 1);
    let sink = rig.transport.sink(0);
    // First effect stays held at the device, so the barrier keeps the call
    // queued behind it.
    assert!(sink.send(sealed("c1", "click", r#"{"x":1,"y":2}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::EffectDispatched) == 1
        }),
        "the first click reached the device"
    );
    assert_eq!(rig.device.acts().len(), 1);
    assert_eq!(rig.device.held(), 1);
    assert!(sink.send(sealed("c2", "wait", r#"{"ms":10}"#)));
    assert!(sink.send(sealed("c3", "any", r#"{"ids":[1,2],"count":1}"#)));
    for _ in 0..3 {
        rig.step();
    }
    assert!(
        events(&rig.host.bus(), EventKind::ProgramEnqueued)
            .iter()
            .all(|event| event.data["program"] != json!(ANSWER)),
        "the call is still queued behind the barrier"
    );
    assert!(log.lock().unwrap().is_empty());

    // Revocation while the call is queued: SIGNAL goes, and the grant with it.
    assert!(
        rig.host
            .kernel_mut()
            .revoke(None, model, Rights::SIGNAL, |_, _, _| true)
    );
    assert!(!rig.host.kernel().permits(model, Rights::SIGNAL));
    assert!(
        !rig.host.harness().has(model, callee, "signal"),
        "there was no harness grant to begin with"
    );

    assert!(sink.send(TransportEvent::Completed { usage: None }));
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::RoundFinished) == 1
        }),
        "the round finished after the barrier released"
    );
    assert_eq!(count(&rig.host.bus(), EventKind::RoundAborted), 0);
    let refused = events(
        &rig.host.bus(),
        EventKind::Other("intent.refused".to_owned()),
    );
    assert!(
        refused.iter().any(|event| event.data["op"] == json!("any")),
        "the queued selector call was refused: {refused:?}"
    );
    assert!(
        events(&rig.host.bus(), EventKind::ProgramEnqueued)
            .iter()
            .all(|event| event.data["program"] != json!(ANSWER)),
        "no child round was enqueued for the refused call"
    );
    assert!(log.lock().unwrap().is_empty(), "the callee never ran");
    assert!(!rig.host.kernel().permits(model, Rights::SIGNAL));
    assert!(
        !rig.host.harness().has(model, callee, "signal"),
        "the refused call did not restore a grant"
    );
}

// ===========================================================================
// E: emergency stop
// ===========================================================================

#[test]
fn e1_estop_withdraws_unstarted_acts_releases_held_keys_and_stops_dispatch() {
    let mut rig = ModelRig::new(
        loop_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let _handle = rig.register(
        0,
        Ring::Reactor,
        model_trigger("a", &["click", "hold_key", "speak"]),
    );
    assert_eq!(fire(&mut rig.host, &rig.clock, "a"), 1);
    let sink = rig.transport.sink(0);

    // A held key is already applied: the bridge records what it holds.
    assert!(sink.send(sealed("c1", "hold_key", r#"{"text":"Shift"}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::EffectApplied) == 1
        }),
        "the held key was applied"
    );
    assert_eq!(rig.device.acts().len(), 1);
    assert_eq!(rig.device.acts()[0].op, ActOp::HoldKey);

    // Two clicks on the same control: the first reaches the device and is
    // held; the second stays queued in the kernel and never starts.
    rig.device.hold_acts(true);
    assert!(sink.send(sealed("c2", "click", r#"{"x":10,"y":20}"#)));
    assert!(sink.send(sealed("c3", "click", r#"{"x":11,"y":21}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::EffectDispatched) == 2
        }),
        "the first click was dispatched"
    );
    for _ in 0..5 {
        rig.step();
    }
    assert_eq!(rig.device.acts().len(), 2, "the second click did not start");
    assert_eq!(
        rig.device.held(),
        1,
        "the first click is held at the device"
    );
    let second_ticket = rig
        .device
        .requests()
        .into_iter()
        .filter(|(_, request, _)| matches!(request, DeviceRequest::Act(_)))
        .nth(1)
        .expect("the click ticket")
        .0;

    rig.host.estop("manual stop");
    assert!(rig.host.is_estopped());
    assert_eq!(rig.host.estop_reason(), Some("manual stop"));
    // Nothing new starts after the stop, even when another intent and another
    // event arrive while the stop settles.
    let _ = sink.send(sealed("c4", "click", r#"{"x":12,"y":22}"#));
    assert_eq!(fire(&mut rig.host, &rig.clock, "a"), 0);
    let host = &mut rig.host;
    let clock = rig.clock.clone();
    assert!(
        step_until(host, &clock, Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::RoundAborted) == 1
                && host.rounds().is_empty()
                && host.llm_rounds().is_empty()
        }),
        "the stopped round settled"
    );
    // The pending click was withdrawn, the held key released and the adapter
    // was told to stop, once.
    assert!(
        rig.device
            .cancels()
            .iter()
            .flatten()
            .any(|ticket| *ticket == second_ticket),
        "the pending click was withdrawn: {:?}",
        rig.device.cancels()
    );
    assert_eq!(rig.device.estops(), vec!["manual stop".to_owned()]);
    let requests = rig.device.requests();
    let releases: Vec<_> = requests
        .iter()
        .filter_map(|(_, request, _)| match request {
            DeviceRequest::Release(release) => Some(release),
            _ => None,
        })
        .collect();
    assert!(
        releases
            .iter()
            .any(|release| release.keys.is_none() && release.buttons.is_none()),
        "a full release reached the device: {releases:?}"
    );
    assert_eq!(
        rig.device.acts().len(),
        2,
        "the unstarted click was never sent"
    );

    assert_eq!(rig.device.acts().len(), 2, "no act after the estop");
    assert_eq!(count(&rig.host.bus(), EventKind::EffectDispatched), 2);
    assert_eq!(count(&rig.host.bus(), EventKind::RoundAborted), 1);
    assert_eq!(count(&rig.host.bus(), EventKind::RoundFinished), 0);
    assert!(rig.host.rounds().is_empty());
    assert!(rig.host.llm_rounds().is_empty());
}

#[test]
fn e2_an_uncertain_receipt_is_never_replayed_after_estop() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.script([ActScript::uncertain("the device lost the receipt")]);
    let mut rig = ModelRig::new(loop_config(), device, open_policy());
    let handle = rig.register(0, Ring::Reactor, model_trigger("a", &["click", "speak"]));
    assert_eq!(fire(&mut rig.host, &rig.clock, "a"), 1);
    let sink = rig.transport.sink(0);
    assert!(sink.send(sealed("c1", "click", r#"{"x":10,"y":20}"#)));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::EffectUncertain) == 1
        }),
        "the uncertain receipt was recorded"
    );
    assert_eq!(rig.device.acts().len(), 1);
    assert_eq!(count(&rig.host.bus(), EventKind::EffectApplied), 0);
    let receipts: Vec<_> = rig
        .host
        .kernel()
        .receipts(handle, 0, u64::MAX)
        .cloned()
        .collect();
    assert_eq!(receipts.len(), 1);
    assert!(!receipts[0].reported_success, "uncertain is not success");

    assert!(sink.send(TransportEvent::Completed { usage: None }));
    assert!(
        rig.until(Duration::from_secs(5), |host| {
            count(host.bus(), EventKind::RoundFinished) == 1
        }),
        "the round committed with its uncertain receipt"
    );
    rig.host.estop("after uncertain");
    for _ in 0..20 {
        rig.step();
    }
    assert_eq!(
        rig.device.acts().len(),
        1,
        "the uncertain act was not replayed"
    );
    assert_eq!(count(&rig.host.bus(), EventKind::EffectUncertain), 1);
    assert_eq!(count(&rig.host.bus(), EventKind::EffectApplied), 0);
    assert_eq!(count(&rig.host.bus(), EventKind::EffectDispatched), 1);
    let receipts: Vec<_> = rig
        .host
        .kernel()
        .receipts(handle, 0, u64::MAX)
        .cloned()
        .collect();
    assert_eq!(receipts.len(), 1, "no second receipt was invented");
}

#[test]
fn e3_steps_after_estop_plan_no_capture_and_publish_no_frame() {
    let mut rig = PrerollRig::new();
    let _handle = rig
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(prerecorded_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let mut captured = false;
    for _ in 0..100 {
        if rig.captures() > 0 {
            captured = true;
            break;
        }
        rig.step();
    }
    assert!(captured, "live pre-roll planned captures before the stop");
    assert!(rig.host.preroll().planned() > 0);
    let captures = rig.captures();
    let frames_before = rig.host.frames().latest().map(|frame| frame.id);

    rig.host.estop("probe");
    assert!(rig.host.is_estopped());
    rig.steps(100);
    assert_eq!(
        rig.captures(),
        captures,
        "no capture is planned after an emergency stop"
    );
    assert_eq!(rig.host.preroll().planned(), 0, "the plans were cleared");
    assert!(
        rig.host.preroll().prepared().is_empty(),
        "no block stays prepared"
    );
    assert_eq!(
        rig.host.frames().latest().map(|frame| frame.id),
        frames_before,
        "no frame is published after the stop"
    );
    assert_eq!(count(&rig.host.bus(), EventKind::RoundStarted), 0);
    assert_eq!(
        rig.host.deliver(
            Event::ExternalChannel {
                channel: "a".to_owned(),
            },
            rig.clock.now() + 1,
        ),
        0
    );
}

#[test]
fn e4_an_estopped_host_stays_stopped_and_recovery_needs_a_fresh_host() {
    let program: ProgramFn = Arc::new(|_ctx: &mut ProgramCtx| Ok(()));
    let clock = Arc::new(ManualClock::new(NOW));
    let (mut host, _device) = panel_style_host(
        loop_config(),
        registry_with(17, "predict", concurrent(), program.clone()),
        clock.clone(),
    );
    host.register(
        0,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(external_program("work", 17, "predict")),
        NOW,
    )
    .unwrap();
    assert_eq!(fire(&mut host, &clock, "work"), 1);
    assert!(step_until(
        &mut host,
        &clock,
        Duration::from_secs(5),
        |host| { count(host.bus(), EventKind::RoundFinished) == 1 }
    ));
    host.estop("panel: first");
    assert_eq!(host.estop_reason(), Some("panel: first"));
    host.estop("panel: second");
    assert_eq!(
        host.estop_reason(),
        Some("panel: first"),
        "a second estop does not rewrite the first reason"
    );
    // Registering another Trigger and delivering an event cannot revive it.
    let _ = host.register(
        1,
        Ring::Reactor,
        Rights::ALL,
        Arc::new(external_program("more", 17, "predict")),
        clock.now(),
    );
    assert_eq!(fire(&mut host, &clock, "work"), 0);
    assert_eq!(fire(&mut host, &clock, "more"), 0);
    for _ in 0..10 {
        let now = clock.advance(MS);
        assert_eq!(host.step(now), 0);
    }
    assert_eq!(count(host.bus(), EventKind::RoundStarted), 1);
    assert!(host.is_estopped());
    assert!(host.rounds().is_empty());

    // Recovery is a new host: the fresh one runs a round.
    let (mut fresh, _device) = panel_style_host(
        loop_config(),
        registry_with(17, "predict", concurrent(), program),
        clock.clone(),
    );
    fresh
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(external_program("work", 17, "predict")),
            clock.now(),
        )
        .unwrap();
    assert_eq!(fire(&mut fresh, &clock, "work"), 1);
    assert!(step_until(
        &mut fresh,
        &clock,
        Duration::from_secs(5),
        |host| { count(host.bus(), EventKind::RoundFinished) == 1 }
    ));
    assert!(!fresh.is_estopped());
    assert!(host.is_estopped(), "the old host stayed stopped");
}

// ===========================================================================
// shared fixtures for the managed tests: temporary trees and workers
// ===========================================================================

/// A unique directory under the private build target. It is removed with
/// retries on drop; a worker or compiler still holding a file makes that
/// visible instead of silently passing.
struct TempTree {
    path: PathBuf,
}

impl TempTree {
    fn new(kind: &str, tag: &str) -> Self {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the system clock is after the epoch")
            .as_nanos();
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("verify-resident")
            .join(kind)
            .join(format!("{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create the temporary root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn remove(&self) {
        let mut last = None;
        for _ in 0..120 {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(error) => {
                    last = Some(error);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        let left: Vec<String> = std::fs::read_dir(&self.path)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        panic!(
            "the temporary tree {} could not be removed (left: {left:?}): {last:?}",
            self.path.display()
        );
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A managed worker that answers every call at once.
#[cfg(windows)]
const WORKER_FAST: &str = r#"use std::io::{self,BufRead,Write};
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(n)=line.parse::<u32>() else {break;};
        writeln!(out,"idle:{}",n).unwrap();
        out.flush().unwrap();
    }
}
"#;

/// A managed worker that answers every call after a delay.
#[cfg(windows)]
const WORKER_SLOW_300: &str = r#"use std::io::{self,BufRead,Write};
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(n)=line.parse::<u32>() else {break;};
        std::thread::sleep(Duration::from_millis(300));
        writeln!(out,"slow:{}",n).unwrap();
        out.flush().unwrap();
    }
}
"#;

/// A managed worker that never answers a call.
#[cfg(windows)]
const WORKER_SILENT: &str = r#"use std::io::{self,BufRead,Write};
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        loop { std::thread::sleep(Duration::from_secs(3600)); }
    }
}
"#;

/// A managed worker that exits shortly after receiving its first call. The
/// delay lets the test queue all of its calls before the crash is observed,
/// so the dropped queue has a determinate depth.
#[cfg(windows)]
const WORKER_CRASH: &str = r#"use std::io::{self,BufRead,Write};
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(_n)=line.parse::<u32>() else {break;};
        std::thread::sleep(Duration::from_millis(500));
        std::process::exit(3);
    }
}
"#;

// ===========================================================================
// M: managed programs through ManagedRunner inside a real Host
// ===========================================================================

#[cfg(windows)]
mod managed_in_process {
    use super::*;
    use hyperreactor_kernel::{
        host::{program::ManagedRunner, round::RoundId},
        managed::{
            CallId, DeployPolicy, Deployer, IsolateReason, Phase, Report, Runtime, SubmissionId,
            TrustLevel,
        },
    };
    use std::collections::VecDeque;

    const MANAGED: u64 = 1 << 32;
    const POLL_US: u64 = 5_000;
    const DEPLOY_BOUND: Duration = Duration::from_secs(120);

    struct OpenRound {
        id: RoundId,
        source: Handle,
        since: u64,
        exclusive: bool,
        call: Option<CallId>,
        cancelling: bool,
    }

    /// The host-side glue of a managed runner: adopt the rounds the host
    /// queued, let the deployer dequeue, pump reports once per step and end
    /// each round on the report that names its call. This mirrors the
    /// `hr-host` managed runner so the in-process cases exercise the same
    /// `ManagedRunner`/`Deployer` contract as the real process.
    struct ManagedProbe {
        runner: Arc<Mutex<ManagedRunner>>,
        program: u64,
        open: VecDeque<OpenRound>,
        deadline_us: u64,
        now: u64,
        reports: Arc<Mutex<Vec<Report>>>,
    }

    impl ManagedProbe {
        fn new(
            runner: Arc<Mutex<ManagedRunner>>,
            program: u64,
            deadline_us: u64,
            reports: Arc<Mutex<Vec<Report>>>,
        ) -> Self {
            Self {
                runner,
                program,
                open: VecDeque::new(),
                deadline_us,
                now: 0,
                reports,
            }
        }

        fn adopt(&mut self, host: &mut Host, now: u64) {
            let ids: Vec<RoundId> = host
                .rounds()
                .iter()
                .filter(|round| round.target.program_id() == Some(self.program))
                .map(|round| round.id)
                .collect();
            for id in ids {
                if let Some(round) = host.forget_round(id) {
                    host.forget_queued_round(id);
                    host.forget_exclusive_pending(id);
                    self.open.push_back(OpenRound {
                        id,
                        source: round.source,
                        since: now,
                        exclusive: round.exclusive,
                        call: None,
                        cancelling: false,
                    });
                }
            }
        }

        fn end(
            &mut self,
            host: &mut Host,
            now: u64,
            round: OpenRound,
            finished: bool,
            reason: &str,
        ) {
            let (kind, data) = if finished {
                (EventKind::RoundFinished, json!({"outcome": "Continued"}))
            } else {
                (EventKind::RoundAborted, json!({"reason": reason}))
            };
            host.bus()
                .emit(now, kind, Some(round.source), Some(round.id.get()), data);
        }

        fn end_call(
            &mut self,
            host: &mut Host,
            now: u64,
            call: CallId,
            finished: bool,
            reason: &str,
        ) {
            let Some(index) = self.open.iter().position(|round| round.call == Some(call)) else {
                return;
            };
            if let Some(round) = self.open.remove(index) {
                let reason = if round.cancelling { "deadline" } else { reason };
                self.end(host, now, round, finished, reason);
            }
        }

        fn end_pending_front(&mut self, host: &mut Host, now: u64, count: usize, reason: &str) {
            let mut left = count;
            let mut kept = VecDeque::with_capacity(self.open.len());
            for round in std::mem::take(&mut self.open) {
                if left > 0 && round.call.is_none() {
                    left -= 1;
                    self.end(host, now, round, false, reason);
                } else {
                    kept.push_back(round);
                }
            }
            self.open = kept;
        }

        fn end_all(&mut self, host: &mut Host, now: u64, reason: &str) {
            while let Some(round) = self.open.pop_front() {
                self.end(host, now, round, false, reason);
            }
        }
    }

    impl hyperreactor_kernel::host::program::ProgramRunner for ManagedProbe {
        fn programs(&self) -> Vec<u64> {
            self.runner.lock().unwrap().programs()
        }

        fn poll(&mut self, host: &mut Host, now: u64) {
            self.now = now;
            self.adopt(host, now);
            let mut dropped = 0usize;
            let call = {
                let mut runner = self.runner.lock().unwrap();
                runner
                    .deployer_mut()
                    .next(host.kernel_mut(), now, |_event| dropped += 1)
            };
            if dropped > 0 {
                self.end_pending_front(host, now, dropped, "dropped from the lane");
            }
            if let Some(call) = call {
                let mut dispatched = None;
                let mut exclusive = false;
                if let Some(round) = self.open.iter_mut().find(|round| round.call.is_none()) {
                    round.call = Some(call);
                    dispatched = Some(round.id.get());
                    exclusive = round.exclusive;
                }
                if exclusive {
                    let mut runner = self.runner.lock().unwrap();
                    let _ = runner
                        .deployer_mut()
                        .bind_exclusive(host.kernel_mut(), call);
                }
                host.bus().emit(
                    now,
                    EventKind::ProgramStarted,
                    None,
                    dispatched,
                    json!({"program": self.program, "call": call.0}),
                );
            }
            let reports = {
                let mut runner = self.runner.lock().unwrap();
                runner.deployer_mut().pump(host.kernel_mut())
            };
            for report in reports {
                self.reports.lock().unwrap().push(report.clone());
                let kind = match &report {
                    Report::Completed { .. } => EventKind::ProgramFinished,
                    Report::CallIsolated { .. } | Report::QueueDropped { .. } => {
                        EventKind::ProgramCancelled
                    }
                    _ => EventKind::ProgramFinished,
                };
                host.bus().emit(
                    now,
                    kind,
                    None,
                    None,
                    json!({"report": format!("{report:?}")}),
                );
                match &report {
                    Report::Completed { call, .. } => self.end_call(host, now, *call, true, ""),
                    Report::CallIsolated { call, reason, .. } => {
                        self.end_call(host, now, *call, false, &format!("{reason:?}"))
                    }
                    Report::QueueDropped { calls, .. } => {
                        self.end_pending_front(host, now, *calls, "dropped from the lane")
                    }
                    Report::Crashed { .. }
                    | Report::Terminated { .. }
                    | Report::Hung { .. }
                    | Report::Fault { .. }
                    | Report::DeployFailed { .. }
                    | Report::DeployCancelled { .. } => {
                        self.end_all(host, now, &format!("{report:?}"))
                    }
                    _ => {}
                }
            }
            let inflight = {
                let runner = self.runner.lock().unwrap();
                runner
                    .deployer()
                    .status(SubmissionId(self.program))
                    .map_or(0, |status| status.inflight)
            };
            if call.is_none() && dropped == 0 && inflight == 0 && !self.open.is_empty() {
                self.end_all(host, now, "dropped from the lane");
            }
            let deadline = self.deadline_us;
            let due: Vec<CallId> = self
                .open
                .iter_mut()
                .filter_map(|round| {
                    let call = round.call?;
                    if !round.cancelling && now.saturating_sub(round.since) >= deadline {
                        round.cancelling = true;
                        Some(call)
                    } else {
                        None
                    }
                })
                .collect();
            for call in due {
                let mut runner = self.runner.lock().unwrap();
                runner.deployer_mut().cancel(host.kernel_mut(), call);
            }
        }

        fn cancel_all(&mut self, host: &mut Host, reason: &str) {
            let now = host.now();
            self.end_all(host, now, reason);
            let mut runner = self.runner.lock().unwrap();
            hyperreactor_kernel::host::program::ProgramRunner::cancel_all(
                &mut *runner,
                host,
                reason,
            );
        }

        fn busy(&self) -> bool {
            self.runner.lock().unwrap().busy()
        }

        fn next_deadline_us(&self) -> Option<u64> {
            (!self.open.is_empty()).then(|| self.now.saturating_add(POLL_US))
        }

        fn shutdown(&mut self, host: &mut Host) {
            let now = host.now();
            self.end_all(host, now, "shutdown");
            let mut runner = self.runner.lock().unwrap();
            hyperreactor_kernel::host::program::ProgramRunner::shutdown(&mut *runner, host);
        }
    }

    struct ManagedRig {
        host: Option<Host>,
        runner: Arc<Mutex<ManagedRunner>>,
        reports: Arc<Mutex<Vec<Report>>>,
        id: SubmissionId,
        _device: Arc<RecordingDevice>,
        clock: Arc<ManualClock>,
        root: TempTree,
    }

    impl ManagedRig {
        fn build(
            tag: &str,
            source: &str,
            concurrency: usize,
            tweak_config: impl FnOnce(&mut HostConfig),
            tweak_policy: impl FnOnce(&mut DeployPolicy),
        ) -> Self {
            let root = TempTree::new("managed", tag);
            let target = root.path().join("deploy");
            let mut policy = DeployPolicy::default();
            policy.watchdog.call_timeout = Duration::from_secs(30);
            policy.watchdog.hang_grace = Some(Duration::from_secs(30));
            tweak_policy(&mut policy);
            let ceiling = Limits {
                concurrency: concurrency.try_into().unwrap(),
                pending_per_trigger: 8.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            };
            let mut deployer =
                Deployer::new(&target, ceiling, Runtime::TrustedLowIntegrity, MANAGED)
                    .expect("the deployer starts")
                    .with_policy(policy);
            let id = deployer
                .submit(source, "rust", ceiling, TrustLevel::Trusted)
                .expect("the trusted worker is accepted");
            let status = deployer.wait(id, DEPLOY_BOUND).expect("the worker deploys");
            assert_eq!(
                status.phase,
                Phase::Ready,
                "deploy failed: {}",
                status.detail
            );

            let runner = Arc::new(Mutex::new(ManagedRunner::new(deployer)));
            let reports = Arc::new(Mutex::new(Vec::new()));
            let mut config = loop_config();
            config.concurrency.slots = 8;
            tweak_config(&mut config);
            let deadline_us = match config.programs.call_timeout_ms {
                0 => 30_000_000,
                ms => ms.saturating_mul(MS),
            };
            let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
            let clock = Arc::new(ManualClock::new(NOW));
            let mut deps = HostDeps::new(device.clone());
            deps.clock = clock.clone();
            deps.runners.push(Box::new(ManagedProbe::new(
                runner.clone(),
                MANAGED,
                deadline_us,
                reports.clone(),
            )));
            let mut host = Host::new(config, deps);
            {
                let mut r = runner.lock().unwrap();
                r.deployer_mut()
                    .switch(host.kernel_mut(), id)
                    .expect("the deployed version activates");
            }
            assert!(
                host.kernel_mut()
                    .export(
                        MANAGED,
                        "run",
                        Entry {
                            access: Access::Concurrent(concurrency.try_into().unwrap()),
                            default: Policy::Ordered,
                            rights: Rights::ALL,
                        },
                    )
                    .is_some(),
                "the managed function is exportable"
            );
            Self {
                host: Some(host),
                runner,
                reports,
                id,
                _device: device,
                clock,
                root,
            }
        }

        fn host(&mut self) -> &mut Host {
            self.host.as_mut().expect("the host is alive")
        }

        fn register(&mut self, slot: usize, channel: &str) -> Handle {
            let mut config = external_program(channel, MANAGED, "run");
            config.schedule.max_inflight = Some(4);
            config.limits.max_fires = None;
            let now = self.clock.now();
            self.host()
                .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), now)
                .expect("the managed Trigger registers")
        }

        fn deliver(&mut self, channel: &str) -> usize {
            let now = self.clock.now();
            self.host().deliver(
                Event::ExternalChannel {
                    channel: channel.to_owned(),
                },
                now,
            )
        }

        fn step(&mut self) {
            let now = self.clock.advance(5 * MS);
            self.host().step(now);
        }

        fn until(
            &mut self,
            bound: Duration,
            mut done: impl FnMut(&Host, &[Report]) -> bool,
        ) -> bool {
            let end = Instant::now() + bound;
            loop {
                {
                    let host = self.host.as_ref().expect("the host is alive");
                    let reports = self.reports.lock().unwrap();
                    if done(host, &reports) {
                        return true;
                    }
                }
                if Instant::now() >= end {
                    return false;
                }
                self.step();
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        fn reports(&self) -> Vec<Report> {
            self.reports.lock().unwrap().clone()
        }

        fn finish(mut self) {
            if let Some(mut host) = self.host.take() {
                host.shutdown();
                drop(host);
            }
            // Dropping the runner releases its deployer and any worker handle.
            let _ = Arc::try_unwrap(self.runner).ok();
            self.root.remove();
        }
    }

    /// Every round that has a terminal event has exactly one.
    fn assert_one_terminal_per_round(host: &Host, expected: &[u64], killed: bool) {
        let mut terminals: HashMap<u64, Vec<EventKind>> = HashMap::new();
        for event in host.bus().snapshot(0) {
            if matches!(
                event.kind,
                EventKind::RoundFinished | EventKind::RoundAborted
            ) {
                if let Some(id) = event.round {
                    terminals.entry(id).or_default().push(event.kind.clone());
                }
            }
        }
        for id in expected {
            let kinds = terminals
                .get(id)
                .unwrap_or_else(|| panic!("round {id} has no terminal event: {terminals:?}"));
            assert_eq!(kinds.len(), 1, "round {id} ended once: {kinds:?}");
            if killed {
                assert_eq!(kinds[0], EventKind::RoundAborted, "round {id} aborted once");
            }
        }
        let _ = host;
    }

    fn round_ids(host: &Host) -> Vec<u64> {
        let mut ids: Vec<u64> = events(host.bus(), EventKind::RoundStarted)
            .iter()
            .filter_map(|event| event.round)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    #[test]
    fn m1_a_fast_managed_round_completes_once_and_its_report_is_not_swallowed() {
        let mut rig = ManagedRig::build("m1", WORKER_FAST, 4, |_| {}, |_| {});
        let _handle = rig.register(0, "work");
        assert_eq!(rig.deliver("work"), 1);
        // The worker answers at once. Let the answer arrive, then give the
        // host exactly one step: the report that is already in the deployer's
        // queue must end the round in that step, not be swallowed by the
        // runner's own dequeue.
        std::thread::sleep(Duration::from_millis(300));
        rig.step();
        assert_eq!(
            count(rig.host.as_ref().unwrap().bus(), EventKind::ProgramStarted),
            1,
            "one call was dispatched"
        );
        assert_eq!(
            count(rig.host.as_ref().unwrap().bus(), EventKind::RoundFinished),
            1,
            "the report ready before the step ended its round in that step"
        );
        assert_eq!(
            count(rig.host.as_ref().unwrap().bus(), EventKind::RoundAborted),
            0
        );
        let reports = rig.reports();
        assert_eq!(
            reports
                .iter()
                .filter(|report| matches!(report, Report::Completed { .. }))
                .count(),
            1,
            "one Completed report: {reports:?}"
        );
        assert!(
            events(rig.host.as_ref().unwrap().bus(), EventKind::ProgramFinished)
                .iter()
                .any(|event| event.data["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("Completed"))),
            "the report is on the bus"
        );
        // A second call ends once as well.
        assert_eq!(rig.deliver("work"), 1);
        assert!(
            rig.until(Duration::from_secs(5), |host, _| {
                count(host.bus(), EventKind::RoundFinished) == 2
            }),
            "the second round finished"
        );
        let host = rig.host.as_ref().unwrap();
        assert_eq!(count(host.bus(), EventKind::RoundFinished), 2);
        assert_eq!(count(host.bus(), EventKind::RoundAborted), 0);
        assert_eq!(
            rig.reports()
                .iter()
                .filter(|report| matches!(report, Report::Completed { .. }))
                .count(),
            2
        );
        assert!(host.rounds().is_empty());
        assert!(!host.programs_busy(), "nothing is in flight");
        let ids = round_ids(host);
        assert_eq!(ids.len(), 2);
        assert_one_terminal_per_round(host, &ids, false);
        rig.finish();
    }

    #[test]
    fn m2_a_silent_managed_call_is_isolated_after_call_timeout_ms() {
        let mut rig = ManagedRig::build(
            "m2",
            WORKER_SILENT,
            4,
            |config| config.programs.call_timeout_ms = 400,
            |_| {},
        );
        let _handle = rig.register(0, "work");
        let started = Instant::now();
        let fired_at = rig.clock.now();
        assert_eq!(rig.deliver("work"), 1);
        assert!(
            rig.until(Duration::from_secs(10), |host, _| {
                count(host.bus(), EventKind::RoundAborted) == 1
            }),
            "the silent call was isolated at the deadline"
        );
        let elapsed = started.elapsed();
        let fired_for = rig.clock.now().saturating_sub(fired_at);
        assert!(
            fired_for >= 400 * MS,
            "the call was isolated before call_timeout_ms on the host clock: {fired_for} us"
        );
        assert!(
            fired_for < 3_000 * MS,
            "the host clock moved only about one deadline: {fired_for} us"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "the isolation was bounded: {elapsed:?}"
        );
        let host = rig.host.as_ref().unwrap();
        assert_eq!(count(host.bus(), EventKind::RoundFinished), 0);
        let aborted = events(host.bus(), EventKind::RoundAborted);
        assert_eq!(aborted.len(), 1);
        assert_eq!(aborted[0].data["reason"], json!("deadline"));
        let reports = rig.reports();
        let isolated: Vec<&Report> = reports
            .iter()
            .filter(|report| {
                matches!(
                    report,
                    Report::CallIsolated {
                        reason: IsolateReason::Cancelled,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(
            isolated.len(),
            1,
            "one CallIsolated(Cancelled) report: {reports:?}"
        );
        assert!(
            events(host.bus(), EventKind::ProgramCancelled)
                .iter()
                .any(|event| event.data["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("CallIsolated"))),
            "the isolation report is on the bus"
        );
        let ids = round_ids(host);
        assert_eq!(ids.len(), 1);
        assert_one_terminal_per_round(host, &ids, true);
        assert!(host.rounds().is_empty());
        let status = rig
            .runner
            .lock()
            .unwrap()
            .deployer()
            .status(rig.id)
            .expect("the version status");
        assert_eq!(status.phase, Phase::Active, "the shared worker stayed up");
        assert_eq!(status.inflight, 0);
        rig.finish();
    }

    #[test]
    fn m3_hard_stopped_managed_calls_are_dropped_and_each_round_ends_once() {
        // One call fits in the worker; two more stay queued in the kernel.
        let mut rig = ManagedRig::build("m3", WORKER_SILENT, 1, |_| {}, |_| {});
        let _handle = rig.register(0, "work");
        for _ in 0..3 {
            assert_eq!(rig.deliver("work"), 1);
        }
        rig.step();
        assert_eq!(
            count(rig.host.as_ref().unwrap().bus(), EventKind::ProgramStarted),
            1,
            "one call is in the worker, two wait in the lane"
        );
        {
            let mut runner = rig.runner.lock().unwrap();
            let host = rig.host.as_mut().unwrap();
            assert!(runner.deployer_mut().hard_stop(host.kernel_mut(), rig.id));
        }
        assert!(
            rig.until(Duration::from_secs(10), |host, reports| {
                count(host.bus(), EventKind::RoundAborted) == 3
                    && reports
                        .iter()
                        .any(|report| matches!(report, Report::Terminated { .. }))
                    && host.rounds().is_empty()
            }),
            "the hard stop ended the in-flight and queued rounds"
        );
        let host = rig.host.as_ref().unwrap();
        assert_eq!(count(host.bus(), EventKind::RoundFinished), 0);
        assert_eq!(count(host.bus(), EventKind::RoundAborted), 3);
        let reports = rig.reports();
        let dropped: Vec<&Report> = reports
            .iter()
            .filter(|report| matches!(report, Report::QueueDropped { calls: 2, .. }))
            .collect();
        assert_eq!(
            dropped.len(),
            1,
            "one QueueDropped report for the two queued calls: {reports:?}"
        );
        assert_eq!(
            reports
                .iter()
                .filter(|report| matches!(report, Report::Terminated { .. }))
                .count(),
            1,
            "one Terminated report: {reports:?}"
        );
        assert_eq!(
            events(host.bus(), EventKind::ProgramCancelled)
                .iter()
                .filter(|event| event.data["report"]
                    .as_str()
                    .is_some_and(|report| report.starts_with("QueueDropped")))
                .count(),
            1,
            "the dropped queue is reported on the bus"
        );
        let ids = round_ids(host);
        assert_eq!(ids.len(), 3);
        assert_one_terminal_per_round(host, &ids, true);
        // The two queued calls ended from the dropped queue, the in-flight
        // one from the terminated worker; no round changed its terminal kind.
        let reasons: Vec<String> = events(host.bus(), EventKind::RoundAborted)
            .iter()
            .filter_map(|event| event.data["reason"].as_str().map(str::to_owned))
            .collect();
        let dropped_count = reasons
            .iter()
            .filter(|reason| reason.as_str() == "dropped from the lane")
            .count();
        let terminated_count = reasons
            .iter()
            .filter(|reason| reason.starts_with("Terminated"))
            .count();
        // The two queued calls end from the dropped queue. The in-flight call
        // ends either from the termination report or from the lost-turn check
        // that notices the lane is empty while the exit is still unconfirmed.
        assert!(dropped_count >= 2, "{reasons:?}");
        assert_eq!(dropped_count + terminated_count, 3, "{reasons:?}");
        rig.finish();
    }

    #[test]
    fn m4_a_crashed_managed_worker_loses_its_queued_and_in_flight_rounds_once() {
        let mut rig = ManagedRig::build("m4", WORKER_CRASH, 1, |_| {}, |_| {});
        let _handle = rig.register(0, "work");
        for _ in 0..3 {
            assert_eq!(rig.deliver("work"), 1);
        }
        assert!(
            rig.until(Duration::from_secs(15), |host, reports| {
                count(host.bus(), EventKind::RoundAborted) == 3
                    && reports
                        .iter()
                        .any(|report| matches!(report, Report::Crashed { .. }))
            }),
            "the crashed worker ended every round once"
        );
        let host = rig.host.as_ref().unwrap();
        assert_eq!(count(host.bus(), EventKind::RoundFinished), 0);
        assert_eq!(count(host.bus(), EventKind::RoundAborted), 3);
        let reports = rig.reports();
        assert_eq!(
            reports
                .iter()
                .filter(|report| matches!(report, Report::QueueDropped { calls: 2, .. }))
                .count(),
            1,
            "one QueueDropped report: {reports:?}"
        );
        assert!(
            reports
                .iter()
                .any(|report| matches!(report, Report::Crashed { .. })),
            "the crash is reported: {reports:?}"
        );
        let ids = round_ids(host);
        assert_eq!(ids.len(), 3);
        assert_one_terminal_per_round(host, &ids, true);
        let reasons: Vec<String> = events(host.bus(), EventKind::RoundAborted)
            .iter()
            .filter_map(|event| event.data["reason"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            reasons
                .iter()
                .filter(|reason| reason.as_str() == "dropped from the lane")
                .count(),
            2,
            "{reasons:?}"
        );
        assert_eq!(
            reasons
                .iter()
                .filter(|reason| reason.starts_with("Crashed"))
                .count(),
            1,
            "{reasons:?}"
        );
        rig.finish();
    }

    #[test]
    fn m5_revoking_one_caller_of_a_shared_managed_worker_isolates_only_its_call() {
        let mut rig = ManagedRig::build("m5", WORKER_SLOW_300, 4, |_| {}, |_| {});
        let a = rig.register(0, "a");
        let b = rig.register(1, "b");
        assert_eq!(rig.deliver("a"), 1);
        assert_eq!(rig.deliver("b"), 1);
        assert!(
            rig.until(Duration::from_secs(5), |host, _| {
                count(host.bus(), EventKind::ProgramStarted) == 2
            }),
            "both calls are in flight in the one shared worker"
        );
        // Revoke RUN on caller A only: its turn is cancelled, B's is not.
        {
            let host = rig.host.as_mut().unwrap();
            assert!(
                host.kernel_mut()
                    .revoke(None, a, Rights::RUN, |_, _, _| true)
            );
            let b_state = host.kernel().state(b).expect("B is still live");
            assert!(
                !matches!(b_state.status(), Status::Revoked),
                "B was not revoked"
            );
        }
        assert!(
            rig.until(Duration::from_secs(10), |host, reports| {
                count(host.bus(), EventKind::RoundAborted) == 1
                    && count(host.bus(), EventKind::RoundFinished) == 1
                    && reports
                        .iter()
                        .any(|report| matches!(report, Report::Completed { .. }))
            }),
            "A's call was isolated and B's call completed in the same worker"
        );
        let host = rig.host.as_ref().unwrap();
        assert_eq!(count(host.bus(), EventKind::RoundAborted), 1);
        assert_eq!(count(host.bus(), EventKind::RoundFinished), 1);
        let aborted = events(host.bus(), EventKind::RoundAborted);
        assert_eq!(aborted[0].trigger, Some(a), "only A's round was aborted");
        let finished = events(host.bus(), EventKind::RoundFinished);
        assert_eq!(finished[0].trigger, Some(b), "only B's round finished");
        let reports = rig.reports();
        let isolated: Vec<&Report> = reports
            .iter()
            .filter(|report| {
                matches!(
                    report,
                    Report::CallIsolated {
                        reason: IsolateReason::Revoked,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(
            isolated.len(),
            1,
            "one revoked call was isolated: {reports:?}"
        );
        assert_eq!(
            reports
                .iter()
                .filter(|report| matches!(report, Report::Completed { .. }))
                .count(),
            1,
            "the other call completed: {reports:?}"
        );
        assert!(
            events(host.bus(), EventKind::ProgramCancelled)
                .iter()
                .any(
                    |event| event.data["report"].as_str().is_some_and(|report| report
                        .contains("CallIsolated")
                        && report.contains("Revoked"))
                ),
            "the isolation is on the bus"
        );
        let status = rig
            .runner
            .lock()
            .unwrap()
            .deployer()
            .status(rig.id)
            .expect("the version status");
        assert_eq!(
            status.phase,
            Phase::Active,
            "the shared worker was not killed"
        );
        assert_eq!(status.inflight, 0, "no call is left in flight");
        let ids = round_ids(host);
        assert_eq!(ids.len(), 2);
        assert_one_terminal_per_round(host, &ids, false);
        rig.finish();
    }
}

// ===========================================================================
// P / X: the real `hr-host` process on managed programs and the panel
// ===========================================================================

#[cfg(windows)]
mod hr_host_process {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

    const MANAGED: u64 = 1 << 32;
    const PATIENCE: Duration = Duration::from_secs(180);

    /// A probe adapter acknowledges hello, release and shutdown. No
    /// browser is started, so these cases need no `node_modules`.
    const PROBE_ADAPTER: &str = r#"import { writeFileSync } from "node:fs";
const write = (object) => process.stdout.write(JSON.stringify(object) + "\n");
writeFileSync(new URL("./probe-env.json", import.meta.url), JSON.stringify(process.env));
let buffer = "";
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let index;
  while ((index = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, index);
    buffer = buffer.slice(index + 1);
    let msg;
    try { msg = JSON.parse(line); } catch { continue; }
    if (msg.type === "hello") {
      write({ id: msg.id, type: "hello", caps: { device: "probe", version: "1", ops: [], formats: [], scales: [], events: [] }, clock_ns: Number(process.hrtime.bigint()) });
    } else if (msg.type === "release") {
      write({ id: msg.id, type: "release", released: [] });
    } else if (msg.type === "bye") {
      write({ id: msg.id, type: "bye" });
      process.exit(0);
    } else if (Number.isInteger(msg.id)) {
      write({ id: msg.id, type: msg.type, error: { code: "unsupported", message: "probe" } });
    }
  }
});
"#;

    const WORKER_SLOW_2000: &str = r#"use std::io::{self,BufRead,Write};
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(n)=line.parse::<u32>() else {break;};
        std::thread::sleep(Duration::from_millis(2000));
        writeln!(out,"done:{}",n).unwrap();
        out.flush().unwrap();
    }
}
"#;

    const WORKER_SLOW_5000: &str = r#"use std::io::{self,BufRead,Write};
use std::time::Duration;
fn main(){
    let mut out=io::stdout().lock();
    writeln!(out,"ready").unwrap();
    out.flush().unwrap();
    for line in io::stdin().lock().lines().map_while(Result::ok){
        let Ok(n)=line.parse::<u32>() else {break;};
        std::thread::sleep(Duration::from_millis(5000));
        writeln!(out,"done:{}",n).unwrap();
        out.flush().unwrap();
    }
}
"#;

    struct Finished {
        code: i32,
        stdout: String,
        stderr: String,
    }

    impl Finished {
        fn summary(&self) -> Value {
            let line = self
                .stdout
                .lines()
                .rfind(|line| line.starts_with('{'))
                .unwrap_or_else(|| {
                    panic!(
                        "no summary on stdout (exit {}): stdout {:?}, stderr {:?}",
                        self.code, self.stdout, self.stderr
                    )
                });
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("invalid summary: {error}: {line}"))
        }
    }

    fn join_bounded(handle: std::thread::JoinHandle<()>, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = handle.join();
    }

    struct Process {
        child: Arc<Mutex<Child>>,
        stdout: Receiver<String>,
        stdout_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        stderr: Arc<Mutex<String>>,
        stderr_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    impl Process {
        fn start(config: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
            let mut command = Command::new(env!("CARGO_BIN_EXE_hr-host"));
            command
                .arg("--config")
                .arg(config)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for (name, value) in env {
                command.env(name, value);
            }
            let mut child = command.spawn().expect("the hr-host process starts");
            let (tx, stdout) = channel();
            let out = child.stdout.take().expect("stdout is piped");
            let stdout_thread = std::thread::spawn(move || {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            });
            let stderr = Arc::new(Mutex::new(String::new()));
            let err = child.stderr.take().expect("stderr is piped");
            let collected = stderr.clone();
            let stderr_thread = std::thread::spawn(move || {
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    let mut text = collected.lock().unwrap_or_else(|e| e.into_inner());
                    text.push_str(&line);
                    text.push('\n');
                }
            });
            Self {
                child: Arc::new(Mutex::new(child)),
                stdout,
                stdout_thread: Mutex::new(Some(stdout_thread)),
                stderr,
                stderr_thread: Mutex::new(Some(stderr_thread)),
            }
        }

        fn stderr(&self) -> String {
            self.stderr
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn panel_url(&self) -> String {
            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline {
                match self.stdout.recv_timeout(Duration::from_millis(500)) {
                    Ok(line) => {
                        if let Some(url) = line.strip_prefix("hr-host: panel ") {
                            return url.trim().to_owned();
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        panic!(
                            "the host exited before it announced a panel; stderr: {}",
                            self.stderr()
                        )
                    }
                }
            }
            panic!(
                "the host did not announce a panel; stderr: {}",
                self.stderr()
            );
        }

        fn wait(&self) -> Finished {
            let deadline = Instant::now() + PATIENCE;
            loop {
                let status = self
                    .child
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .try_wait()
                    .expect("the host process can be waited for");
                if let Some(status) = status {
                    let take = |slot: &Mutex<Option<std::thread::JoinHandle<()>>>| {
                        slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                    };
                    if let Some(thread) = take(&self.stdout_thread) {
                        join_bounded(thread, Duration::from_secs(30));
                    }
                    if let Some(thread) = take(&self.stderr_thread) {
                        join_bounded(thread, Duration::from_secs(30));
                    }
                    return Finished {
                        code: status.code().unwrap_or(-1),
                        stdout: self.stdout.try_iter().collect::<Vec<_>>().join("\n"),
                        stderr: self.stderr(),
                    };
                }
                if Instant::now() >= deadline {
                    self.kill_tree();
                    panic!(
                        "the host process did not finish in time; stderr: {}",
                        self.stderr()
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn kill_tree(&self) {
            let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            let _ = Command::new("taskkill")
                .args(["/PID", &child.id().to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            self.kill_tree();
        }
    }

    fn http(url: &str, request: &str) -> (u16, String) {
        let rest = url.strip_prefix("http://").expect("a loopback URL");
        let (authority, _) = rest.split_once('/').unwrap_or((rest, ""));
        let mut stream = TcpStream::connect(authority)
            .unwrap_or_else(|error| panic!("connect to {authority}: {error}"));
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set the read timeout");
        stream
            .write_all(request.as_bytes())
            .expect("send the request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read the response");
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {head:?}"));
        (status, body.to_owned())
    }

    fn get(url: &str, path: &str) -> (u16, String) {
        let authority = url.trim_start_matches("http://").trim_end_matches('/');
        http(
            url,
            &format!("GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"),
        )
    }

    fn post_estop(url: &str) -> (u16, String) {
        let authority = url.trim_start_matches("http://").trim_end_matches('/');
        let body = r#"{"reason":"test"}"#;
        http(
            url,
            &format!(
                "POST /estop HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Type: application/json\r\nX-HRt-Estop: 1\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    fn write_config(dir: &Path, probe: &Path, programs: Value, triggers: Value) -> PathBuf {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the kernel is inside the repository");
        let config = json!({
            "device": {
                "url": repo.join("browser/adapter-fixture.html").to_string_lossy(),
                "adapter": probe.to_string_lossy(),
                "user_data_dir": dir.join("profile").to_string_lossy(),
            },
            "obs": {"dir": dir.join("obs").to_string_lossy()},
            "panel": {"port": 0},
            "programs": programs,
            "triggers": triggers,
        });
        let path = dir.join("config.json");
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&config).expect("config is JSON"),
        )
        .expect("write the configuration");
        path
    }

    fn periodic_managed_trigger(period_ms: u64, max_fires: u32) -> Value {
        json!([{
            "source": {"kind": "periodic", "period_ms": period_ms},
            "limits": {"max_fires": max_fires},
            "target": {"kind": "program", "program": {"id": MANAGED, "function": "run"}},
            "rights": ["fire", "renew", "commit", "run"],
        }])
    }

    fn once_managed_trigger() -> Value {
        json!([{
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "program", "program": {"id": MANAGED, "function": "run"}},
            "rights": ["fire", "renew", "commit", "run"],
        }])
    }

    fn jsonl(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|error| panic!("invalid JSONL line: {error}: {line}"))
            })
            .collect()
    }

    fn process_marker(dir: &TempTree) -> String {
        dir.path()
            .file_name()
            .expect("the directory has a name")
            .to_string_lossy()
            .into_owned()
    }

    fn leftovers(marker: &str) -> Vec<String> {
        let script = format!(
            "Get-CimInstance Win32_Process -Filter \"Name='worker.exe' OR Name='node.exe'\" | Where-Object {{ $_.CommandLine -like '*{marker}*' }} | ForEach-Object {{ \"$($_.ProcessId) $($_.Name)\" }}"
        );
        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .expect("the process lookup runs");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn assert_no_leftovers(dir: &TempTree) {
        let marker = process_marker(dir);
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let found = leftovers(&marker);
            if found.is_empty() {
                return;
            }
            if Instant::now() >= deadline {
                panic!("processes left behind for {marker}: {found:?}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn rounds_started(events: &[Value]) -> BTreeSet<u64> {
        events
            .iter()
            .filter(|event| event["kind"] == "round.started")
            .filter_map(|event| event["round"].as_u64())
            .collect()
    }

    /// For every started round: its terminal event count. Asserts each round
    /// has exactly one terminal event and returns `(finished, aborted)` ids.
    fn terminal_rounds(
        events: &[Value],
        started: &BTreeSet<u64>,
    ) -> (BTreeSet<u64>, BTreeSet<u64>) {
        let mut terminals: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for event in events {
            let kind = event["kind"].as_str().unwrap_or_default();
            if kind == "round.finished" || kind == "round.aborted" {
                if let Some(id) = event["round"].as_u64() {
                    terminals.entry(id).or_default().push(kind.to_owned());
                }
            }
        }
        let mut finished = BTreeSet::new();
        let mut aborted = BTreeSet::new();
        for id in started {
            let kinds = terminals
                .get(id)
                .unwrap_or_else(|| panic!("round {id} has no terminal event: {terminals:?}"));
            assert_eq!(kinds.len(), 1, "round {id} ended once: {kinds:?}");
            match kinds[0].as_str() {
                "round.finished" => {
                    finished.insert(*id);
                }
                "round.aborted" => {
                    aborted.insert(*id);
                }
                other => panic!("unexpected terminal kind {other}"),
            }
        }
        assert_eq!(
            terminals
                .iter()
                .filter(|(id, _)| !started.contains(id))
                .count(),
            0,
            "a terminal event names a round that never started"
        );
        (finished, aborted)
    }

    fn setup(tag: &str, worker: &str, programs: Value, triggers: Value) -> (TempTree, PathBuf) {
        let dir = TempTree::new("proc", tag);
        let probe = dir.path().join("probe.mjs");
        std::fs::write(&probe, PROBE_ADAPTER).expect("write the probe adapter");
        let source = dir.path().join("worker.rs");
        std::fs::write(&source, worker).expect("write the worker source");
        let root = dir.path().join("managed");
        let config = write_config(
            dir.path(),
            &probe,
            programs_with(programs, &root, &source),
            triggers,
        );
        (dir, config)
    }

    fn programs_with(mut programs: Value, root: &Path, source: &Path) -> Value {
        programs["managed"]["root"] = json!(root.to_string_lossy());
        programs["managed"]["submissions"][0]["source"] = json!(source.to_string_lossy());
        programs
    }

    // Check each adopted invocation against the program and round terminals.
    // Deployment reports have no round and cannot stand in for a receipt.
    fn managed_receipts(events: &[Value], rounds: &BTreeSet<u64>) -> usize {
        let mut calls = BTreeSet::new();
        let mut tickets = BTreeSet::new();
        for round in rounds {
            let matching = |kind: &str| {
                events
                    .iter()
                    .filter(|e| e["round"] == *round && e["kind"] == kind)
                    .collect::<Vec<_>>()
            };
            let queued = matching("program.enqueued");
            let started = matching("program.started");
            let finished = matching("program.finished");
            let cancelled = matching("program.cancelled");
            assert_eq!(queued.len(), 1);
            assert_eq!(
                finished.len() + cancelled.len(),
                1,
                "receipt for round {round}"
            );
            let end = if let Some(end) = cancelled.first() {
                let aborted = matching("round.aborted");
                assert_eq!(aborted.len(), 1);
                assert_eq!(end["data"]["reason"], aborted[0]["data"]["reason"]);
                *end
            } else {
                assert_eq!(matching("round.finished").len(), 1);
                assert_eq!(started.len(), 1);
                finished[0]
            };
            assert_eq!(end["trigger"], queued[0]["trigger"]);
            assert_eq!(end["data"]["program"], MANAGED);
            assert_eq!(end["data"]["function"], queued[0]["data"]["function"]);
            assert!(tickets.insert(end["data"]["event"].as_u64().expect("queue event")));
            if let Some(start) = started.first() {
                assert_eq!(started.len(), 1);
                assert!(calls.insert(start["data"]["call"].as_u64().expect("call id")));
                assert_eq!(start["trigger"], end["trigger"]);
                for field in ["program", "event", "function", "call"] {
                    assert_eq!(end["data"][field], start["data"][field]);
                }
            } else {
                assert!(end["data"].get("call").is_none());
            }
        }
        let starts = events
            .iter()
            .filter(|e| e["kind"] == "program.started")
            .count();
        assert_eq!(
            calls.len(),
            starts,
            "every dispatched call belongs to an adopted round"
        );
        calls.len()
    }

    #[test]
    fn x1_the_host_process_drains_an_in_flight_managed_round_at_a_graceful_stop() {
        let (dir, config) = setup(
            "x1",
            WORKER_SLOW_2000,
            json!({"managed": {
                "root": "",
                "id_base": MANAGED,
                "runtime": "trusted_low_integrity",
                "submissions": [{"source": "", "language": "rust", "trust": "trusted"}],
            }}),
            periodic_managed_trigger(500, 1000),
        );
        let started = Instant::now();
        let finished =
            Process::start(&config, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "3")]).wait();
        assert_eq!(finished.code, 0, "stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], json!("stopped"));
        assert_eq!(summary["effects"]["release_failed"], json!(0));
        assert_eq!(
            summary["drained"],
            json!(true),
            "the drain completed within its budget"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "bounded stop: {:?}",
            started.elapsed()
        );

        let events = jsonl(&dir.path().join("obs/events.jsonl"));
        let started_ids = rounds_started(&events);
        assert!(
            !started_ids.is_empty(),
            "a managed round started before the stop"
        );
        let (finished_ids, aborted_ids) = terminal_rounds(&events, &started_ids);
        assert_eq!(managed_receipts(&events, &started_ids), started_ids.len());
        assert!(
            aborted_ids.is_empty(),
            "a graceful stop did not abort a round"
        );
        assert_eq!(
            finished_ids, started_ids,
            "every started round finished once"
        );
        // At least one round finished after the drain revoked FIRE: it was in
        // flight when the graceful stop began and completed during the drain.
        let revoked_at = events
            .iter()
            .position(|event| {
                event["kind"] == "trigger.finished" && event["data"]["status"] == "revoked"
            })
            .expect("the drain revoked FIRE");
        assert!(
            events
                .iter()
                .skip(revoked_at)
                .any(|event| event["kind"] == "round.finished"),
            "an in-flight round finished during the drain"
        );
        assert!(
            events
                .iter()
                .any(|event| event["kind"] == "program.finished"
                    && event["data"]["report"]
                        .as_str()
                        .is_some_and(|report| report.starts_with("Completed"))),
            "the completion report is in the JSONL"
        );
        assert_no_leftovers(&dir);
    }

    fn ordered_pair() -> Value {
        let mut triggers = periodic_managed_trigger(200, 2);
        triggers[0]["schedule"] = json!({"max_inflight": 2});
        triggers[0]["target"]["policy"] = json!("ordered");
        triggers
    }

    #[test]
    fn x2_a_panel_estop_cancels_an_in_flight_managed_round_and_leaves_no_child() {
        // One ordered call is running and the next has a queue event only.
        let (dir, config) = setup(
            "x2",
            WORKER_SLOW_5000,
            json!({"managed": {
                "root": "",
                "id_base": MANAGED,
                "runtime": "trusted_low_integrity",
                "submissions": [{"source": "", "language": "rust", "trust": "trusted"}],
            }}),
            ordered_pair(),
        );
        let host = Process::start(&config, &["--panel-port", "0"], &[]);
        let url = host.panel_url();
        let deadline = Instant::now() + Duration::from_secs(90);
        let started_ids: BTreeSet<u64> = loop {
            let (status, body) = get(&url, "/events");
            assert_eq!(status, 200);
            let events: Value = serde_json::from_str(&body).expect("the event list is JSON");
            let list = events["events"].as_array().expect("an event array");
            let ids = rounds_started(list);
            if list
                .iter()
                .filter(|e| e["kind"] == "program.enqueued")
                .count()
                >= 2
                && list.iter().any(|event| event["kind"] == "program.started")
            {
                break ids;
            }
            assert!(
                Instant::now() < deadline,
                "the ordered pair did not reach the lane; stderr: {}",
                host.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        let posted = Instant::now();
        let (status, body) = post_estop(&url);
        assert_eq!(status, 200, "{body}");
        let finished = host.wait();
        let elapsed = posted.elapsed();
        assert_eq!(finished.code, 3, "stderr: {}", finished.stderr);
        assert_eq!(finished.summary()["outcome"], json!("estop"));
        assert!(
            elapsed < Duration::from_secs(15),
            "the estop reclaimed the worker in time: {elapsed:?}"
        );

        let events = jsonl(&dir.path().join("obs/events.jsonl"));
        let estop = events
            .iter()
            .find(|event| event["kind"] == "estop")
            .unwrap_or_else(|| panic!("no estop event: {events:#?}"));
        assert_eq!(estop["data"]["reason"], json!("panel: test"));
        let log_started = rounds_started(&events);
        assert!(
            started_ids.is_subset(&log_started),
            "the JSONL holds every round the panel showed: {started_ids:?} vs {log_started:?}"
        );
        let (round_finished, round_aborted) = terminal_rounds(&events, &log_started);
        assert!(
            round_finished.is_empty(),
            "no round finished normally after the estop"
        );
        assert_eq!(
            round_aborted, log_started,
            "every started round aborted once"
        );
        assert_eq!(log_started.len(), 2);
        assert_eq!(managed_receipts(&events, &log_started), 1);
        for event in &events {
            if event["kind"] == "round.aborted" {
                assert_eq!(event["data"]["reason"], json!("panel: test"));
            }
        }
        assert_no_leftovers(&dir);
    }

    #[test]
    fn x5_an_ordered_successor_survives_the_pass_that_settles_its_predecessor() {
        let (dir, config) = setup(
            "x5",
            WORKER_SLOW_2000,
            json!({"managed": {
                "root": "",
                "id_base": MANAGED,
                "runtime": "trusted_low_integrity",
                "submissions": [{"source": "", "language": "rust", "trust": "trusted"}],
            }}),
            ordered_pair(),
        );
        let host = Process::start(&config, &["--panel-port", "0"], &[]);
        let url = host.panel_url();
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let (status, body) = get(&url, "/events");
            assert_eq!(status, 200);
            let events: Value = serde_json::from_str(&body).unwrap();
            let list = events["events"].as_array().unwrap();
            if list
                .iter()
                .filter(|e| e["kind"] == "round.finished" || e["kind"] == "round.aborted")
                .count()
                >= 2
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "ordered rounds stalled: {}",
                host.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(post_estop(&url).0, 200);
        let finished = host.wait();
        assert_eq!(finished.code, 3, "stderr: {}", finished.stderr);
        let events = jsonl(&dir.path().join("obs/events.jsonl"));
        let rounds = rounds_started(&events);
        assert_eq!(rounds.len(), 2);
        let (completed, aborted) = terminal_rounds(&events, &rounds);
        assert!(aborted.is_empty(), "an ordered round was lost: {aborted:?}");
        assert_eq!(completed, rounds);
        assert_eq!(managed_receipts(&events, &rounds), 2);
        let first = *rounds.first().unwrap();
        let second = *rounds.last().unwrap();
        let position = |id: u64, kind: &str| {
            events
                .iter()
                .position(|e| e["round"] == id && e["kind"] == kind)
                .unwrap()
        };
        let release = position(first, "program.finished");
        assert!(position(second, "program.enqueued") < release);
        assert!(release < position(second, "program.started"));
        assert_no_leftovers(&dir);
    }

    #[test]
    fn x3_a_silent_managed_call_is_isolated_after_call_timeout_ms_in_the_host_process() {
        let (dir, config) = setup(
            "x3",
            WORKER_SILENT,
            json!({
                "call_timeout_ms": 500,
                "managed": {
                    "root": "",
                    "id_base": MANAGED,
                    "runtime": "trusted_low_integrity",
                    "submissions": [{"source": "", "language": "rust", "trust": "trusted"}],
                },
            }),
            once_managed_trigger(),
        );
        let started = Instant::now();
        let finished =
            Process::start(&config, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "2")]).wait();
        assert_eq!(finished.code, 0, "stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], json!("stopped"));
        assert_eq!(summary["effects"]["release_failed"], json!(0));
        assert_eq!(summary["drained"], json!(true));
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "bounded stop: {:?}",
            started.elapsed()
        );
        let events = jsonl(&dir.path().join("obs/events.jsonl"));
        let started_ids = rounds_started(&events);
        assert_eq!(
            started_ids.len(),
            1,
            "the one-shot Trigger started one round"
        );
        let (round_finished, round_aborted) = terminal_rounds(&events, &started_ids);
        assert!(round_finished.is_empty());
        assert_eq!(round_aborted, started_ids);
        assert_eq!(managed_receipts(&events, &started_ids), 1);
        let aborted = events
            .iter()
            .find(|event| event["kind"] == "round.aborted")
            .expect("the round aborted");
        assert_eq!(aborted["data"]["reason"], json!("deadline"));
        assert!(
            events
                .iter()
                .any(|event| event["kind"] == "program.cancelled"
                    && event["data"]["report"]
                        .as_str()
                        .is_some_and(|report| report.contains("CallIsolated")
                            && report.contains("Cancelled"))),
            "the host isolated the call at call_timeout_ms: {events:#?}"
        );
        assert_no_leftovers(&dir);
    }

    #[test]
    fn x4_a_fast_managed_round_completes_once_in_the_host_process() {
        let (dir, config) = setup(
            "x4",
            WORKER_FAST,
            json!({"managed": {
                "root": "",
                "id_base": MANAGED,
                "runtime": "trusted_low_integrity",
                "submissions": [{"source": "", "language": "rust", "trust": "trusted"}],
            }}),
            once_managed_trigger(),
        );
        let finished =
            Process::start(&config, &["--self-test"], &[("HRT_SELF_TEST_SECONDS", "1")]).wait();
        assert_eq!(finished.code, 0, "stderr: {}", finished.stderr);
        let summary = finished.summary();
        assert_eq!(summary["outcome"], json!("stopped"));
        assert_eq!(summary["effects"]["release_failed"], json!(0));
        assert_eq!(summary["drained"], json!(true));
        let events = jsonl(&dir.path().join("obs/events.jsonl"));
        let started_ids = rounds_started(&events);
        assert_eq!(started_ids.len(), 1);
        let (round_finished, round_aborted) = terminal_rounds(&events, &started_ids);
        assert_eq!(round_finished, started_ids, "the fast round finished once");
        assert!(round_aborted.is_empty());
        assert_eq!(managed_receipts(&events, &started_ids), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["kind"] == "program.finished"
                    && event["data"]["report"]
                        .as_str()
                        .is_some_and(|report| report.starts_with("Completed")))
                .count(),
            1,
            "one completion report reached the host: {events:#?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event["kind"] == "program.started")
                .count(),
            1
        );
        assert_no_leftovers(&dir);
    }
}
