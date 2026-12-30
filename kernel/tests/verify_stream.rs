//! T-VER3: independent black-box acceptance for streaming actions, their
//! first-action latency, the resource re-check and revocation at the commit
//! point, budgets and degradation, admission and the voice reservation,
//! observability and the panel.
//!
//! Every case drives a real `Host` with a scripted or a hand-driven model
//! transport, a recording device, a manual clock and the real event bus. No
//! test opens a network, calls a real model or controls a browser. Where the
//! host ships a test interface (the panel server, the JSONL sink pump, the
//! latency report over a bus snapshot) the case uses the shipped one.
//!
//! Case identifiers (`S-*`, `R-*`, `B-*`, `A-*`, `O-*`) match
//! `docs/VERIFY-STREAM.md`. An expectation that fails is a product finding
//! kept as a failing assertion on purpose; see the defect table there.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, DeviceRequest, Viewport},
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, LatestWindow, Protocol,
            RenewMode, RpmClass, SourceKind, TargetKind,
        },
        state::Status,
    },
    host::{
        Host, HostDeps, ManualClock,
        assembly::{PreparedBlock as InputBlock, PreparedImage, PreparedSample, capture_feed_key},
        config::{AdmissionConfig, HostConfig},
        llm,
        preroll::{BlockRequest, PreparedBlock as PrerollBlock},
        testing::{ActScript, RecordingDevice, RecordingOutput, SyntheticFrames, scene},
    },
    inference::{Effort as WireEffort, Protocol as WireProtocol},
    obs::{
        EventKind, JsonlSink, JsonlSinkConfig, ObsEvent, PanelServer, PanelServerConfig, SinkPump,
        report::{LatencyReport, Stage},
    },
    prompt::Offer,
    security::Policy as SecurityPolicy,
    timing::ImageLoad,
    tools::{Action, Status as CallStatus},
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[path = "test_helpers/security_policy.rs"]
mod test_security_policy;

use test_security_policy::open_policy;

const NOW: u64 = 1_000_000;
const MS: u64 = 1_000;
/// Generous wall-clock bound for a condition on a machine other builds are
/// using. It is a timeout, never a step budget: the condition decides.
const BOUND: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// shared fixtures
// ---------------------------------------------------------------------------

/// A host configured without the tool Triggers and with room for several
/// model Triggers. The security policy is set by the particular rig.
fn base_config() -> HostConfig {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    config
}

/// A model Trigger reached through one external channel.
fn model_trigger(channel: &str, protocol: Protocol) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = protocol;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look at the screen".to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = match protocol {
        Protocol::Functions => vec!["click".to_owned(), "speak".to_owned()],
        Protocol::Compact => vec!["click".to_owned(), "speak".to_owned()],
        Protocol::Symbols => Vec::new(),
    };
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(3_600_000_000);
    config.limits.budget.rpm_class = RpmClass::Shared;
    // `renew_mode` stays at its default (`explicit`): a silent round is the
    // only thing that schedules a Grace round, so a case that wants a single
    // round sets `max_fires = 1` and a case that wants several renews each.
    config
}

/// One round only: the instance is exhausted after it, so no Grace round
/// follows a silent completion.
fn one_round(config: &mut TriggerConfig) {
    config.limits.max_fires = Some(1);
}

fn latest_feed(id: u32) -> FeedSpec {
    FeedSpec {
        id,
        window: FeedWindow {
            latest: Some(LatestWindow::default()),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn reasoning(fragment: &str) -> TransportEvent {
    TransportEvent::ReasoningDelta(fragment.to_owned())
}

fn args_delta(call_id: &str, delta: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDelta {
        call_id: call_id.to_owned(),
        delta: delta.to_owned(),
    }
}

fn call_event(call_id: &str, name: &str, arguments: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn done_event() -> TransportEvent {
    TransportEvent::Completed { usage: None }
}

fn failed_event(error: &str) -> TransportEvent {
    TransportEvent::Failed {
        error: error.to_owned(),
    }
}

fn click_call(call_id: &str, x: i64, y: i64) -> TransportEvent {
    call_event(call_id, "click", &format!(r#"{{"x":{x},"y":{y}}}"#))
}

fn event(value: TransportEvent) -> Step {
    Step::Event(value)
}

/// A transport the test drives by hand: `stream_into` keeps the sink and the
/// test sends events through it on the test thread. An event is in the round's
/// queue when `send` returns, so nothing here depends on a thread or a delay.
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
    /// The sink of the `index`-th stream, once the host started it.
    fn sink(&self, index: usize) -> EventSink {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(sink) = self.sinks.lock().unwrap().get(index) {
                return sink.clone();
            }
            assert!(Instant::now() < deadline, "stream {index} did not start");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// The sink of the `index`-th stream taken out of the transport: the
    /// caller holds the only clone, so dropping it closes the stream.
    fn take_sink(&self, index: usize) -> EventSink {
        let _ = self.sink(index);
        self.sinks.lock().unwrap().remove(index)
    }

    fn streams(&self) -> usize {
        self.sinks.lock().unwrap().len()
    }
}

#[derive(Clone)]
enum Driver {
    Manual(ManualTransport),
    Scripted(ScriptedTransport),
}

/// A model host on a manual clock: a recording device that answers from a
/// script, a recording output, the real event bus and a model transport the
/// test either drives by hand or scripts. The scene is observed before the
/// rig returns, so no effect is refused for want of an observation.
struct Rig {
    host: Host,
    device: Arc<RecordingDevice>,
    output: Arc<RecordingOutput>,
    driver: Driver,
    now: u64,
}

impl Rig {
    fn manual(config: HostConfig, device: RecordingDevice, policy: SecurityPolicy) -> Self {
        Self::build(
            config,
            device,
            Driver::Manual(ManualTransport::default()),
            policy,
        )
    }

    fn scripted(
        config: HostConfig,
        scripts: Vec<Vec<Step>>,
        device: RecordingDevice,
        policy: SecurityPolicy,
    ) -> Self {
        Self::build(
            config,
            device,
            Driver::Scripted(ScriptedTransport::new(scripts)),
            policy,
        )
    }

    fn repeating(
        config: HostConfig,
        steps: Vec<Step>,
        device: RecordingDevice,
        policy: SecurityPolicy,
    ) -> Self {
        Self::build(
            config,
            device,
            Driver::Scripted(ScriptedTransport::repeating(steps)),
            policy,
        )
    }

    fn build(
        mut config: HostConfig,
        device: RecordingDevice,
        driver: Driver,
        policy: SecurityPolicy,
    ) -> Self {
        config.security.policy = policy;
        let device = Arc::new(device);
        let output = Arc::new(RecordingOutput::new());
        let clock = Arc::new(ManualClock::new(NOW));
        let mut deps = HostDeps::new(device.clone());
        deps.output = output.clone();
        deps.clock = clock.clone();
        deps.model = Some(match &driver {
            Driver::Manual(transport) => {
                Arc::new(transport.clone()) as Arc<dyn ModelTransport + Send + Sync>
            }
            Driver::Scripted(transport) => {
                Arc::new(transport.clone()) as Arc<dyn ModelTransport + Send + Sync>
            }
        });
        let mut host = Host::new(config, deps);
        let mut now = NOW;
        let deadline = Instant::now() + BOUND;
        while !host.scene().observed {
            assert!(Instant::now() < deadline, "the host observed the scene");
            now += MS;
            host.step(now);
            std::thread::sleep(Duration::from_micros(300));
        }
        Self {
            host,
            device,
            output,
            driver,
            now,
        }
    }

    fn sink(&self, index: usize) -> EventSink {
        match &self.driver {
            Driver::Manual(transport) => transport.sink(index),
            Driver::Scripted(_) => panic!("the scripted transport has no hand-driven sink"),
        }
    }

    fn take_sink(&self, index: usize) -> EventSink {
        match &self.driver {
            Driver::Manual(transport) => transport.take_sink(index),
            Driver::Scripted(_) => panic!("the scripted transport has no hand-driven sink"),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        match &self.driver {
            Driver::Manual(_) => Vec::new(),
            Driver::Scripted(transport) => transport.requests(),
        }
    }

    fn streams(&self) -> usize {
        match &self.driver {
            Driver::Manual(transport) => transport.streams(),
            Driver::Scripted(transport) => transport.requests().len(),
        }
    }

    /// Register on the next free slot as a Reactor with every right.
    fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), self.now)
            .expect("the instance is registered")
    }

    fn register_as(
        &mut self,
        slot: usize,
        ring: Ring,
        rights: Rights,
        config: TriggerConfig,
    ) -> Handle {
        self.host
            .register(slot, ring, rights, Arc::new(config), self.now)
            .expect("the instance is registered")
    }

    /// Deliver one external event on `channel` at the current instant.
    fn fire(&mut self, channel: &str) -> usize {
        let now = self.now;
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            now,
        )
    }

    fn step(&mut self) {
        self.now += MS;
        self.host.step(self.now);
    }

    fn advance(&mut self, delta_us: u64) {
        self.now += delta_us;
        self.host.step(self.now);
    }

    /// Step until `done` holds or the wall bound runs out. The bound is a
    /// timeout, not a step budget.
    fn until(&mut self, bound: Duration, mut done: impl FnMut(&Rig) -> bool) -> bool {
        let deadline = Instant::now() + bound;
        loop {
            if done(self) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            self.step();
            std::thread::sleep(Duration::from_micros(300));
        }
    }

    /// Step until no round is in flight.
    fn settle(&mut self) {
        let ok = self.until(BOUND, |rig| {
            rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()
        });
        assert!(
            ok,
            "no round settled within {BOUND:?}; rounds={} llm={} kinds={:?}",
            self.host.rounds().len(),
            self.host.llm_rounds().len(),
            self.kinds()
        );
    }

    fn kinds(&self) -> Vec<String> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .map(|event| event.kind.as_str().to_owned())
            .collect()
    }

    fn events(&self, kind: &EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| &event.kind == kind)
            .collect()
    }

    fn count(&self, kind: &EventKind) -> usize {
        self.events(kind).len()
    }

    fn refused(&self) -> Vec<ObsEvent> {
        self.events(&EventKind::Other("intent.refused".to_owned()))
    }

    fn timeline_events(&self) -> Vec<ObsEvent> {
        self.events(&EventKind::Other("round.timeline".to_owned()))
    }

    fn acts(&self) -> Vec<hyperreactor_kernel::adapter::ActRequest> {
        self.device.acts()
    }

    fn spoken(&self) -> Vec<String> {
        self.output.spoken()
    }

    fn receipts(&self, handle: Handle) -> Vec<hyperreactor_kernel::tools::Receipt> {
        self.host
            .kernel()
            .receipts(handle, 0, u64::MAX)
            .cloned()
            .collect()
    }

    fn status(&self, handle: Handle) -> Status {
        self.host
            .kernel()
            .state(handle)
            .map(|state| state.status())
            .unwrap_or(Status::Revoked)
    }
}

fn one_event(events: &[ObsEvent], kind: &EventKind) -> ObsEvent {
    let matching: Vec<&ObsEvent> = events.iter().filter(|event| &event.kind == kind).collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one {kind:?}, found {}",
        matching.len()
    );
    matching[0].clone()
}

/// The `content` array of the last (suffix) input item of a request.
fn suffix_content(request: &ModelRequest) -> Vec<Value> {
    request
        .input
        .last()
        .and_then(|item| item["content"].as_array())
        .cloned()
        .unwrap_or_default()
}

fn image_urls(request: &ModelRequest) -> Vec<String> {
    suffix_content(request)
        .into_iter()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

fn texts(request: &ModelRequest) -> Vec<String> {
    suffix_content(request)
        .into_iter()
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect()
}

fn refused_reasons(events: &[ObsEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|event| {
            (
                event.data["op"].as_str().unwrap_or("").to_owned(),
                event.data["reason"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

/// The nearest-rank percentile the report documents: the `ceil(p% × n)`-th
/// smallest sample, 1-based.
fn nearest_rank(sorted: &[u64], percent: u64) -> u64 {
    let n = sorted.len();
    let rank = ((percent * n as u64).div_ceil(100)).max(1) as usize;
    sorted[rank - 1]
}

// ===========================================================================
// S: streaming actions and first-action latency
// ===========================================================================

/// S-1: Functions. The first complete instruction is dispatched while the
/// stream is still open, behind 0 / 1 / 8 / 32 / 128 reasoning fragments, and
/// its dispatch (`effect.dispatched` and `round.first_action`) precedes
/// `round.committed` in bus order. The timeline event carries the first-action
/// instant.
#[test]
fn s1_functions_dispatches_the_first_action_before_the_stream_ends_behind_0_to_128_reasoning_fragments()
 {
    for fragments in [0usize, 1, 8, 32, 128] {
        let mut rig = Rig::manual(
            base_config(),
            RecordingDevice::new(scene("https://example.com/app", 1, 1)),
            open_policy(),
        );
        let mut config = model_trigger("a", Protocol::Functions);
        one_round(&mut config);
        let _handle = rig.register(0, config);
        assert_eq!(rig.fire("a"), 1, "{fragments}: one round starts");
        let sink = rig.sink(0);
        for index in 0..fragments {
            assert!(sink.send(reasoning(&format!("thinking {index}"))));
        }
        assert!(sink.send(click_call("c1", 10, 20)));
        // Every event is in the queue before the host looks; nothing forwards.
        rig.step();
        assert_eq!(
            rig.host.llm_rounds()[0].seq,
            fragments as u64 + 1,
            "{fragments} fragments: one bounded batch takes the backlog and the seal"
        );
        let acts = rig.acts();
        assert_eq!(acts.len(), 1, "{fragments} fragments: exactly one act");
        assert_eq!(acts[0].op, ActOp::Click);
        assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
        // The stream is still open: the action is not waiting for its end.
        assert_eq!(
            rig.host.llm_rounds().len(),
            1,
            "{fragments} fragments: round in flight"
        );
        assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
        assert_eq!(rig.count(&EventKind::RoundFinished), 0);
        let dispatched = rig.events(&EventKind::EffectDispatched);
        assert_eq!(dispatched.len(), 1, "{fragments} fragments: one dispatch");
        let first_action = rig.events(&EventKind::RoundFirstAction);
        assert_eq!(
            first_action.len(),
            1,
            "{fragments} fragments: one round.first_action"
        );
        assert_eq!(
            first_action[0].trigger,
            Some(_handle),
            "{fragments}: first_action names the Trigger"
        );
        assert_eq!(first_action[0].round, dispatched[0].round);
        // Let the stream end and the round commit.
        assert!(sink.send(done_event()));
        assert!(
            rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1),
            "{fragments} fragments: the round commits and finishes"
        );
        let snapshot = rig.host.bus().snapshot(0);
        let committed = one_event(&snapshot, &EventKind::RoundCommitted);
        let dispatched = one_event(&snapshot, &EventKind::EffectDispatched);
        let first_action = one_event(&snapshot, &EventKind::RoundFirstAction);
        assert!(
            dispatched.seq < committed.seq,
            "{fragments} fragments: effect.dispatched ({}) precedes round.committed ({})",
            dispatched.seq,
            committed.seq
        );
        assert!(
            first_action.seq < committed.seq,
            "{fragments} fragments: round.first_action ({}) precedes round.committed ({})",
            first_action.seq,
            committed.seq
        );
        assert_eq!(
            rig.count(&EventKind::EffectApplied),
            1,
            "{fragments}: the click applied"
        );
        assert_eq!(rig.count(&EventKind::RoundAborted), 0);
        let timeline = one_event(&snapshot, &EventKind::Other("round.timeline".to_owned()));
        let first_action_us = timeline.data["first_action_us"]
            .as_u64()
            .unwrap_or_else(|| {
                panic!(
                    "{fragments} fragments: timeline first_action_us: {}",
                    timeline.data
                )
            });
        assert_eq!(
            first_action_us, dispatched.at_us,
            "{fragments} fragments: timeline first_action_us is the dispatch instant"
        );
        for stage in [
            "input_ready_us",
            "sent_us",
            "first_byte_us",
            "first_token_us",
            "first_intent_us",
        ] {
            assert!(
                timeline.data[stage].is_u64(),
                "{fragments} fragments: {stage} has a value: {}",
                timeline.data
            );
        }
    }
}

/// S-2: Compact. The first complete command (`C x y;`) is dispatched while the
/// stream is still open; a later completion commits the round.
#[test]
fn s2_compact_dispatches_the_first_command_before_the_stream_ends() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Compact);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);

    // Half a command is not a command.
    assert!(sink.send(TransportEvent::TextDelta("C 10 ".to_owned())));
    rig.step();
    assert!(
        rig.acts().is_empty(),
        "an unterminated command is not dispatched"
    );
    assert_eq!(rig.host.llm_rounds().len(), 1, "the round is in flight");
    // The semicolon seals it; the stream stays open.
    assert!(sink.send(TransportEvent::TextDelta("20;".to_owned())));
    rig.step();
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the completed command reached the device");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert_eq!(rig.host.llm_rounds().len(), 1, "the stream is still open");
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    let dispatched = one_event(
        &rig.events(&EventKind::EffectDispatched),
        &EventKind::EffectDispatched,
    );
    let first_action = one_event(
        &rig.events(&EventKind::RoundFirstAction),
        &EventKind::RoundFirstAction,
    );

    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    let snapshot = rig.host.bus().snapshot(0);
    let committed = one_event(&snapshot, &EventKind::RoundCommitted);
    assert!(
        dispatched.seq < committed.seq,
        "compact: effect.dispatched ({}) precedes round.committed ({})",
        dispatched.seq,
        committed.seq
    );
    assert!(first_action.seq < committed.seq);
    assert_eq!(rig.count(&EventKind::EffectApplied), 1);
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    let timeline = one_event(&snapshot, &EventKind::Other("round.timeline".to_owned()));
    assert_eq!(
        timeline.data["first_action_us"].as_u64(),
        Some(dispatched.at_us)
    );
}

/// S-3: Symbols. A bound symbol dispatches on the character that carries it,
/// while the stream is still open.
#[test]
fn s3_symbols_dispatches_the_first_symbol_before_the_stream_ends() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Symbols);
    config.input.tools.tail = vec!["symbols".to_owned()];
    one_round(&mut config);
    rig.host.kernel_mut().define_tool(
        "symbols",
        Offer::Symbol {
            code: 'a',
            action: Action::Click { x: 5, y: 6 },
            label: "click".to_owned(),
        },
    );
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("a".to_owned())));
    rig.step();
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "one symbol, one act");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((5.0, 6.0)));
    assert_eq!(rig.host.llm_rounds().len(), 1, "the stream is still open");
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    let dispatched = one_event(
        &rig.events(&EventKind::EffectDispatched),
        &EventKind::EffectDispatched,
    );
    let first_action = one_event(
        &rig.events(&EventKind::RoundFirstAction),
        &EventKind::RoundFirstAction,
    );

    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    let snapshot = rig.host.bus().snapshot(0);
    let committed = one_event(&snapshot, &EventKind::RoundCommitted);
    assert!(
        dispatched.seq < committed.seq,
        "symbols: effect.dispatched ({}) precedes round.committed ({})",
        dispatched.seq,
        committed.seq
    );
    assert!(first_action.seq < committed.seq);
    let timeline = one_event(&snapshot, &EventKind::Other("round.timeline".to_owned()));
    assert_eq!(
        timeline.data["first_action_us"].as_u64(),
        Some(dispatched.at_us)
    );
    assert_eq!(
        timeline.data["first_token_us"].as_u64(),
        Some(dispatched.at_us)
    );
}

/// S-4: A thinking stream with no instruction executes nothing: it still
/// commits, and neither a first token nor a first action is invented.
#[test]
fn s4_a_thinking_only_stream_runs_nothing_and_invents_no_stage() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    for index in 0..16 {
        assert!(sink.send(reasoning(&format!("thought {index}"))));
    }
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    assert!(rig.acts().is_empty(), "thinking executes nothing");
    assert_eq!(rig.count(&EventKind::EffectQueued), 0);
    assert_eq!(rig.count(&EventKind::EffectDispatched), 0);
    assert_eq!(
        rig.count(&EventKind::RoundFirstAction),
        0,
        "no action, no first_action"
    );
    assert_eq!(
        rig.count(&EventKind::RoundFirstToken),
        0,
        "reasoning deltas are not model output tokens"
    );
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the round still commits"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    let timeline = one_event(
        &rig.timeline_events(),
        &EventKind::Other("round.timeline".to_owned()),
    );
    assert!(
        timeline.data["first_token_us"].is_null(),
        "first_token stays empty"
    );
    assert!(
        timeline.data["first_action_us"].is_null(),
        "first_action stays empty"
    );
    assert_eq!(
        rig.host.latency().bucket_count(),
        1,
        "the committed round is bucketed"
    );
}

/// S-5: Unsealed function arguments are never executed. The drain takes every
/// event, the parser keeps the partial call, and ending the stream without
/// sealing it is a protocol error that aborts the round.
#[test]
fn s5_unsealed_function_arguments_are_never_executed_even_at_stream_end() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(args_delta("c1", r#"{"x":10,"#)));
    assert!(sink.send(reasoning("still thinking")));
    assert!(sink.send(TransportEvent::TextDelta("more".to_owned())));
    rig.step();
    assert_eq!(
        rig.host.llm_rounds()[0].seq,
        3,
        "the drain took every event; the parser is what holds the call"
    );
    for _ in 0..5 {
        rig.step();
    }
    assert!(rig.acts().is_empty(), "a partial call is never dispatched");
    assert_eq!(rig.count(&EventKind::EffectDispatched), 0);
    assert_eq!(rig.count(&EventKind::EffectQueued), 0);
    assert_eq!(rig.count(&EventKind::RoundFirstAction), 0);
    assert_eq!(rig.host.llm_rounds().len(), 1, "the stream is still open");
    // The stream ends without sealing the arguments.
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    assert!(
        rig.acts().is_empty(),
        "the partial call never became an act"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 0);
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    assert_eq!(rig.count(&EventKind::RoundFinished), 0);
    let aborted = one_event(
        &rig.events(&EventKind::RoundAborted),
        &EventKind::RoundAborted,
    );
    assert!(
        aborted.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("unsealed input")),
        "the abort says why: {}",
        aborted.data
    );
    assert!(
        rig.timeline_events().is_empty(),
        "an aborted round writes no timeline sample"
    );
    assert_eq!(rig.host.latency().bucket_count(), 0);
}

/// S-6: The same for Compact: a command without its semicolon never runs, and
/// ending the stream there aborts the round.
#[test]
fn s6_an_unterminated_compact_command_is_never_executed() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Compact);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("C 10 20".to_owned())));
    rig.step();
    for _ in 0..5 {
        rig.step();
    }
    assert!(
        rig.acts().is_empty(),
        "a command without its semicolon is not dispatched"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 0);
    assert_eq!(rig.count(&EventKind::EffectQueued), 0);
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    assert!(rig.acts().is_empty(), "the unterminated command never ran");
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    let aborted = one_event(
        &rig.events(&EventKind::RoundAborted),
        &EventKind::RoundAborted,
    );
    assert!(
        aborted.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("unsealed input")),
        "the abort says why: {}",
        aborted.data
    );
}

/// S-7: A sealed action that already applied keeps its receipt when the stream
/// breaks afterwards, is never replayed, and the round is aborted without
/// writing a latency sample.
#[test]
fn s7_a_broken_stream_keeps_the_applied_receipt_and_replays_nothing() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let config = model_trigger("a", Protocol::Functions);
    let handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(
        rig.until(BOUND, |rig| rig.count(&EventKind::EffectApplied) == 1),
        "the click applied before the stream broke"
    );
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        0,
        "the stream is still open"
    );
    assert!(sink.send(failed_event("connection closed")));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    assert_eq!(rig.count(&EventKind::RoundAborted), 1);
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    assert_eq!(rig.count(&EventKind::RoundFinished), 0);
    let aborted = one_event(
        &rig.events(&EventKind::RoundAborted),
        &EventKind::RoundAborted,
    );
    assert!(
        aborted.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("connection closed")),
        "the abort keeps the transport's reason: {}",
        aborted.data
    );
    assert_eq!(rig.acts().len(), 1, "nothing is replayed");
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);
    assert_eq!(rig.count(&EventKind::EffectApplied), 1);
    let receipts = rig.receipts(handle);
    assert_eq!(receipts.len(), 1, "the applied action keeps its receipt");
    assert!(
        receipts[0].reported_success,
        "the receipt reports the applied click"
    );
    assert_ne!(
        rig.status(handle),
        Status::Exhausted,
        "a transport failure is not silence"
    );
    assert!(
        rig.timeline_events().is_empty(),
        "an aborted round writes no timeline event"
    );
    assert_eq!(rig.host.latency().bucket_count(), 0);
}

/// S-8: A revocation sealed on the stream governs the click sealed after it:
/// the click is queued and then denied at the commit point, and the round
/// still commits.
#[test]
fn s8_a_revocation_on_the_stream_blocks_a_later_click_at_the_commit_point() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let handle = rig.register_as(0, Ring::System, Rights::ALL, config);
    rig.host
        .harness_mut()
        .allow(handle, handle, "hid")
        .expect("the Trigger may take its own HID away");
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(call_event("c1", "tg", r#"{"cmd":"revoke T1 hid"}"#)));
    assert!(sink.send(click_call("c2", 1, 2)));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert!(
        rig.acts().is_empty(),
        "the click was stopped at the commit point"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 0);
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        1,
        "the click was sealed and queued"
    );
    assert_eq!(rig.count(&EventKind::EffectApplied), 0);
    assert!(
        !rig.host.kernel().permits(handle, Rights::HID),
        "the round took its own HID away"
    );
    let refused = rig.refused();
    assert!(
        !refused.iter().any(|event| event.data["op"] == "tg"),
        "the revocation itself was accepted: {refused:?}"
    );
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the round still commits"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    assert_eq!(
        rig.host.bridge().stats().dispatched,
        0,
        "nothing reached the bridge"
    );
    assert!(
        rig.receipts(handle).is_empty(),
        "a denied click leaves no receipt"
    );
}

/// S-9: A sealed action that reached the device but has not started is
/// withdrawn when the round is cancelled; it is never replayed.
#[test]
fn s9_a_cancelled_round_withdraws_a_sealed_action_that_has_not_started() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    config.limits.max_fires = Some(5);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(
        rig.until(BOUND, |rig| rig.count(&EventKind::EffectDispatched) == 1),
        "the sealed click reached the device"
    );
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(
        rig.count(&EventKind::EffectApplied),
        0,
        "the held act has not started"
    );
    let id = rig.host.llm_rounds()[0].id;
    let token = rig.host.llm_rounds()[0].cancel.clone();
    llm::cancel_round(&mut rig.host, id, "the panel asked", rig.now);
    assert!(token.is_cancelled(), "the transport was asked to stop");
    assert_eq!(
        rig.device.cancels().len(),
        1,
        "the unstarted act was withdrawn"
    );
    assert!(
        !rig.device.cancels()[0].is_empty(),
        "a ticket was cancelled"
    );
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    assert_eq!(rig.count(&EventKind::RoundAborted), 1);
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    assert_eq!(rig.acts().len(), 1, "the withdrawn act was never replayed");
    assert_eq!(rig.count(&EventKind::EffectApplied), 0);
    assert_eq!(rig.acts()[0].op, ActOp::Click);
}

/// S-10: The same "first action before the stream ends" under the host's own
/// `Host::run` loop on a real monotonic clock. The scripted stream seals a
/// click and then blocks forever; an observer only reads the bus and stops the
/// host once `round.first_action` is on it. The round cannot have committed:
/// its stream never ended.
#[test]
fn s10_a_scripted_stream_dispatches_its_first_action_before_the_stream_ends_under_host_run() {
    use hyperreactor_kernel::host::MonotonicClock;
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let transport =
        ScriptedTransport::new(vec![vec![event(click_call("c1", 10, 20)), Step::Block]]);
    let mut config = base_config();
    config.security.policy = open_policy();
    let output = Arc::new(RecordingOutput::new());
    let mut deps = HostDeps::new(device.clone());
    deps.output = output.clone();
    deps.clock = Arc::new(MonotonicClock::new());
    deps.model = Some(Arc::new(transport.clone()) as Arc<dyn ModelTransport + Send + Sync>);
    let mut host = Host::new(config, deps);
    let deadline = Instant::now() + BOUND;
    while !host.scene().observed {
        assert!(Instant::now() < deadline, "the host observed the scene");
        host.step(0);
        std::thread::sleep(Duration::from_micros(300));
    }
    let mut trigger = model_trigger("a", Protocol::Functions);
    one_round(&mut trigger);
    let _handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), 0)
        .expect("the model instance is registered");
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "a".to_owned(),
            },
            0,
        ),
        1,
        "the external event starts the round"
    );
    let bus = host.bus().clone();
    let stop = host.stop_handle();
    let observer = std::thread::spawn(move || {
        let deadline = Instant::now() + BOUND;
        loop {
            let seen = bus
                .snapshot(0)
                .iter()
                .any(|event| event.kind == EventKind::RoundFirstAction);
            if seen || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        stop.stop();
    });
    host.run();
    observer.join().expect("the observer ended");
    let snapshot = host.bus().snapshot(0);
    let dispatched = one_event(&snapshot, &EventKind::EffectDispatched);
    let first_action = one_event(&snapshot, &EventKind::RoundFirstAction);
    assert_eq!(
        first_action.at_us, dispatched.at_us,
        "round.first_action is stamped with the dispatch instant"
    );
    assert_eq!(device.acts().len(), 1, "the click reached the device");
    assert_eq!(device.acts()[0].op, ActOp::Click);
    assert_eq!(device.acts()[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert!(
        snapshot
            .iter()
            .all(|event| event.kind != EventKind::RoundCommitted),
        "the stream was still blocked forever: the round never committed; kinds={:?}",
        snapshot
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        dispatched.seq < first_action.seq,
        "effect.dispatched ({}) precedes round.first_action ({})",
        dispatched.seq,
        first_action.seq
    );
}

// ===========================================================================
// R: resource re-check and revocation
// ===========================================================================

/// R-1: Two clicks claim the same `hid` resource. The second is queued but not
/// dispatched until the first has settled: its `effect.dispatched` comes after
/// the first `effect.applied`, and only one `round.first_action` is emitted.
#[test]
fn r1_two_clicks_on_the_same_hid_resource_are_serialized() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(click_call("c2", 3, 4)));
    rig.step();
    assert_eq!(rig.acts().len(), 1, "the first click reached the device");
    rig.step();
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        2,
        "both clicks are queued"
    );
    assert_eq!(
        rig.count(&EventKind::EffectDispatched),
        1,
        "the second waits for the hid lease"
    );
    assert_eq!(
        rig.acts().len(),
        1,
        "the device has seen only the first click"
    );
    for _ in 0..10 {
        rig.step();
    }
    assert_eq!(
        rig.acts().len(),
        1,
        "the second click still waits while the first is held"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);

    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::EffectApplied) == 2));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(rig.acts().len(), 2);
    let snapshot = rig.host.bus().snapshot(0);
    let applied = rig.events(&EventKind::EffectApplied);
    let dispatched = rig.events(&EventKind::EffectDispatched);
    assert_eq!(applied.len(), 2);
    assert_eq!(dispatched.len(), 2);
    assert!(
        dispatched[1].seq > applied[0].seq,
        "the second dispatch ({}) follows the first settlement ({})",
        dispatched[1].seq,
        applied[0].seq
    );
    assert_eq!(
        rig.count(&EventKind::RoundFirstAction),
        1,
        "round.first_action is emitted for the first dispatched action only"
    );
    assert_eq!(rig.count(&EventKind::RoundCommitted), 1);
    let _ = snapshot;
}

/// R-2: HID is revoked while the second click is queued behind the first. The
/// held first click still settles; the queued one is denied before it reaches
/// the device bridge (no act, no dispatch, no bridge denial); the round
/// commits.
#[test]
fn r2_revoking_hid_while_a_click_is_queued_stops_it_at_the_commit_point() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(click_call("c2", 3, 4)));
    rig.step();
    rig.step();
    assert_eq!(rig.count(&EventKind::EffectQueued), 2);
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);
    assert_eq!(rig.acts().len(), 1);
    assert!(rig.host.kernel().permits(handle, Rights::HID));

    // The queued click is still waiting when its right is taken away.
    assert!(
        rig.host
            .kernel_mut()
            .revoke(None, handle, Rights::HID, |_, _, _| true)
    );
    assert!(!rig.host.kernel().permits(handle, Rights::HID));

    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::EffectApplied) == 1));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "the queued click never reached the device"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);
    assert_eq!(rig.count(&EventKind::EffectApplied), 1);
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        2,
        "the queued click stays on the record"
    );
    let rejected = rig.events(&EventKind::EffectRejected);
    assert_eq!(
        rejected.len(),
        1,
        "the kernel-denied click has one terminal rejection: {rejected:?}"
    );
    let denied = &rejected[0];
    let round = rig.events(&EventKind::EffectQueued)[0]
        .round
        .expect("a queued effect carries its round");
    assert_eq!(denied.round, Some(round));
    assert_eq!(
        denied.data["effect_id"],
        json!(2),
        "the queued id of the waiting click is kept"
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
    assert_eq!(rig.host.bridge().stats().denied, 0);
    assert_eq!(rig.host.bridge().stats().dispatched, 1);
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the round still commits"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    let receipts = rig.receipts(handle);
    assert_eq!(receipts.len(), 1, "only the applied click has a receipt");
    assert!(receipts[0].reported_success);
    assert_eq!(rig.acts()[0].op, ActOp::Click);
}

/// A model-less host with a small scene and synthetic frames, for pre-roll.
struct PrerollWorld {
    host: Host,
    device: Arc<RecordingDevice>,
    clock: Arc<ManualClock>,
}

impl PrerollWorld {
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

    fn captures(&self) -> usize {
        self.device
            .requests()
            .iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
            .count()
    }

    fn take(&mut self, request: &BlockRequest) -> Option<PrerollBlock> {
        let mut preroll = std::mem::take(self.host.preroll_mut());
        let bus = self.host.bus().clone();
        let taken = preroll.take(self.host.kernel(), request, self.clock.now(), &bus);
        *self.host.preroll_mut() = preroll;
        taken
    }
}

/// A periodic model Trigger for a scene of 64×48 with a recorded pre-roll
/// window (raw frames, 10 fps, 200 ms).
fn prerecorded_trigger(first_ms: u64, period_ms: u64, preroll_ms: u64, fps: f64) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(first_ms);
    config.source.period_ms = Some(period_ms);
    config.target.kind = TargetKind::Llm;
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
    config.limits.max_fires = Some(1_000);
    config.limits.expires_at_us = Some(u64::MAX / 2);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    let _ = (first_ms, period_ms);
    config
}

/// R-3: Revoking VIEW stops new pre-roll capture and encoding for the reader;
/// a block prepared before the revocation is not handed out, and the refusal
/// says `view revoked`.
#[test]
fn r3_revoking_view_stops_pre_roll_capture_and_withholds_a_prepared_block() {
    let mut world = PrerollWorld::new();
    let handle = world
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(prerecorded_trigger(11_000, 1_000, 200, 10.0)),
            NOW,
        )
        .unwrap();
    let due = world.host.kernel().next_due_us(handle).expect("a timer");
    while world.clock.now() < due {
        world.step();
    }
    let mut prepared = None;
    for _ in 0..400 {
        if let Some(block) = world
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
        world.step();
    }
    assert!(
        prepared.is_some(),
        "a pre-roll block was prepared and encoded for the due instant"
    );
    let captures = world.captures();
    let submitted = world.host.preroll().submitted();
    assert!(captures > 0, "the window was captured");
    assert!(submitted > 0, "the block was submitted to the encoder");

    // The kernel takes VIEW away from the reader.
    assert!(
        world
            .host
            .kernel_mut()
            .revoke(None, handle, Rights::VIEW, |_, _, _| true)
    );
    assert!(!world.host.kernel().permits(handle, Rights::VIEW));

    // Cross the next window without the reader: nothing is captured or
    // encoded for it.
    while world.clock.now() < due + 1_050 * MS {
        world.step();
    }
    assert_eq!(
        world.captures(),
        captures,
        "no capture after VIEW was revoked"
    );
    assert_eq!(
        world.host.preroll().submitted(),
        submitted,
        "no block was submitted to the encoder after VIEW was revoked"
    );
    // A block prepared before the revocation is not handed out.
    let request = BlockRequest {
        trigger: handle,
        version: 1,
        deadline_us: due,
        feed_id: "1".to_owned(),
        geometry: None,
        allow_unknown_geometry: false,
    };
    assert!(
        world.take(&request).is_none(),
        "a prepared block is not served to a reader whose VIEW was revoked"
    );
    let missing: Vec<ObsEvent> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::FrameMissing)
        .collect();
    assert!(
        missing
            .iter()
            .any(|event| event.data["reason"] == json!("view revoked")),
        "the refusal says why: {:?}",
        missing
            .iter()
            .map(|event| event.data.clone())
            .collect::<Vec<_>>()
    );
}

/// R-4: An `after` dependency on an effect: when the predecessor is rejected by
/// the device, the successor is skipped and never reaches the device.
#[test]
fn r4_a_failed_predecessor_skips_its_successor_that_never_reaches_the_device() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let handle = rig.register(0, config);
    // The first act is rejected by the device; the second would follow it.
    rig.device
        .script([ActScript::rejected("the device said no")]);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(call_event("c2", "click", r#"{"x":3,"y":4,"after":[1]}"#)));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "the successor never reached the device"
    );
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((1.0, 2.0)));
    assert_eq!(
        rig.count(&EventKind::EffectDispatched),
        1,
        "only the predecessor was dispatched"
    );
    let rejected = rig.events(&EventKind::EffectRejected);
    assert_eq!(
        rejected.len(),
        2,
        "one terminal per queued effect: the device refused the predecessor and the kernel skipped the successor: {rejected:?}"
    );
    let predecessor = rejected
        .iter()
        .find(|event| event.data["effect_id"] == json!(1))
        .expect("the predecessor's rejection");
    assert_eq!(predecessor.data["op"], json!("click"));
    assert_eq!(predecessor.data["reason"], json!("the device said no"));
    assert!(
        predecessor.data["ticket"].as_u64().is_some(),
        "the device refusal is tied to its ticket: {predecessor:?}"
    );
    let successor = rejected
        .iter()
        .find(|event| event.data["effect_id"] == json!(2))
        .expect("the successor's rejection");
    assert_eq!(successor.data["op"], json!("click"));
    assert!(
        successor.data["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("skipped before dispatch")),
        "the skipped successor says why: {successor:?}"
    );
    assert!(
        successor.data.get("ticket").is_none(),
        "the skipped successor never reached the device: {successor:?}"
    );
    assert_eq!(rig.count(&EventKind::EffectApplied), 0);
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        2,
        "the successor was queued behind its predecessor"
    );
    let receipts = rig.receipts(handle);
    assert_eq!(receipts.len(), 1, "only the predecessor reached the device");
    assert_eq!(receipts[0].status, CallStatus::Failed);
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the round commits after the skip"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

#[test]
fn streamed_drag_reserves_the_pointer_and_cancellation_withdraws_the_unstarted_act() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    config.input.tools.tail = vec!["drag".to_owned(), "click".to_owned()];
    let handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(call_event("d", "drag", r#"{"id":7,"to_x":30,"to_y":40}"#)));
    assert!(sink.send(click_call("c", 10, 20)));
    assert!(rig.until(BOUND, |r| r.count(&EventKind::EffectQueued) == 2));
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);
    let round = &rig.host.llm_rounds()[0];
    let id = round.id;
    assert_eq!(rig.host.kernel().status(round.stream, 1), Some(CallStatus::Running));
    assert_eq!(rig.host.kernel().status(round.stream, 2), Some(CallStatus::Waiting));
    assert_eq!(rig.acts()[0].op, ActOp::Drag);
    llm::cancel_round(&mut rig.host, id, "cancel the held drag", rig.now);
    assert_eq!(rig.device.cancels().len(), 1);
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(BOUND, |r| r.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.count(&EventKind::EffectApplied), 0);
    assert!(rig.until(BOUND, |r| !r.receipts(handle).is_empty()));
    let receipts = rig.receipts(handle);
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].method, hyperreactor_kernel::entries::Builtin::Drag);
    assert!(!receipts[0].reported_success);
    assert_eq!(rig.acts().len(), 1);
}

/// R-5: An `after` dependency on an intent the host itself refused (a
/// one-endpoint drag the protocol cannot express): the successor click is
/// refused with `dependency 1 was refused` and never reaches the device, while
/// an independent click in the same round still runs.
#[test]
fn r5_a_refused_predecessor_makes_its_successor_refused_with_a_dependency_reason() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    config.input.tools.tail = vec!["click".to_owned(), "drag".to_owned()];
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    // Legacy one-point drag. Refuse it without guessing the other endpoint.
    assert!(sink.send(call_event("c1", "drag", r#"{"x":1,"y":2}"#)));
    // Intent 2 depends on intent 1.
    assert!(sink.send(call_event("c2", "click", r#"{"x":3,"y":4,"after":[1]}"#)));
    // Intent 3 is independent and must still run.
    assert!(sink.send(click_call("c3", 5, 6)));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    let acts = rig.acts();
    assert_eq!(
        acts.len(),
        1,
        "only the independent click reached the device"
    );
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((5.0, 6.0)));
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        1,
        "only the independent click was queued in the kernel"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);
    let refused = refused_reasons(&rig.refused());
    assert_eq!(
        refused.len(),
        2,
        "the drag and its successor are refused and reported: {refused:?}"
    );
    assert_eq!(refused[0].0, "drag");
    assert!(
        refused[0].1.contains("source and a destination"),
        "the drag names the shape problem: {refused:?}"
    );
    assert_eq!(refused[1].0, "click");
    assert!(
        refused[1].1.contains("dependency 1 was refused"),
        "the successor names its refused predecessor: {refused:?}"
    );
    assert_eq!(rig.count(&EventKind::RoundCommitted), 1);
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

/// R-6: Independent resources in one batch: a Compact event carries a click
/// (`hid`, held at the device) and a speech (`tts`/output). Both are sealed by
/// the same event; the speech completes while the click is still held.
#[test]
fn r6_independent_resources_in_one_batch_are_dispatched_together() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Compact);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    // One event, two intents: click (hid) and speak (tts).
    assert!(sink.send(TransportEvent::TextDelta("C 10 20;S hello;".to_owned())));
    rig.step();
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        2,
        "both intents of the batch are queued"
    );
    assert_eq!(
        rig.spoken(),
        vec!["hello".to_owned()],
        "the independent speech does not wait"
    );
    assert_eq!(
        rig.count(&EventKind::EffectApplied),
        1,
        "the speech applied on its own resource"
    );
    assert_eq!(
        rig.acts().len(),
        1,
        "the click went to the device and is held"
    );
    assert_eq!(rig.acts()[0].op, ActOp::Click);
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert_eq!(rig.device.held(), 1, "the click has not settled yet");
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);

    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::EffectApplied) == 2));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.count(&EventKind::EffectApplied), 2);
    assert_eq!(rig.count(&EventKind::RoundCommitted), 1);
    // The two dispatches belong to the same step: the bus knows one clock
    // instant for both effect.queued events.
    let queued = rig.events(&EventKind::EffectQueued);
    assert_eq!(
        queued[0].at_us, queued[1].at_us,
        "both intents were queued in the same step"
    );
}

/// R-7: A `Wait` barrier holds the intent after it until the effect before it
/// settles, then releases it while the stream is still open.
#[test]
fn r7_a_barrier_holds_what_follows_and_releases_it_while_the_stream_is_still_open() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(call_event("c2", "wait", r#"{"ms":10}"#)));
    assert!(sink.send(click_call("c3", 3, 4)));
    rig.step();
    assert_eq!(rig.acts().len(), 1, "the first click reached the device");
    rig.step();
    rig.step();
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        1,
        "the intent behind the barrier is not queued yet"
    );
    assert_eq!(
        rig.acts().len(),
        1,
        "nothing behind the barrier is dispatched"
    );
    for _ in 0..10 {
        rig.step();
    }
    assert_eq!(
        rig.acts().len(),
        1,
        "the barrier still holds while the first click is unsettled"
    );
    assert_eq!(rig.count(&EventKind::EffectQueued), 1);

    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(
        rig.until(BOUND, |rig| rig.acts().len() == 2),
        "the barrier released the second click while the stream stayed open"
    );
    assert_eq!(rig.host.llm_rounds().len(), 1, "the stream is still open");
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    assert_eq!(rig.count(&EventKind::EffectQueued), 2);
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(rig.count(&EventKind::EffectApplied), 2);
    assert_eq!(rig.count(&EventKind::RoundCommitted), 1);
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    assert!(
        rig.refused().is_empty(),
        "nothing was refused: {:?}",
        rig.refused()
    );
}

/// R-8: A barrier that is still holding an intent when the round is cancelled
/// reports that intent as refused with a `barrier` reason; the held intent
/// never reaches the device.
#[test]
fn r8_a_barrier_that_still_holds_an_intent_reports_it_when_the_round_is_cancelled() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    config.limits.max_fires = Some(5);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(call_event("c2", "wait", r#"{"ms":10}"#)));
    assert!(sink.send(click_call("c3", 3, 4)));
    rig.step();
    rig.step();
    rig.step();
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        1,
        "the second click is still held by the barrier"
    );
    let id = rig.host.llm_rounds()[0].id;
    llm::cancel_round(&mut rig.host, id, "the panel asked", rig.now);
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    assert_eq!(rig.count(&EventKind::RoundAborted), 1);
    assert_eq!(rig.count(&EventKind::RoundCommitted), 0);
    assert_eq!(
        rig.acts().len(),
        1,
        "the held click never reached the device"
    );
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        1,
        "the held click was never queued in the kernel"
    );
    let refused = rig.refused();
    assert!(
        refused.iter().any(|event| event.data["op"] == "click"
            && event.data["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("barrier"))),
        "the held intent is reported with the barrier reason: {:?}",
        refused
            .iter()
            .map(|event| event.data.clone())
            .collect::<Vec<_>>()
    );
}

// ===========================================================================
// B: budgets and degradation
// ===========================================================================

/// B-1: The capture budget drops the oldest unpinned images and says how many;
/// the pinned image and the newest unpinned image are the ones sent.
#[test]
fn b1_the_capture_budget_drops_the_oldest_unpinned_images_and_says_so() {
    let mut rig = Rig::scripted(
        base_config(),
        vec![vec![event(done_event())]],
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.capture.budget.max_images = Some(2);
    config.capture.feeds = vec![latest_feed(0)];
    one_round(&mut config);
    let _handle = rig.register(0, config);
    let image = |tag: &str, pinned: bool, captured_us: u64| PreparedImage {
        url: format!("data:image/png;base64,{tag}"),
        width: 64,
        height: 48,
        pinned,
        captured_us,
        annotations: Vec::new(),
    };
    rig.host.stage_for_live(InputBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(vec![
            image("OLDEST-UNPINNED", false, NOW - 4_000),
            image("OLDER-UNPINNED", false, NOW - 3_000),
            image("PINNED", true, NOW - 2_000),
            image("NEWEST-UNPINNED", false, NOW - 1_000),
        ]),
        prepared_us: NOW - 1_000,
        generation: 1,
    });
    assert_eq!(rig.fire("a"), 1);
    rig.settle();
    let requests = rig.requests();
    assert_eq!(requests.len(), 1);
    let urls = image_urls(&requests[0]);
    assert_eq!(
        urls.len(),
        2,
        "the request carries the two images the budget allows"
    );
    assert_eq!(
        urls,
        vec![
            "data:image/png;base64,PINNED".to_owned(),
            "data:image/png;base64,NEWEST-UNPINNED".to_owned()
        ],
        "the two oldest unpinned images went; the pinned and the newest unpinned stayed"
    );
    let assembled = rig.events(&EventKind::RoundAssembled);
    assert_eq!(assembled.len(), 1);
    let reasons: Vec<String> = assembled[0].data["degraded"]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("capture budget dropped 2 oldest unpinned")),
        "the drop is reported with its count: {reasons:?} / {}",
        assembled[0].data
    );
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the round still commits"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

/// B-2: A missing feed degrades the request: the present feed's image is sent,
/// a text note names the missing feed, `frame.missing` is emitted, and the
/// round commits.
#[test]
fn b2_a_missing_feed_degrades_to_the_present_frame_a_text_note_and_frame_missing() {
    let mut rig = Rig::scripted(
        base_config(),
        vec![vec![event(done_event())]],
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.capture.feeds = vec![latest_feed(0), latest_feed(1)];
    one_round(&mut config);
    let _handle = rig.register(0, config);
    rig.host.stage_for_live(InputBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(vec![PreparedImage {
            url: "data:image/png;base64,PRESENT-FEED".to_owned(),
            width: 8,
            height: 8,
            pinned: false,
            captured_us: NOW,
            annotations: Vec::new(),
        }]),
        prepared_us: NOW,
        generation: 1,
    });
    assert_eq!(rig.fire("a"), 1);
    rig.settle();
    let requests = rig.requests();
    assert_eq!(requests.len(), 1, "the degraded request is sent");
    let content = suffix_content(&requests[0]);
    let urls = image_urls(&requests[0]);
    assert_eq!(
        urls,
        vec!["data:image/png;base64,PRESENT-FEED".to_owned()],
        "the present feed's frame is sent"
    );
    assert!(
        texts(&requests[0])
            .iter()
            .any(|text| text.contains("[host] feed 1: no frame in the requested window")),
        "the suffix says which feed is short: {:?}",
        texts(&requests[0])
    );
    assert!(
        content
            .iter()
            .any(|part| part["text"] == "look at the screen"),
        "the configured observation text is kept"
    );
    let missing = rig.events(&EventKind::FrameMissing);
    assert_eq!(missing.len(), 1, "one frame.missing event");
    assert_eq!(
        missing[0].data["feed"],
        json!(1),
        "it names the feed that is missing"
    );
    assert!(missing[0].data["reason"].is_string(), "it carries a reason");
    let assembled = one_event(
        &rig.events(&EventKind::RoundAssembled),
        &EventKind::RoundAssembled,
    );
    assert_eq!(assembled.data["missing_feeds"], json!([1]));
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the degraded round still commits"
    );
    assert_eq!(rig.count(&EventKind::RoundFinished), 1);
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

/// B-3: History compaction that needs an authorization is planned and
/// reported, never executed; the host degrades its own suffix and still sends
/// the request.
#[test]
fn b3_compaction_that_needs_an_authorization_is_planned_reported_and_not_executed() {
    let mut rig = Rig::scripted(
        base_config(),
        vec![
            vec![
                event(TransportEvent::TextDelta("ok".to_owned())),
                event(done_event()),
            ],
            vec![event(done_event())],
        ],
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.capture.feeds = vec![latest_feed(0)];
    // Auto renewal keeps the instance Running after the silent first round, so
    // the second round is started by the test's own fire (no Grace round).
    config.lifecycle.renew_mode = RenewMode::Auto;
    let handle = rig.register(0, config);
    rig.host.stage_for_live(InputBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(vec![PreparedImage {
            url: "data:image/png;base64,0000".to_owned(),
            width: 64,
            height: 48,
            pinned: false,
            captured_us: NOW,
            annotations: Vec::new(),
        }]),
        prepared_us: NOW,
        generation: 1,
    });
    assert_eq!(rig.fire("a"), 1);
    rig.settle();
    assert_eq!(rig.requests().len(), 1, "the first round sent its request");
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the first branch committed"
    );

    let images: Vec<PreparedImage> = (0..1_000)
        .map(|index| PreparedImage {
            url: format!("data:image/png;base64,{index:04}"),
            width: 4_000,
            height: 4_000,
            pinned: false,
            captured_us: NOW,
            annotations: Vec::new(),
        })
        .collect();
    rig.host.stage_for_live(InputBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(images),
        prepared_us: NOW,
        generation: 1,
    });
    assert_eq!(rig.fire("a"), 1, "the second round is admitted");
    rig.settle();
    let requests = rig.requests();
    assert_eq!(
        requests.len(),
        2,
        "the degraded request was sent instead of failing"
    );
    let content = suffix_content(&requests[1]);
    assert!(
        content.len() < 1_000,
        "the suffix was degraded to fit the window: {} parts",
        content.len()
    );
    let assembled = rig.events(&EventKind::RoundAssembled);
    assert_eq!(assembled.len(), 2);
    let reasons: Vec<String> = assembled[1].data["degraded"]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("authorization") && reason.contains("none executed")),
        "the deferred compaction is reported: {reasons:?} / {}",
        assembled[1].data
    );
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        2,
        "both rounds committed"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    // The committed history was not edited: the first round's output is still
    // on the branch the second round was assembled from.
    assert_eq!(
        rig.status(handle),
        Status::Running,
        "Auto renewal kept the instance"
    );
}

/// B-4: A request that cannot be degraded inside the window fails with
/// `OverBudget` and the reason; nothing over the window is ever sent.
#[test]
fn b4_a_request_that_cannot_be_degraded_fails_with_over_budget_and_is_never_sent() {
    let mut rig = Rig::repeating(
        base_config(),
        vec![event(call_event("c1", "renew", "{}")), event(done_event())],
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.input.tools.tail.clear();
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "x".repeat(65_000),
        ..Default::default()
    }];
    config.limits.max_fires = Some(500);
    let _handle = rig.register(0, config);
    let mut rounds = 0;
    while rig.count(&EventKind::RoundAborted) == 0 && rounds < 300 {
        assert_eq!(rig.fire("a"), 1, "round {rounds} is due");
        rig.settle();
        rounds += 1;
    }
    assert!(
        rounds > 1,
        "the branch grew until it outgrew the window ({rounds} rounds)"
    );
    assert_eq!(
        rig.requests().len(),
        rig.count(&EventKind::RoundAssembled),
        "a round that could not be assembled never sent a request"
    );
    let aborted = rig.events(&EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "exactly one round was refused");
    let reason = aborted[0].data["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("OverBudget"),
        "the failure names the budget: {}",
        aborted[0].data
    );
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        rounds - 1,
        "every other round committed"
    );
    assert_eq!(rig.count(&EventKind::RoundFinished), rounds - 1);
}

/// B-5: `output.actions` and `output.max_actions` are hard boundaries: the
/// click is refused for the action whitelist, the first speak runs, the
/// second speak is refused for the action count, and each refusal is reported.
#[test]
fn b5_output_actions_and_max_actions_refuse_intents_outside_the_boundary() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    config.output.actions = vec!["speak".to_owned()];
    config.output.max_actions = 1;
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(call_event("c2", "speak", r#"{"text":"first"}"#)));
    assert!(sink.send(call_event("c3", "speak", r#"{"text":"second"}"#)));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert!(rig.acts().is_empty(), "the click is outside output.actions");
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        1,
        "only the first speak was queued in the kernel"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 0);
    assert_eq!(
        rig.spoken(),
        vec!["first".to_owned()],
        "only the first speak is inside the boundary"
    );
    let refused = refused_reasons(&rig.refused());
    assert_eq!(refused.len(), 2, "two intents were refused: {refused:?}");
    assert_eq!(refused[0].0, "click");
    assert!(
        refused[0].1.contains("not allowed"),
        "the click names the whitelist: {refused:?}"
    );
    assert_eq!(refused[1].0, "speak");
    assert!(
        refused[1].1.contains("action limit"),
        "the second speak names the count limit: {refused:?}"
    );
    assert_eq!(rig.count(&EventKind::RoundCommitted), 1);
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

/// B-6: `max_actions = 2` lets two actions through and refuses the third with
/// the action-limit reason; the round still commits.
#[test]
fn b6_max_actions_refuses_the_actions_beyond_the_limit_and_the_round_still_commits() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    config.output.max_actions = 2;
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(call_event("c1", "speak", r#"{"text":"a"}"#)));
    assert!(sink.send(call_event("c2", "speak", r#"{"text":"b"}"#)));
    assert!(sink.send(call_event("c3", "speak", r#"{"text":"c"}"#)));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(
        rig.spoken(),
        vec!["a".to_owned(), "b".to_owned()],
        "exactly two actions ran"
    );
    assert_eq!(
        rig.count(&EventKind::EffectQueued),
        2,
        "two speaks were queued"
    );
    let refused = refused_reasons(&rig.refused());
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].0, "speak");
    assert!(refused[0].1.contains("action limit"), "{refused:?}");
    assert_eq!(
        rig.count(&EventKind::RoundCommitted),
        1,
        "the round still commits"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

// ===========================================================================
// A: admission and the voice reservation
// ===========================================================================

fn admission_config(limits: AdmissionConfig) -> HostConfig {
    let mut config = base_config();
    config.concurrency.admission = Some(limits);
    config
}

/// A-1: A normal round refused by the RPM limit does not start, and the bus
/// carries an admission event with the reason. **This case is expected to fail
/// on the baseline: the host defers silently and emits neither admission.wait
/// nor admission.denied.**
#[test]
fn a1_a_normal_round_refused_by_the_rpm_limit_reports_the_refusal_with_a_reason_event() {
    let mut rig = Rig::manual(
        admission_config(AdmissionConfig {
            base_rpm: 1,
            hard_rpm: 1,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        }),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut a = model_trigger("a", Protocol::Functions);
    a.limits.max_fires = Some(10);
    let mut b = model_trigger("b", Protocol::Functions);
    b.limits.max_fires = Some(10);
    let _a = rig.register(0, a);
    let b_handle = rig.register(1, b);
    assert_eq!(rig.fire("a"), 1, "the first normal round is admitted");
    assert_eq!(
        rig.fire("b"),
        0,
        "the second normal round is refused by the RPM limit"
    );
    assert_eq!(rig.streams(), 1, "only one model stream was opened");
    for _ in 0..10 {
        rig.step();
    }
    assert_eq!(
        rig.streams(),
        1,
        "the refused round did not start while the window is spent"
    );
    assert_eq!(rig.host.llm_rounds().len(), 1);
    assert_eq!(
        rig.host.kernel().admission_charges().1 > 0,
        true,
        "the kernel counted the refusal"
    );
    // The audit requirement: an admission refusal or wait is explainable from
    // the event bus, attributed to the refused Trigger with a reason.
    let denied = rig.events(&EventKind::AdmissionDenied);
    let waits = rig.events(&EventKind::AdmissionWait);
    assert!(
        !denied.is_empty() || !waits.is_empty(),
        "no admission.denied / admission.wait event explains the refusal of {:?}: kinds={:?}",
        b_handle,
        rig.kinds()
    );
    let explained: Vec<&ObsEvent> = denied.iter().chain(waits.iter()).collect();
    assert!(
        explained.iter().any(|event| event.trigger == Some(b_handle)
            && event.data["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())),
        "the admission event names the refused Trigger and a reason: {:?}",
        explained
            .iter()
            .map(|event| (&event.kind, &event.trigger, &event.data))
            .collect::<Vec<_>>()
    );
    // Let the first stream end (renewing, so no Grace round follows) so the
    // test leaves nothing in flight.
    let sink = rig.sink(0);
    assert!(sink.send(call_event("c1", "renew", "{}")));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
}

/// A-2: A due periodic round deferred by the concurrency limit does not start
/// while the only slot is busy, and starts by itself once the first round ends
/// and the admission window allows it.
#[test]
fn a2_a_normal_round_deferred_by_the_concurrency_limit_starts_when_the_slot_frees() {
    // Use the hand-driven transport, not scripted producer threads. A scripted
    // worker can deliver A's renew+Completed while the first host.step is still
    // draining; the scheduler may then legitimately finish A and admit B in a
    // later pass at the same logical instant. Cumulative scripted requests are
    // therefore not an ownership oracle. Here only this test can open A's
    // stream or answer it, so a second request while A is unanswered is an
    // actual concurrency violation, and B's start can be checked against A's
    // finished event without depending on OS thread timing.
    let mut rig = Rig::manual(
        admission_config(AdmissionConfig {
            base_rpm: 60,
            hard_rpm: 90,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        }),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    // Both Triggers are due at the same instant; the lower slot gets the one
    // concurrency slot and the higher slot is refused, then retried.
    let due_us = 1_010 * MS;
    let periodic = |first_ms: u64, period_ms: u64| {
        let mut config = model_trigger("unused", Protocol::Functions);
        config.source.kind = SourceKind::Periodic;
        config.source.external = None;
        config.source.first_ms = Some(first_ms);
        config.source.period_ms = Some(period_ms);
        config.limits.max_fires = Some(10);
        config.limits.budget.rpm_class = RpmClass::Reserved;
        config
    };
    let a_handle = rig.register(0, periodic(1_010, 120_000));
    let b_handle = rig.register(1, periodic(1_010, 120_000));
    while rig.now < due_us {
        rig.advance(MS);
    }
    rig.advance(MS);
    // A is parked unanswered on the sole slot. No background producer exists,
    // so these hand-driven state/event checks cannot race a completed reply.
    assert_eq!(rig.streams(), 1, "one concurrency slot: only one round starts");
    assert_eq!(rig.host.llm_rounds().len(), 1, "the first round occupies the slot");
    assert_eq!(rig.host.llm_rounds()[0].source, a_handle, "A, the lower due slot, owns the only stream");
    assert_eq!(rig.count(&EventKind::RoundStarted), 1, "only A has a RoundStarted event while it owns the slot");
    assert_eq!(rig.count(&EventKind::RoundFinished), 0, "A is still held open: no round has finished yet");
    assert_eq!(rig.count(&EventKind::RoundStarted).saturating_sub(rig.count(&EventKind::RoundFinished)), 1, "exactly one live model round is held");
    assert!(rig.host.kernel().admission_charges().1 > 0, "the kernel counted the refusal");
    // Hold A open and keep stepping the manual clock: B is due but cannot open
    // a second request, and no asynchronous reply can finish A behind our back.
    for _ in 0..4 {
        rig.step();
    }
    assert_eq!(rig.streams(), 1, "while A is unanswered, the sole concurrency slot opens no second request");
    assert_eq!(rig.host.llm_rounds().len(), 1, "A alone remains in flight across held steps");
    assert_eq!(rig.host.llm_rounds()[0].source, a_handle, "the held round is still A");
    assert_eq!(rig.count(&EventKind::RoundStarted), 1, "B has no RoundStarted event while A is held");
    assert_eq!(rig.count(&EventKind::RoundFinished), 0, "A remains unfinished until this test replies");
    // Now explicitly deliver A's renew+Completed through its own sink.
    let sink = rig.sink(0);
    assert!(sink.send(call_event("c1", "renew", "{}")));
    assert!(sink.send(done_event()));
    // The first round renews and ends; its concurrency slot returns. With
    // enough RPM left the waiting Trigger is admitted in the same step, at
    // the release instant -- not one quota slot later (W1.2).
    assert!(
        rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1),
        "the first round finished"
    );
    let finished = rig.events(&EventKind::RoundFinished);
    let release_at = finished[0].at_us;
    let starts: Vec<(u64, Option<Handle>)> = rig
        .events(&EventKind::RoundStarted)
        .into_iter()
        .map(|event| (event.at_us, event.trigger))
        .collect();
    let b_starts: Vec<_> = starts
        .iter()
        .filter(|(_, trigger)| *trigger == Some(b_handle))
        .collect();
    assert_eq!(
        b_starts.len(),
        1,
        "the waiting Trigger starts exactly once: {starts:?}"
    );
    assert_eq!(
        b_starts[0].0, release_at,
        "the released slot starts the waiter in the release step: {starts:?}, finished={:?}",
        finished.iter().map(|event| event.at_us).collect::<Vec<_>>()
    );
    assert_eq!(rig.streams(), 2, "the released slot opens the second stream");
    assert_eq!(
        rig.host.llm_rounds().len(),
        1,
        "only the second round is in flight after the release step"
    );
    assert_eq!(
        rig.host.llm_rounds()[0].source,
        b_handle,
        "the deferred Trigger is the one that starts"
    );
    assert_eq!(
        rig.host.kernel().admission_charges(),
        (2, 1),
        "both rounds are charged once; the single concurrency refusal is not repeated"
    );
    // B owns the only slot now; explicitly deliver its scripted renew+Completed
    // through the second manual sink. No worker thread can do this early.
    let sink_b = rig.sink(1);
    assert!(sink_b.send(call_event("c2", "renew", "{}")));
    assert!(sink_b.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 2));
    rig.settle();
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
    assert_eq!(rig.host.kernel().admission_charges(), (2, 1), "answering B changes neither charge nor the single refusal");
}

/// A-3: The voice reservation is not taken by normal traffic: normal rounds
/// spend the shared quota, the next normal round is refused, and a voice round
/// is still admitted on its own lane.
#[test]
fn a3_the_voice_reservation_is_not_taken_by_normal_traffic() {
    let mut rig = Rig::manual(
        admission_config(AdmissionConfig {
            base_rpm: 2,
            hard_rpm: 3,
            voice_rpm: 1,
            concurrency: 2,
            voice_slots: 1,
        }),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut normal = model_trigger("n", Protocol::Functions);
    normal.limits.max_fires = Some(10);
    let mut voice = model_trigger("v", Protocol::Functions);
    voice.limits.max_fires = Some(10);
    voice.limits.budget.rpm_class = RpmClass::Voice;
    let _normal = rig.register(0, normal);
    let voice_handle = rig.register(1, voice);
    assert!(
        rig.host.kernel_mut().bind_voice(voice_handle).is_some(),
        "the host bound the voice Trigger to the reservation"
    );
    assert_eq!(rig.fire("n"), 1, "the first normal round is admitted");
    assert_eq!(rig.host.llm_rounds().len(), 1);
    assert_eq!(
        rig.fire("n"),
        0,
        "the shared quota is spent: a second normal round is refused"
    );
    assert_eq!(rig.streams(), 1);
    assert_eq!(
        rig.fire("v"),
        1,
        "the voice round is admitted on its reserved lane"
    );
    assert_eq!(
        rig.host.llm_rounds().len(),
        2,
        "the voice round is in flight beside the normal one"
    );
    assert!(
        rig.host
            .llm_rounds()
            .iter()
            .any(|round| round.source == voice_handle),
        "the admitted round belongs to the voice Trigger"
    );
    assert_eq!(rig.streams(), 2);
    // Neither the normal traffic nor a third normal event can consume the
    // reserved voice lane.
    assert_eq!(
        rig.fire("n"),
        0,
        "normal traffic still cannot pass the shared quota"
    );
    assert_eq!(rig.streams(), 2, "no third stream was opened");
    // Clean up both in-flight rounds.
    let ids: Vec<_> = rig.host.llm_rounds().iter().map(|round| round.id).collect();
    for id in ids {
        llm::cancel_round(&mut rig.host, id, "the test is done", rig.now);
    }
    rig.settle();
    assert_eq!(rig.count(&EventKind::RoundAborted), 2);
}

// ===========================================================================
// O: observability, the latency report, the panel and the sink pump
// ===========================================================================

fn stage_order(events: &[ObsEvent], round: u64) -> Vec<(String, u64)> {
    events
        .iter()
        .filter(|event| event.round == Some(round))
        .map(|event| (event.kind.as_str().to_owned(), event.seq))
        .collect()
}

/// O-1: Every committed round emits started, assembled, first_token,
/// first_action, committed and finished exactly once, on the round's Trigger,
/// and their sequence numbers strictly increase in that order. The bus itself
/// is strictly increasing.
#[test]
fn o1_every_round_emits_its_stages_once_and_in_strictly_increasing_sequence_order() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.limits.max_fires = Some(2);
    let handle = rig.register(0, config);
    for round in 0..2 {
        assert_eq!(rig.fire("a"), 1, "round {round} is due");
        let sink = rig.sink(round);
        assert!(sink.send(click_call("c1", 10, 20)));
        assert!(sink.send(call_event("c2", "renew", "{}")));
        assert!(sink.send(done_event()));
        assert!(
            rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished)
                == round + 1),
            "round {round} finished"
        );
        rig.settle();
    }
    let snapshot = rig.host.bus().snapshot(0);
    assert!(!snapshot.is_empty());
    for pair in snapshot.windows(2) {
        assert!(
            pair[1].seq > pair[0].seq,
            "bus sequence numbers strictly increase: {} then {}",
            pair[0].seq,
            pair[1].seq
        );
    }
    let rounds: Vec<u64> = rig
        .events(&EventKind::RoundStarted)
        .iter()
        .filter_map(|event| event.round)
        .collect();
    assert_eq!(rounds.len(), 2, "two rounds started");
    for (index, round) in rounds.iter().enumerate() {
        let stages = [
            (EventKind::RoundStarted, "round.started"),
            (EventKind::RoundAssembled, "round.assembled"),
            (EventKind::RoundFirstToken, "round.first_token"),
            (EventKind::EffectQueued, "effect.queued"),
            (EventKind::EffectDispatched, "effect.dispatched"),
            // `round.first_action` is stamped with the dispatch instant and
            // emitted at the end of the same step's synchronisation, after
            // the dispatch event it derives from.
            (EventKind::RoundFirstAction, "round.first_action"),
            (EventKind::EffectApplied, "effect.applied"),
            (EventKind::RoundCommitted, "round.committed"),
            (EventKind::RoundFinished, "round.finished"),
        ];
        let mut previous = 0u64;
        for (kind, name) in stages {
            let matching: Vec<&ObsEvent> = snapshot
                .iter()
                .filter(|event| event.round == Some(*round) && event.kind == kind)
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "round {round}: exactly one {name} for {:?}",
                stage_order(&snapshot, *round)
            );
            assert_eq!(
                matching[0].trigger,
                Some(handle),
                "round {round}: {name} names the Trigger"
            );
            assert!(
                matching[0].seq > previous,
                "round {round}: {name} ({}) follows the previous stage ({previous})",
                matching[0].seq
            );
            previous = matching[0].seq;
            let _ = index;
        }
        assert_eq!(
            snapshot
                .iter()
                .filter(|event| event.round == Some(*round) && event.kind == EventKind::RoundAborted)
                .count(),
            0,
            "round {round} was not aborted"
        );
        // The per-stage clock never runs backwards either.
        let stamps: Vec<u64> = snapshot
            .iter()
            .filter(|event| event.round == Some(*round) && event.trigger == Some(handle))
            .map(|event| event.at_us)
            .collect();
        for pair in stamps.windows(2) {
            assert!(
                pair[1] >= pair[0],
                "round {round}: at_us never runs backwards: {stamps:?}"
            );
        }
    }
}

/// O-2: A round whose stream closes without a terminal event emits
/// `round.aborted` with the reason and neither committed, finished nor a
/// timeline sample.
#[test]
fn o2_an_aborted_round_emits_round_aborted_and_no_commit_finish_or_timeline() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.take_sink(0);
    assert!(sink.send(TransportEvent::TextDelta("half a sentence".to_owned())));
    drop(sink);
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundAborted) == 1));
    rig.settle();
    let snapshot = rig.host.bus().snapshot(0);
    let round = one_event(&snapshot, &EventKind::RoundStarted)
        .round
        .expect("a round id");
    assert_eq!(
        one_event(&snapshot, &EventKind::RoundAssembled).round,
        Some(round)
    );
    assert_eq!(
        one_event(&snapshot, &EventKind::RoundFirstToken).round,
        Some(round)
    );
    let aborted = one_event(&snapshot, &EventKind::RoundAborted);
    assert_eq!(aborted.round, Some(round));
    assert_eq!(aborted.trigger, Some(handle));
    assert_eq!(
        aborted.data["reason"],
        json!("the transport closed without a terminal event"),
        "the abort carries the documented reason"
    );
    assert!(rig.events(&EventKind::RoundCommitted).is_empty());
    assert!(rig.events(&EventKind::RoundFinished).is_empty());
    assert!(
        rig.timeline_events().is_empty(),
        "an aborted round is not written to the latency store"
    );
    assert_eq!(rig.host.latency().bucket_count(), 0);
    assert!(rig.acts().is_empty());
}

/// O-3: Twenty successful rounds with an action each: every `round.timeline`
/// event carries all ten observed stages as numbers in a consistent order, and
/// the host's T-L1 latency store records every round under the route's own
/// bucket, where the quantiles are available.
#[test]
fn o3_round_timeline_stages_are_valued_and_enter_the_t_l1_bucket() {
    let mut rig = Rig::repeating(
        base_config(),
        vec![
            event(click_call("c1", 10, 20)),
            event(call_event("c2", "renew", "{}")),
            event(done_event()),
        ],
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.context.follow = false;
    config.limits.max_fires = Some(40);
    let _handle = rig.register(0, config);
    const ROUNDS: usize = 20;
    for round in 0..ROUNDS {
        assert_eq!(rig.fire("a"), 1, "round {round} is due");
        let ok = rig.until(BOUND, |rig| {
            rig.count(&EventKind::RoundFinished) == round + 1
        });
        assert!(ok, "round {round} finished; kinds={:?}", rig.kinds());
        rig.settle();
    }
    let snapshot = rig.host.bus().snapshot(0);
    let timelines: Vec<&ObsEvent> = snapshot
        .iter()
        .filter(|event| event.kind == EventKind::Other("round.timeline".to_owned()))
        .collect();
    assert_eq!(
        timelines.len(),
        ROUNDS,
        "one timeline event per committed round"
    );
    let stages = [
        "input_ready_us",
        "sent_us",
        "first_byte_us",
        "first_token_us",
        "first_intent_us",
        "first_action_us",
        "commit_start_us",
        "commit_end_us",
        "receipt_us",
        "round_end_us",
    ];
    for timeline in &timelines {
        let mut values = Vec::new();
        for stage in stages {
            let value = timeline.data[stage]
                .as_u64()
                .unwrap_or_else(|| panic!("{} has no value: {}", stage, timeline.data));
            values.push((stage, value));
        }
        let value = |name: &str| values.iter().find(|(stage, _)| *stage == name).unwrap().1;
        let sent = value("sent_us");
        assert_eq!(
            value("input_ready_us"),
            sent,
            "input_ready and sent are the same step"
        );
        assert!(sent <= value("first_byte_us"), "{values:?}");
        assert!(
            value("first_byte_us") <= value("first_token_us"),
            "{values:?}"
        );
        assert!(
            value("first_token_us") <= value("first_intent_us"),
            "{values:?}"
        );
        assert!(
            value("first_intent_us") <= value("first_action_us"),
            "{values:?}"
        );
        assert_eq!(
            value("commit_start_us"),
            value("first_action_us"),
            "{values:?}"
        );
        assert!(
            value("commit_start_us") <= value("commit_end_us"),
            "{values:?}"
        );
        assert!(
            value("first_action_us") <= value("receipt_us"),
            "{values:?}"
        );
        assert_eq!(value("commit_end_us"), value("receipt_us"), "{values:?}");
        assert!(
            value("round_end_us") >= value("first_token_us"),
            "{values:?}"
        );
        assert!(value("round_end_us") >= sent, "{values:?}");
    }
    assert_eq!(
        rig.host.latency().bucket_count(),
        1,
        "every round shares one T-L1 bucket"
    );
    let key = rig.host.latency().key(
        "deepseek-flash",
        "",
        WireEffort::None,
        WireProtocol::Functions,
        ImageLoad::default(),
    );
    let timing = rig.host.latency().snapshot(&key);
    let ttft = timing.ttft.expect("the bucket has enough TTFT samples");
    let ttfa = timing.ttfa.expect("the bucket has enough TTFA samples");
    let response = timing
        .response
        .expect("the bucket has enough response samples");
    let commit = timing
        .device_commit
        .expect("the bucket has enough device-commit samples");
    assert_eq!(ttft.samples, ROUNDS, "one TTFT sample per round");
    assert_eq!(ttfa.samples, ROUNDS, "one TTFA sample per round");
    assert_eq!(response.samples, ROUNDS, "one response sample per round");
    assert_eq!(commit.samples, ROUNDS, "one device-commit sample per round");
    assert!(ttft.p50_us <= ttft.p95_us);
    assert!(ttfa.p50_us <= ttfa.p95_us);
    assert!(response.p50_us <= response.p95_us);
    assert!(commit.p50_us <= commit.p95_us);
}

/// O-4: `LatencyReport::from_events` over this suite's own bus snapshot
/// restores every stage the vocabulary carries, leaves the stages with no
/// event kind empty, and its quantiles are the nearest-rank values of the
/// rounds' own durations.
#[test]
fn o4_latency_report_from_events_restores_stages_and_quantiles_without_inventing_missing_ones() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.limits.max_fires = Some(10);
    let _handle = rig.register(0, config);
    // Different waits before the first output give the rounds different
    // first-token durations.
    const ROUNDS: usize = 4;
    let pauses = [3usize, 1, 5, 2];
    for (index, pause) in pauses.into_iter().enumerate() {
        assert_eq!(rig.fire("a"), 1, "round {index} is due");
        for _ in 0..pause {
            rig.step();
        }
        let sink = rig.sink(index);
        assert!(sink.send(click_call("c1", 10, 20)));
        assert!(sink.send(call_event("c2", "renew", "{}")));
        assert!(sink.send(done_event()));
        assert!(
            rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished)
                == index + 1),
            "round {index} finished"
        );
        rig.settle();
    }
    let snapshot = rig.host.bus().snapshot(0);
    let report = LatencyReport::from_events(&snapshot);
    assert_eq!(report.events, snapshot.len() as u64);
    assert_eq!(report.rounds.len(), ROUNDS, "every round is reported");
    assert_eq!(
        report.stages_without_event,
        vec![
            Stage::RequestSent,
            Stage::FirstCompleteAction,
            Stage::VisibleChange
        ]
    );
    // The timeline events are the source of the expected durations.
    let mut timelines: Vec<&ObsEvent> = snapshot
        .iter()
        .filter(|event| event.kind == EventKind::Other("round.timeline".to_owned()))
        .collect();
    timelines.sort_by_key(|event| event.round);
    assert_eq!(timelines.len(), ROUNDS);
    let mut expected_ttft = Vec::new();
    let mut expected_ttfa = Vec::new();
    let mut expected_device = Vec::new();
    for (index, timeline) in timelines.iter().enumerate() {
        let round_id = timeline.round.expect("the timeline names its round");
        let round = report
            .round(round_id)
            .unwrap_or_else(|| panic!("round {round_id} is in the report"));
        let sent = timeline.data["sent_us"].as_u64().unwrap();
        let first_token = timeline.data["first_token_us"].as_u64().unwrap();
        let first_action = timeline.data["first_action_us"].as_u64().unwrap();
        let commit_start = timeline.data["commit_start_us"].as_u64().unwrap();
        let commit_end = timeline.data["commit_end_us"].as_u64().unwrap();
        // Restored stages that the events carry.
        for (stage, value) in [
            (Stage::PlanFired, round.stages.plan_fired_us),
            (Stage::FirstToken, round.stages.first_token_us),
            (Stage::ResourcesHeld, round.stages.resources_held_us),
            (Stage::DeviceAck, round.stages.device_ack_us),
            (Stage::Committed, round.stages.committed_us),
            (Stage::Finished, round.stages.finished_us),
        ] {
            assert!(
                value.is_some(),
                "round {index}: stage {stage:?} is restored: {}",
                round.stages.get(stage).is_some()
            );
            assert!(
                !round.stages.missing().contains(&stage),
                "round {index}: {stage:?} is not missing"
            );
        }
        assert_eq!(
            round.stages.started_us,
            Some(sent),
            "started is the round.started event's instant"
        );
        assert_eq!(
            round.stages.assembled_us,
            Some(sent),
            "assembled is the round.assembled event's instant"
        );
        assert_eq!(round.stages.first_token_us, Some(first_token));
        assert_eq!(round.stages.resources_held_us, Some(first_action));
        assert!(
            round.stages.committed_us.is_some(),
            "round {index}: the commit stage is restored"
        );
        assert!(
            round.stages.committed_us.unwrap() >= commit_start,
            "round {index}: the commit follows its start"
        );
        // Stages no event kind carries stay empty and are named as missing.
        for stage in [
            Stage::RequestSent,
            Stage::FirstCompleteAction,
            Stage::VisibleChange,
            Stage::Enqueued,
        ] {
            assert_eq!(
                round.stages.get(stage),
                None,
                "round {index}: {stage:?} stays empty"
            );
            assert!(
                round.stages.missing().contains(&stage),
                "round {index}: {stage:?} is listed as missing"
            );
        }
        // Durations are the differences of the events' own instants.
        assert_eq!(round.durations.to_first_token_us, Some(first_token - sent));
        assert_eq!(
            round.durations.to_resources_held_us,
            Some(first_action - sent)
        );
        assert_eq!(
            round.durations.to_device_ack_us,
            round.stages.device_ack_us.map(|ack| ack - sent)
        );
        assert_eq!(
            round.durations.to_commit_us,
            round.stages.committed_us.map(|at| at - sent)
        );
        assert_eq!(
            round.durations.first_device_commit_us,
            Some(commit_end - commit_start)
        );
        assert_eq!(
            round.contradictions, 0,
            "round {index} has no contradictory stages"
        );
        assert_eq!(round.target.as_deref(), Some("llm"));
        assert_eq!(
            round.outcome.is_some(),
            true,
            "round {index} reports its outcome"
        );
        // The event bucket knows the route parts the events carry.
        assert_eq!(round.bucket.provider.as_deref(), Some(""));
        assert_eq!(round.bucket.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(round.bucket.protocol, Some(WireProtocol::Functions));
        expected_ttft.push(first_token - sent);
        expected_ttfa.push(first_action - sent);
        expected_device.push(commit_end - commit_start);
    }
    // Coverage: the stage counts are exactly the rounds that carry each stage.
    let coverage = |stage: Stage| {
        report
            .coverage
            .iter()
            .find(|entry| entry.stage == stage)
            .map(|entry| entry.rounds)
            .unwrap()
    };
    assert_eq!(
        coverage(Stage::PlanFired),
        ROUNDS as u64,
        "each round owns its trigger.fired"
    );
    assert_eq!(coverage(Stage::FirstToken), ROUNDS as u64);
    assert_eq!(coverage(Stage::ResourcesHeld), ROUNDS as u64);
    assert_eq!(coverage(Stage::DeviceAck), ROUNDS as u64);
    assert_eq!(coverage(Stage::Committed), ROUNDS as u64);
    assert_eq!(coverage(Stage::Finished), ROUNDS as u64);
    assert_eq!(
        coverage(Stage::Enqueued),
        0,
        "no program.enqueued in a model round"
    );
    assert_eq!(coverage(Stage::RequestSent), 0);
    // Quantiles: nearest rank over the rounds' own samples.
    for (label, samples, stats) in [
        (
            "to_first_token",
            expected_ttft.clone(),
            report.overall.to_first_token.clone(),
        ),
        (
            "to_resources_held",
            expected_ttfa.clone(),
            report.overall.to_resources_held.clone(),
        ),
        (
            "first_device_commit",
            expected_device.clone(),
            report.overall.first_device_commit.clone(),
        ),
    ] {
        let mut sorted = samples.clone();
        sorted.sort_unstable();
        assert_eq!(stats.count, ROUNDS as u64, "{label}: count");
        assert_eq!(stats.min, Some(sorted[0]), "{label}: min");
        assert_eq!(stats.max, Some(sorted[ROUNDS - 1]), "{label}: max");
        assert_eq!(
            stats.p50,
            Some(nearest_rank(&sorted, 50)),
            "{label}: p50 of {sorted:?}"
        );
        assert_eq!(
            stats.p90,
            Some(nearest_rank(&sorted, 90)),
            "{label}: p90 of {sorted:?}"
        );
        assert_eq!(
            stats.p99,
            Some(nearest_rank(&sorted, 99)),
            "{label}: p99 of {sorted:?}"
        );
    }
    // The rounds share one event bucket. The route parts the host events do
    // not carry (effort, image load) stay unknown rather than being invented.
    assert_eq!(
        report.buckets.len(),
        1,
        "one bucket for four identical routes"
    );
    assert_eq!(report.buckets[0].rounds, ROUNDS as u64);
    assert_eq!(
        report.buckets[0].bucket.effort, None,
        "no event caried the effort"
    );
    assert_eq!(
        report.buckets[0].bucket.image_tier, None,
        "no event carried the image load"
    );
    assert_eq!(
        report.buckets[0].stats.to_first_token, report.overall.to_first_token,
        "the single bucket holds every sample"
    );
    assert_eq!(
        report.buckets[0].stats.to_resources_held,
        report.overall.to_resources_held
    );
}

/// A minimal loopback HTTP GET for the panel server.
struct HttpResponse {
    status: u16,
    body: String,
}

fn http_get(addr: SocketAddr, target: &str) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect to the panel");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        addr.port()
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let status = head
        .split(" ")
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    HttpResponse {
        status,
        body: body.to_owned(),
    }
}

/// O-5: The panel's default view does not carry raw event data; `raw=1` does.
/// The host's own degraded round and an event carrying page/model text are
/// both checked through the shipped `PanelServer` on the host's own bus.
#[test]
fn o5_the_panel_default_view_hides_raw_data_that_raw_1_returns() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.capture.budget.max_images = Some(1);
    config.capture.feeds = vec![latest_feed(0)];
    one_round(&mut config);
    let handle = rig.register(0, config);
    rig.host.stage_for_live(InputBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(vec![
            PreparedImage {
                url: "data:image/png;base64,ONE".to_owned(),
                width: 64,
                height: 48,
                pinned: false,
                captured_us: NOW - 2_000,
                annotations: Vec::new(),
            },
            PreparedImage {
                url: "data:image/png;base64,TWO".to_owned(),
                width: 64,
                height: 48,
                pinned: false,
                captured_us: NOW - 1_000,
                annotations: Vec::new(),
            },
        ]),
        prepared_us: NOW - 1_000,
        generation: 1,
    });
    let bus = rig.host.bus().clone();
    let estop: hyperreactor_kernel::obs::EstopHandler = Arc::new(|_| {});
    let mut server = PanelServer::bind_with(
        bus.clone(),
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind the panel on a free loopback port");
    let addr = server.local_addr();

    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 10, 20)));
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    // A page-text marker on an event of the same bus: it must not reach the
    // default view, and must reach the raw one.
    const MARKER: &str = "PRIVATE-PAGE-TEXT-MARKER";
    bus.emit(
        rig.now,
        EventKind::EffectQueued,
        Some(handle),
        Some(1),
        json!({"effect_id": 99, "op": "click", "text": MARKER, "url": "https://secret.invalid/x"}),
    );

    let plain = http_get(addr, "/events");
    assert_eq!(plain.status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&plain.body).expect("json")["raw"],
        json!(false),
        "the default view is not the raw view"
    );
    assert!(
        plain.body.contains("round.assembled"),
        "the default view still carries the round stages"
    );
    assert!(
        !plain.body.contains(MARKER),
        "raw page text must not be sent by default"
    );
    assert!(
        !plain.body.contains("secret.invalid"),
        "raw URLs must not be sent by default"
    );
    assert!(
        !plain.body.contains("capture budget"),
        "the raw degradation detail is not in the default event view: {}",
        &plain.body[..plain.body.len().min(600)]
    );
    let plain_events: Value = serde_json::from_str(&plain.body).expect("json");
    let plain_events = plain_events["events"].as_array().expect("events array");
    let assembled = plain_events
        .iter()
        .find(|event| event["kind"] == "round.assembled")
        .expect("round.assembled in the default view");
    assert!(
        assembled["data"]["degraded"].is_null(),
        "degraded reasons are not whitelisted: {}",
        assembled["data"]
    );
    assert!(
        assembled["data"]["model"].is_null(),
        "the route model is not whitelisted in /events"
    );
    let marker = plain_events
        .iter()
        .find(|event| event["data"]["effect_id"] == 99)
        .expect("the marker event is present");
    assert_eq!(
        marker["data"]["op"],
        json!("click"),
        "the whitelisted fields stay visible"
    );
    assert!(
        marker["data"]["text"].is_null(),
        "the raw text field is stripped"
    );
    assert!(
        marker["data"]["url"].is_null(),
        "the raw URL field is stripped"
    );

    let raw = http_get(addr, "/events?raw=1");
    assert_eq!(raw.status, 200);
    assert_eq!(
        serde_json::from_str::<Value>(&raw.body).expect("json")["raw"],
        json!(true)
    );
    assert!(raw.body.contains(MARKER), "raw=1 returns the raw page text");
    assert!(
        raw.body.contains("secret.invalid"),
        "raw=1 returns the raw URL"
    );
    assert!(
        raw.body.contains("capture budget"),
        "raw=1 returns the degradation reason"
    );

    let summary = http_get(addr, "/summary");
    assert_eq!(summary.status, 200);
    assert!(
        !summary.body.contains(MARKER),
        "the summary never carries raw page text"
    );
    let summary_value: Value = serde_json::from_str(&summary.body).expect("summary json");
    assert!(
        summary_value["counts"]["rounds"].as_u64().unwrap_or(0) >= 1,
        "the summary folded the round: {}",
        summary.body
    );
    server.shutdown();
}

/// O-6: The `SinkPump` writes exactly the events the bus holds, in order and
/// without loss, and the JSONL report equals the report over the bus snapshot.
#[test]
fn o6_the_sink_pump_writes_exactly_the_events_the_bus_holds() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let dir = std::env::temp_dir().join(format!("hr-verify-stream-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("events.jsonl");
    let sink =
        Arc::new(JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open the JSONL sink"));
    let mut pump = SinkPump::start(rig.host.bus(), sink.clone());

    let mut config = model_trigger("a", Protocol::Functions);
    config.limits.max_fires = Some(10);
    let _handle = rig.register(0, config);
    const ROUNDS: usize = 3;
    for round in 0..ROUNDS {
        assert_eq!(rig.fire("a"), 1, "round {round} is due");
        let stream = rig.sink(round);
        assert!(stream.send(click_call("c1", 10, 20)));
        assert!(stream.send(call_event("c2", "renew", "{}")));
        assert!(stream.send(done_event()));
        assert!(
            rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished)
                == round + 1),
            "round {round} finished"
        );
        rig.settle();
    }
    pump.stop();
    sink.close();
    let written = std::fs::read_to_string(&path).expect("read the JSONL");
    let on_disk: Vec<ObsEvent> = written
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<ObsEvent>(line).expect("one event per line"))
        .collect();
    let snapshot = rig.host.bus().snapshot(0);
    assert_eq!(
        sink.stats().dropped,
        0,
        "the sink queue never dropped an event"
    );
    assert_eq!(
        sink.stats().written,
        snapshot.len() as u64,
        "every event was written once"
    );
    assert_eq!(
        on_disk.iter().map(|event| event.seq).collect::<Vec<_>>(),
        snapshot.iter().map(|event| event.seq).collect::<Vec<_>>(),
        "the JSONL sequence numbers are the bus sequence numbers, in order"
    );
    assert_eq!(
        on_disk
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        snapshot
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        "the JSONL kinds are the bus kinds, in order"
    );
    let from_jsonl =
        LatencyReport::from_jsonl(&written).expect("the JSONL is a valid report input");
    let from_events = LatencyReport::from_events(&snapshot);
    assert_eq!(
        from_jsonl, from_events,
        "the JSONL report equals the bus report"
    );
    assert_eq!(from_jsonl.rounds.len(), ROUNDS);
    for round in &from_jsonl.rounds {
        assert!(
            round.stages.first_token_us.is_some(),
            "round {} restored its first token",
            round.round
        );
        assert!(
            round.stages.resources_held_us.is_some(),
            "round {} restored its first action",
            round.round
        );
        assert!(
            round.stages.committed_us.is_some(),
            "round {} restored its commit",
            round.round
        );
        assert!(
            round.stages.finished_us.is_some(),
            "round {} restored its finish",
            round.round
        );
    }
    // Every event is a distinct sequence number and the sequence is gapless.
    let seqs: Vec<u64> = on_disk.iter().map(|event| event.seq).collect();
    assert_eq!(
        seqs,
        (1..=snapshot.len() as u64).collect::<Vec<_>>(),
        "no sequence number is missing"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// M: mutation controls (constructed inside the tests; product source untouched)
// ===========================================================================
// These cases do not verify a new requirement. They show that the key
// expectations above are discriminating: with the behaviour flipped inside the
// test, the very predicate S-1 / R-2 / B-1 assert on no longer holds.

/// M-1: S-1's predicate is "dispatched and round.first_action while the round
/// is in flight, before round.committed". With the input flipped (the stream
/// ends first, the action arrives afterwards) no dispatch precedes the commit:
/// an action that is not sealed before the end cannot satisfy S-1.
#[test]
fn m1_an_action_that_is_not_sealed_before_the_stream_ends_cannot_precede_the_commit() {
    let mut rig = Rig::manual(
        base_config(),
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    for index in 0..8 {
        assert!(sink.send(reasoning(&format!("thinking {index}"))));
    }
    // The stream ends without a seal.
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    // The action arrives only now, after the end.
    let _ = sink.send(click_call("c1", 10, 20));
    for _ in 0..10 {
        rig.step();
    }
    let snapshot = rig.host.bus().snapshot(0);
    let committed = one_event(&snapshot, &EventKind::RoundCommitted);
    assert!(
        rig.acts().is_empty(),
        "the action sealed after the end never runs: {:?}",
        rig.acts()
    );
    assert!(rig.events(&EventKind::EffectDispatched).is_empty());
    assert!(rig.events(&EventKind::RoundFirstAction).is_empty());
    assert!(
        !snapshot
            .iter()
            .any(|event| event.kind == EventKind::EffectDispatched && event.seq < committed.seq),
        "no dispatch precedes round.committed in the flipped input"
    );
    assert_eq!(
        committed.data["effects"],
        json!(0),
        "the commit carries no action"
    );
    assert_eq!(rig.count(&EventKind::RoundAborted), 0);
}

/// M-2: R-2's predicate is "with HID revoked while the second click waits,
/// only one act reaches the device". With the input flipped (no revocation)
/// the queued click is dispatched once the first settles: `acts == 1` is false.
#[test]
fn m2_without_the_revocation_the_queued_click_would_reach_the_device() {
    let device = RecordingDevice::new(scene("https://example.com/app", 1, 1));
    device.hold_acts(true);
    let mut rig = Rig::manual(base_config(), device, open_policy());
    let mut config = model_trigger("a", Protocol::Functions);
    one_round(&mut config);
    let _handle = rig.register(0, config);
    assert_eq!(rig.fire("a"), 1);
    let sink = rig.sink(0);
    assert!(sink.send(click_call("c1", 1, 2)));
    assert!(sink.send(click_call("c2", 3, 4)));
    rig.step();
    rig.step();
    assert_eq!(rig.count(&EventKind::EffectQueued), 2);
    assert_eq!(rig.count(&EventKind::EffectDispatched), 1);
    // No revocation here: the lease is simply released.
    rig.device.hold_acts(false);
    rig.device.start_acts();
    assert!(
        rig.until(BOUND, |rig| rig.count(&EventKind::EffectApplied) == 2),
        "the queued click is dispatched after the first settles"
    );
    assert!(sink.send(done_event()));
    assert!(rig.until(BOUND, |rig| rig.count(&EventKind::RoundFinished) == 1));
    rig.settle();
    assert_eq!(
        rig.acts().len(),
        2,
        "without the revocation both clicks reach the device"
    );
    assert_eq!(rig.count(&EventKind::EffectDispatched), 2);
    assert_eq!(rig.count(&EventKind::EffectApplied), 2);
}

/// M-3: B-1's predicate is "a budget of two images drops the two oldest
/// unpinned ones and reports it". With the input flipped (a budget of ten)
/// every image is sent and no capture-budget reason appears: B-1's two
/// assertions (two images kept, reason with count 2) would both fail.
#[test]
fn m3_without_the_capture_budget_the_images_are_neither_dropped_nor_explained() {
    let mut rig = Rig::scripted(
        base_config(),
        vec![vec![event(done_event())]],
        RecordingDevice::new(scene("https://example.com/app", 1, 1)),
        open_policy(),
    );
    let mut config = model_trigger("a", Protocol::Functions);
    config.capture.budget.max_images = Some(10);
    config.capture.feeds = vec![latest_feed(0)];
    one_round(&mut config);
    let _handle = rig.register(0, config);
    let image = |tag: &str, pinned: bool, captured_us: u64| PreparedImage {
        url: format!("data:image/png;base64,{tag}"),
        width: 64,
        height: 48,
        pinned,
        captured_us,
        annotations: Vec::new(),
    };
    rig.host.stage_for_live(InputBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(vec![
            image("OLDEST-UNPINNED", false, NOW - 4_000),
            image("OLDER-UNPINNED", false, NOW - 3_000),
            image("PINNED", true, NOW - 2_000),
            image("NEWEST-UNPINNED", false, NOW - 1_000),
        ]),
        prepared_us: NOW - 1_000,
        generation: 1,
    });
    assert_eq!(rig.fire("a"), 1);
    rig.settle();
    let requests = rig.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        image_urls(&requests[0]).len(),
        4,
        "without a binding budget all four images are sent"
    );
    let assembled = one_event(
        &rig.events(&EventKind::RoundAssembled),
        &EventKind::RoundAssembled,
    );
    assert_eq!(
        assembled.data["degraded"],
        json!([]),
        "nothing was degraded, so nothing is reported"
    );
}
