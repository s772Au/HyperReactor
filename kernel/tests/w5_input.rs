//! W5: input assembly, Timing forecast, routing, capabilities and stable prefixes.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ConditionSpec, Edge, Effort, ExternalSpec, Protocol, RenewMode,
            SourceKind, TargetKind, ToolSearch,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind},
    security::{Mode, Policy, Rule},
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelRoute, ModelRouter,
        ModelRule, ModelTransport, ProviderConfig, TransportEvent,
    },
};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const NOW: u64 = 1_000_000;

#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, req: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(req);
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
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

struct Rig {
    host: Host,
    now: u64,
    transport: ManualTransport,
    #[allow(dead_code)]
    device: Arc<RecordingDevice>,
}

impl Rig {
    fn new() -> Self {
        let mut config = HostConfig::default();
        config.security.policy = test_policy();
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = ManualTransport::default();
        let host = Host::new(
            config,
            HostDeps {
                device: device.clone(),
                output,
                model: Some(Arc::new(transport.clone())),
                bus: EventBus::default(),
                programs: Default::default(),
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        let mut rig = Self {
            host,
            now: NOW,
            transport,
            device,
        };
        rig.observe();
        rig
    }

    fn observe(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.host.step(self.now);
            self.now += 1_000;
            if self.host.scene().observed {
                return;
            }
            assert!(Instant::now() < deadline, "the host observed the scene");
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    fn settle_at(&mut self, mut now: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..2_000 {
            self.host.step(now);
            now += 1_000;
            if self.host.llm_rounds().is_empty() && self.host.rounds().is_empty() {
                self.now = now;
                return;
            }
            assert!(Instant::now() < deadline, "round did not settle");
            std::thread::sleep(Duration::from_micros(100));
        }
        panic!("round did not settle");
    }
}

fn test_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}

fn route_config(protocol: Protocol) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: "go".to_owned(),
    });
    c.target.kind = TargetKind::Llm;
    c.inference.protocol = protocol;
    c.inference.model = Some("deepseek-flash".to_owned());
    c.inference.provider = Some("test-provider".to_owned());
    c.inference.effort = Effort::High;
    c.inference.tool_search = ToolSearch::Off;
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "go".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Timing,
            ..Default::default()
        },
    ];
    c.input.tools.core = true;
    c.input.tools.tail = vec!["click".to_owned()];
    c.limits.max_fires = Some(10_000);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.lifecycle.renew_mode = RenewMode::Auto;
    c.context.follow = false;
    c
}

fn texts(input: &[Value]) -> Vec<String> {
    input
        .last()
        .and_then(|item| item["content"].as_array())
        .map(|content| {
            content
                .iter()
                .filter_map(|part| part["text"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn warm_bucket(rig: &mut Rig, handle: Handle, rounds: usize, with_action: bool) {
    let mut sent = rig.now + 1_000_000;
    for index in 0..rounds {
        rig.now = sent;
        let started = rig.host.deliver(
            hyperreactor_kernel::triggers::Event::ExternalChannel {
                channel: "go".to_owned(),
            },
            sent,
        );
        assert_eq!(started, 1, "the external round {index} started");
        let sink = rig.transport.sink(index);
        let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
        if with_action {
            let _ = sink.send(TransportEvent::FunctionArgsDone {
                call_id: format!("c{index}"),
                name: "click".to_owned(),
                arguments: r#"{"x":10,"y":20}"#.to_owned(),
            });
        }
        let _ = sink.send(TransportEvent::Completed { usage: None });
        // First token and first action are observed 300 ms after the request.
        rig.host.step(sent + 300_000);
        rig.settle_at(sent + 400_000);
        assert!(rig.host.llm_rounds().is_empty());
        sent = rig.now + 1_000_000;
    }
    let _ = handle;
}

fn periodic_at(first_ms: u64, period_ms: u64, max_fires: u32, expiry: Option<u64>) -> TriggerConfig {
    let mut c = route_config(Protocol::Functions);
    c.source.kind = SourceKind::Periodic;
    c.source.external = None;
    c.source.first_ms = Some(first_ms);
    c.source.period_ms = Some(period_ms);
    c.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Reserved;
    c.limits.max_fires = Some(max_fires);
    if let Some(expiry) = expiry {
        c.limits.expires_at_us = Some(expiry);
    }
    c
}

#[test]
fn timing_observes_the_request_target_without_inventing_a_cold_overrun() {
    let mut rig = Rig::new();
    let mut config = route_config(Protocol::Functions);
    config.inference.target_ttfa_ms = Some(125);
    let h = rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).unwrap();
    warm_bucket(&mut rig, h, 21, true);
    let requests = rig.transport.requests();
    let timing = |index: usize| {
        texts(&requests[index].input).into_iter()
            .find(|line| line.contains("p50/p95")).expect("Timing in transport input")
    };
    let cold = timing(0);
    assert!(cold.contains("target_ttfa=125ms"), "{cold}");
    assert!(!cold.contains("overrun"), "{cold}");
    let warm = timing(20);
    assert!(warm.contains("target_ttfa=125ms"), "{warm}");
    assert!(warm.contains("response="), "{warm}");
    assert!(!warm.contains("RTT=") && !warm.contains("net_rtt_est="), "{warm}");
    assert!(warm.contains("p95_overrun=175ms"), "{warm}");
    let events = rig.host.bus().snapshot(0);
    let observed = events.iter().rev()
        .find(|e| e.kind == EventKind::Other("round.timeline".to_owned())).unwrap();
    assert_eq!(observed.data["target_ttfa_ms"], 125);
    assert_eq!(observed.data["ttfa_overrun_us"], 175_000);
}

#[test]
fn target_without_timing_stays_local_and_missing_action_has_no_overrun() {
    for with_action in [false, true] {
        let mut rig = Rig::new();
        let mut config = route_config(Protocol::Functions);
        config.input.blocks.retain(|b| b.kind != BlockKind::Timing);
        config.inference.target_ttfa_ms = Some(500);
        let h = rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).unwrap();
        warm_bucket(&mut rig, h, 1, with_action);
        assert!(!texts(&rig.transport.requests()[0].input).join(" ").contains("target_ttfa"));
        let events = rig.host.bus().snapshot(0);
        let observed = events.iter()
            .find(|e| e.kind == EventKind::Other("round.timeline".to_owned())).unwrap();
        assert_eq!(observed.data["target_ttfa_ms"], 500);
        if with_action {
            assert_eq!(observed.data["ttfa_overrun_us"], 0);
        } else {
            assert!(observed.data.get("ttfa_overrun_us").is_none());
        }
    }
}

#[test]
fn w5_2_periodic_forecast_uses_the_contract_schedule_and_bucket() {
    let mut rig = Rig::new();
    let warm = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(route_config(Protocol::Functions)), rig.now)
        .expect("warm trigger registers");
    warm_bucket(&mut rig, warm, 20, true);

    // The bucket has 20 TTFA samples at 300 ms, all for this route.
    let key = rig
        .host
        .latency()
        .key("deepseek-flash", "test-provider", hyperreactor_kernel::inference::Effort::High, hyperreactor_kernel::inference::Protocol::Functions, Default::default());
    let snap = rig.host.latency().snapshot(&key);
    assert_eq!(snap.ttfa.expect("warmed TTFA").samples, 20);

    // Next slot +50 ms: period 100 ms, round starts 50 ms after its due time.
    let after_warm = rig.now + 10_000_000;
    let first_ms = after_warm / 1000 + 1_000;
    let slot = first_ms * 1000;
    let now = slot + 50_000;
    let h = rig
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(periodic_at(first_ms, 100, 100, None)), rig.now)
        .expect("periodic trigger registers");
    let _ = h;
    let started = rig.host.step(now);
    let _ = started;
    let requests = rig.transport.requests();
    let last = requests.last().expect("periodic request assembled").clone();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"));
    let timing = timing.unwrap_or_else(|| panic!("timing block present: {:?}", texts(&last.input)));
    assert!(
        timing.contains("TTFA=300/300ms ~3/3 slots"),
        "next due +50 ms with 100 ms period and 300 ms TTFA gives three slots: {timing}"
    );
    assert!(
        timing.contains("test-provider/deepseek-flash/effort=high/functions"),
        "the timing scope names the route bucket: {timing}"
    );

    // Remaining 1 future fire caps the forecast at one slot.
    let base = (rig.now / 1000) + 20_000;
    let slot = base * 1000;
    let now = slot + 50_000;
    rig.host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(periodic_at(base, 100, 2, None)), rig.now)
        .expect("remaining-one trigger registers");
    rig.host.step(now);
    let last = rig.transport.requests().last().cloned().unwrap();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"))
        .unwrap();
    assert!(timing.contains("~1/1 slots"), "remaining 1 caps the forecast: {timing}");

    // Expiry truncates the forecast: next due +50 / +150, expiry at +200 ms.
    let base = (rig.now / 1000) + 40_000;
    let slot = base * 1000;
    let now = slot + 50_000;
    rig.host
        .register(
            3,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(periodic_at(base, 100, 100, Some(now + 200_000))),
            rig.now,
        )
        .expect("expiring trigger registers");
    rig.host.step(now);
    let last = rig.transport.requests().last().cloned().unwrap();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"))
        .unwrap();
    assert!(timing.contains("~2/2 slots"), "expiry truncates the forecast: {timing}");

    // A condition source has no fixed schedule and invents no future slots.
    let mut cond = route_config(Protocol::Functions);
    cond.source.kind = SourceKind::Condition;
    cond.source.external = None;
    cond.source.condition = Some(ConditionSpec {
        r#ref: "warm".to_owned(),
        edge: Edge::Rising,
        cooldown_ms: 0,
    });
    let cond_now = rig.now + 80_000_000;
    rig.host
        .register(4, Ring::Reactor, Rights::ALL, Arc::new(cond), rig.now)
        .expect("condition trigger registers");
    rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ConditionNamed {
            name: "warm".to_owned(),
            value: true,
        },
        cond_now,
    );
    let last = rig.transport.requests().last().cloned().unwrap();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"))
        .unwrap();
    assert!(
        timing.contains("no fixed schedule") && !timing.contains("slots"),
        "a condition source invents no future rounds: {timing}"
    );

    // A cold route bucket reports no samples instead of reusing another route.
    let mut cold = periodic_at((rig.now / 1000) + 120_000, 100, 100, None);
    cold.inference.model = Some("cold-model".to_owned());
    cold.inference.provider = Some("cold-provider".to_owned());
    let base = (rig.now / 1000) + 120_000;
    let now = base * 1000 + 50_000;
    rig.host
        .register(5, Ring::Reactor, Rights::ALL, Arc::new(cold), rig.now)
        .expect("cold trigger registers");
    rig.host.step(now);
    let last = rig.transport.requests().last().cloned().unwrap();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"))
        .unwrap();
    assert!(timing.contains("no samples"), "a cold bucket says so: {timing}");
    assert!(
        timing.contains("cold-provider/cold-model/effort=high/functions"),
        "a cold bucket names its scope: {timing}"
    );

    // The protocol is part of the statistical scope: the same provider,
    // model and effort under Compact does not reuse the Functions bucket.
    let base = (rig.now / 1000) + 200_000;
    let now = base * 1000 + 50_000;
    let mut compact = periodic_at(base, 100, 100, None);
    compact.inference.protocol = Protocol::Compact;
    compact.input.tools.tail = vec!["click".to_owned(), "speak".to_owned()];
    rig.host
        .register(6, Ring::Reactor, Rights::ALL, Arc::new(compact), rig.now)
        .expect("compact trigger registers");
    rig.host.step(now);
    let last = rig.transport.requests().last().cloned().unwrap();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"))
        .unwrap();
    assert!(
        timing.contains("no samples")
            && timing.contains("test-provider/deepseek-flash/effort=high/compact"),
        "a different protocol has its own cold bucket: {timing}"
    );
}

#[test]
fn w5_2_no_action_never_reports_a_fake_zero_ttfa() {
    let mut rig = Rig::new();
    let mut c = route_config(Protocol::Functions);
    c.inference.model = Some("text-only-model".to_owned());
    let warm = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(c), rig.now)
        .expect("warm trigger registers");
    warm_bucket(&mut rig, warm, 20, false);
    let key = rig
        .host
        .latency()
        .key("text-only-model", "test-provider", hyperreactor_kernel::inference::Effort::High, hyperreactor_kernel::inference::Protocol::Functions, Default::default());
    let snap = rig.host.latency().snapshot(&key);
    assert!(snap.ttft.is_some(), "text deltas give TTFT samples");
    assert!(snap.ttfa.is_none(), "no action gives no TTFA sample");

    let mut p = periodic_at((rig.now / 1000) + 10_000, 100, 100, None);
    p.inference.model = Some("text-only-model".to_owned());
    let base = (rig.now / 1000) + 10_000;
    let now = base * 1000 + 50_000;
    rig.host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(p), rig.now)
        .expect("periodic trigger registers");
    rig.host.step(now);
    let last = rig.transport.requests().last().cloned().unwrap();
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.contains("p50/p95"))
        .unwrap();
    assert!(timing.contains("TTFT="), "TTFT is present: {timing}");
    assert!(
        !timing.contains("TTFA="),
        "an unobserved action never reports a zero TTFA: {timing}"
    );
    assert_eq!(rig.host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::RoundAborted).count(), 0);
}
fn prepared_image(url: &str, now: u64) -> hyperreactor_kernel::host::assembly::PreparedImage {
    hyperreactor_kernel::host::assembly::PreparedImage {
        url: url.to_owned(),
        width: 64,
        height: 48,
        pinned: false,
        captured_us: now,
        annotations: Vec::new(),
    }
}

fn install_receiver_images(rig: &mut Rig, with_block: bool) {
    // W4.7: multi-Trigger fixtures install the same blocks into each live
    // instance scope. The legacy unscoped pool is ignored once more than one
    // LLM Trigger is live.
    for handle in rig.host.live_handles() {
        if let Some(staged) = rig.host.staged_for_mut(handle) {
            staged.clear();
        }
    }
    // The explicit `feed:2` block is bound to the capture feed key: stage the
    // frame where the formal capture delivery installs it. `with_block=false`
    // leaves the block without a frame so the round must degrade it in place.
    if with_block {
        rig.host.stage_for_live(hyperreactor_kernel::host::assembly::PreparedBlock {
            feed: hyperreactor_kernel::host::assembly::capture_feed_key(2),
            sample: hyperreactor_kernel::host::assembly::PreparedSample::Images(vec![
                prepared_image("data:image/jpeg;base64,CAPTURE", rig.now),
            ]),
            prepared_us: rig.now,
            generation: 1,
        });
    }
}

fn signal_receiver_config() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(hyperreactor_kernel::contract::config::SignalSpec {
        name: "wake".to_owned(),
    });
    c.target.kind = TargetKind::Llm;
    c.inference.protocol = Protocol::Functions;
    c.inference.model = Some("receiver-model".to_owned());
    c.inference.provider = Some("test-provider".to_owned());
    c.inference.effort = Effort::High;
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "receiver-static".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Timing,
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:2".to_owned()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Program,
            source: Some("signal".to_owned()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Receipts,
            source: Some("receipts".to_owned()),
            ..Default::default()
        },
    ];
    c.capture.feeds = vec![hyperreactor_kernel::contract::config::FeedSpec {
        id: 2,
        window: hyperreactor_kernel::contract::config::FeedWindow {
            latest: Some(hyperreactor_kernel::contract::config::LatestWindow {
                count: 1,
                max_age_ms: 1_000,
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    c.input.tools.core = false;
    c.input.tools.tail = vec!["click".to_owned()];
    c.limits.max_fires = Some(10_000);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.lifecycle.renew_mode = RenewMode::Auto;
    c.context.follow = false;
    c
}

fn sender_config() -> TriggerConfig {
    let mut c = route_config(Protocol::Functions);
    c.source.external = Some(ExternalSpec {
        channel: "sender".to_owned(),
    });
    c.inference.model = Some("sender-model".to_owned());
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "dispatch".to_owned(),
        ..Default::default()
    }];
    c.input.tools.core = false;
    c.input.tools.tail = vec!["signal".to_owned()];
    c
}

fn run_signal_round(
    rig: &mut Rig,
    payload: &str,
    sent: u64,
    receiver_action: bool,
) -> (Value, usize) {
    let first = rig.transport.requests().len();
    let started = rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "sender".to_owned(),
        },
        sent,
    );
    assert_eq!(started, 1, "the sender round started");
    let sender_sink = rig.transport.sink(first);
    let _ = sender_sink.send(TransportEvent::FunctionArgsDone {
        call_id: format!("sig-{sent}"),
        name: "signal".to_owned(),
        arguments: serde_json::json!({"to": "wake", "payload": payload}).to_string(),
    });
    let _ = sender_sink.send(TransportEvent::Completed { usage: None });
    rig.host.step(sent + 1_000);
    let deadline = Instant::now() + Duration::from_secs(5);
    while rig.transport.requests().len() < first + 2 {
        assert!(Instant::now() < deadline, "the receiver round started");
        rig.host.step(sent + 2_000);
        std::thread::sleep(Duration::from_micros(100));
    }
    let receiver_index = first + 1;
    let receiver_request = rig.transport.requests()[receiver_index].clone();
    let receiver_sink = rig.transport.sink(receiver_index);
    if receiver_action {
        let _ = receiver_sink.send(TransportEvent::FunctionArgsDone {
            call_id: format!("act-{sent}"),
            name: "click".to_owned(),
            arguments: r#"{"x":10,"y":20}"#.to_owned(),
        });
    } else {
        let _ = receiver_sink.send(TransportEvent::TextDelta("done".to_owned()));
    }
    let _ = receiver_sink.send(TransportEvent::Completed { usage: None });
    rig.settle_at(sent + 400_000);
    rig.now = rig.now.max(sent + 500_000);
    (serde_json::to_value(&receiver_request.input).unwrap(), receiver_index)
}

fn content_of(request_input: &Value) -> Vec<Value> {
    request_input
        .as_array()
        .and_then(|items| items.last())
        .and_then(|item| item["content"].as_array())
        .cloned()
        .unwrap_or_default()
}

// These fixtures have a single volatile notice. Check its shape and position
// before comparing the stable content. Never filter arbitrary text by prefix.
fn clock_tail_ms(parts: &[Value]) -> u64 {
    let (tail, stable) = parts.split_last().expect("a request has a clock tail");
    assert!(
        !serde_json::to_string(stable).unwrap().contains("[HR_CLOCK]"),
        "the clock must occur only once, at the end"
    );
    let ms: u64 = tail["text"]
        .as_str()
        .and_then(|s| s.strip_prefix("[HR_CLOCK] now_ms="))
        .and_then(|s| s.parse().ok())
        .expect("the tail contains a numeric host clock");
    assert_eq!(*tail, serde_json::json!({
        "type": "input_text", "text": format!("[HR_CLOCK] now_ms={ms}")
    }));
    ms
}

fn normalized_content(parts: &[Value]) -> Vec<Value> {
    parts
        .iter()
        .map(|part| {
            if part["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("p50/p95"))
            {
                serde_json::json!({"type": "timing"})
            } else {
                part.clone()
            }
        })
        .collect()
}

#[test]
fn w5_1_missing_frame_degrades_only_the_image_and_keeps_other_blocks() {
    let mut rig = Rig::new();
    let sender = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(sender_config()), rig.now)
        .expect("sender registers");
    let receiver = rig
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(signal_receiver_config()), rig.now)
        .expect("receiver registers");
    let _ = sender;

    // Round 0 executes an action so the receiver has a receipt to inject.
    rig.now += 1_000_000;
    install_receiver_images(&mut rig, true);
    let sent = rig.now;
    let _ = run_signal_round(&mut rig, "warm-payload", sent, true);

    // Round 1: the complete ordered recipe.
    rig.now += 1_000_000;
    install_receiver_images(&mut rig, true);
    let sent = rig.now;
    let (normal_input, _) = run_signal_round(&mut rig, "first-payload", sent, false);
    let normal = content_of(&normal_input);
    let normal_texts = texts(normal_input.as_array().unwrap());
    let pos = |needle: &str| {
        normal
            .iter()
            .position(|part| part["text"].as_str().is_some_and(|text| text.contains(needle)))
            .unwrap_or_else(|| panic!("suffix has {needle:?}: {normal_texts:?}"))
    };
    assert_eq!(normal_texts[0], "receiver-static");
    let timing_at = pos("p50/p95");
    let payload_at = pos("first-payload");
    let receipts_at = pos("reported=");
    let menu_at = pos("Actions: [click]");
    assert!(timing_at < payload_at, "Timing precedes the signal payload");
    assert!(payload_at < receipts_at, "signal precedes receipts");
    assert!(receipts_at < menu_at, "receipts precede the tool tail");
    let block_image_at = normal
        .iter()
        .position(|part| part["type"] == "input_image" && part["image_url"].as_str().is_some_and(|url| url.contains("CAPTURE")))
        .expect("the target image is in the request");
    assert!(timing_at < block_image_at && block_image_at < payload_at);

    // Round 2: the same recipe, but the block's frame is missing.
    rig.now += 1_000_000;
    install_receiver_images(&mut rig, false);
    let sent = rig.now;
    let (missing_input, _) = run_signal_round(&mut rig, "first-payload", sent, false);
    let missing = content_of(&missing_input);
    let missing_texts = texts(missing_input.as_array().unwrap());
    assert!(
        missing_texts.iter().any(|text| text.starts_with("p50/p95")),
        "the degraded request keeps its Timing block: {missing_texts:?}"
    );
    assert!(clock_tail_ms(&missing) > clock_tail_ms(&normal), "the receiver clock advances");
    let mut expected = normal[..normal.len() - 1].to_vec();
    expected[block_image_at] = serde_json::json!({
        "type": "input_text",
        "text": "[host] feed 2: no frame in the requested window"
    });
    assert_eq!(
        normalized_content(&missing[..missing.len() - 1]),
        normalized_content(&expected),
        "only the missing image block and its explanation differ between normal and degraded requests"
    );
    assert!(
        texts(missing_input.as_array().unwrap())
            .iter()
            .any(|text| text.contains("reported=")),
        "the receipt block survives degradation"
    );

    // Round 3: reorder the input blocks; order follows the configuration and
    // the other blocks keep their meaning.
    let mut reordered = signal_receiver_config();
    reordered.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Receipts,
            source: Some("receipts".to_owned()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Timing,
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Program,
            source: Some("signal".to_owned()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:2".to_owned()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Text,
            text: "receiver-static".to_owned(),
            ..Default::default()
        },
    ];
    rig.host
        .kernel_mut()
        .replace_config(
            receiver,
            Arc::new(reordered),
            hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("the reordered configuration takes effect");
    rig.now += 1_000_000;
    install_receiver_images(&mut rig, true);
    let sent = rig.now;
    let (reordered_input, _) = run_signal_round(&mut rig, "third-payload", sent, false);
    let reordered = content_of(&reordered_input);
    let reordered_texts = texts(reordered_input.as_array().unwrap());
    let pos_r = |needle: &str| {
        reordered
            .iter()
            .position(|part| part["text"].as_str().is_some_and(|text| text.contains(needle)))
            .unwrap_or_else(|| panic!("reordered suffix has {needle:?}: {reordered_texts:?}"))
    };
    let receipts_r = pos_r("reported=");
    let timing_r = pos_r("p50/p95");
    let payload_r = pos_r("third-payload");
    let static_r = pos_r("receiver-static");
    let menu_r = pos_r("Actions: [click]");
    assert!(receipts_r < timing_r && timing_r < payload_r && payload_r < static_r && static_r < menu_r);
    assert!(reordered_input.as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|part| part["type"] == "input_image"));
    rig.host.shutdown();
}
fn prefix_config(channel: &str, text: &str, tail: &str, follow: bool) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    c.target.kind = TargetKind::Llm;
    c.inference.protocol = Protocol::Functions;
    c.inference.model = Some("deepseek-flash".to_owned());
    c.inference.provider = Some("test-provider".to_owned());
    c.inference.effort = Effort::High;
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: text.to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:1".to_owned()),
            ..Default::default()
        },
    ];
    c.capture.feeds = vec![hyperreactor_kernel::contract::config::FeedSpec {
        id: 1,
        window: hyperreactor_kernel::contract::config::FeedWindow {
            latest: Some(hyperreactor_kernel::contract::config::LatestWindow {
                count: 1,
                max_age_ms: 1_000,
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    c.input.tools.core = false;
    c.input.tools.tail = vec![tail.to_owned()];
    c.limits.max_fires = Some(10_000);
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.lifecycle.renew_mode = RenewMode::Auto;
    c.context.follow = follow;
    c
}

fn clear_live_staged(rig: &mut Rig) {
    for handle in rig.host.live_handles() {
        if let Some(staged) = rig.host.staged_for_mut(handle) {
            staged.clear();
        }
    }
}

fn install_media(rig: &mut Rig, tag: &str) {
    clear_live_staged(rig);
    rig.host.stage_for_live(hyperreactor_kernel::host::assembly::PreparedBlock {
        feed: 1,
        sample: hyperreactor_kernel::host::assembly::PreparedSample::Images(vec![
            prepared_image(&format!("data:image/jpeg;base64,{tag}-BLOCK"), rig.now),
        ]),
        prepared_us: rig.now,
        generation: 1,
    });
    rig.host.stage_for_live(hyperreactor_kernel::host::assembly::PreparedBlock {
        feed: hyperreactor_kernel::host::assembly::capture_feed_key(1),
        sample: hyperreactor_kernel::host::assembly::PreparedSample::Images(vec![
            prepared_image(&format!("data:image/jpeg;base64,{tag}-CAPTURE"), rig.now),
        ]),
        prepared_us: rig.now,
        generation: 1,
    });
}

fn run_external_round(rig: &mut Rig, channel: &str, sent: u64) -> (Value, usize) {
    let index = rig.transport.requests().len();
    let started = rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: channel.to_owned(),
        },
        sent,
    );
    assert_eq!(started, 1, "the round on {channel} started");
    let sink = rig.transport.sink(index);
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.settle_at(sent + 400_000);
    rig.now = rig.now.max(sent + 500_000);
    (serde_json::to_value(&rig.transport.requests()[index].input).unwrap(), index)
}

#[test]
fn w5_5_same_node_serves_two_suffixes_and_branches_without_rewriting() {
    let mut rig = Rig::new();
    let history = vec![
        serde_json::json!({"role": "system", "content": "stable node prefix"}),
        serde_json::json!({"role": "assistant", "content": "completed turn"}),
    ];
    let core = hyperreactor_kernel::host::assembly::core_tools();
    let node = hyperreactor_kernel::prompt::CachePoint::committed(
        history.clone(),
        core.clone(),
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .expect("a committed node")
    .clone();

    // A: follow=false, so both rounds start from the same completed node.
    let a = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(prefix_config("go", "alpha", "click", false)), rig.now)
        .expect("A registers");
    assert!(rig.host.kernel_mut().retarget_prompt(a, node.clone()));
    let mut sent = rig.now + 1_000_000;
    install_media(&mut rig, "A1");
    let _ = run_external_round(&mut rig, "go", sent);
    sent = rig.now + 1_000_000;
    rig.host
        .kernel_mut()
        .replace_config(
            a,
            Arc::new(prefix_config("go", "beta", "speak", false)),
            hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("A's suffix configuration replaces");
    install_media(&mut rig, "A2");
    let _ = run_external_round(&mut rig, "go", sent);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2, "two model requests were sent");
    let (r1, r2) = (&requests[0], &requests[1]);
    assert_eq!(r1.input[..2], history[..], "round 1 keeps the completed node prefix");
    assert_eq!(r2.input[..2], history[..], "round 2 reuses the same immutable node prefix");
    let s1 = r1.input.last().unwrap();
    let s2 = r2.input.last().unwrap();
    assert_eq!(s1["content"][0]["text"], "alpha");
    assert_eq!(s2["content"][0]["text"], "beta");
    assert!(serde_json::to_string(s1).unwrap().contains("A1-"));
    assert!(serde_json::to_string(s2).unwrap().contains("A2-"));
    let menu = |request: &hyperreactor_kernel::transport::ModelRequest| {
        texts(&request.input)
            .into_iter()
            .find(|text| text.starts_with("Actions:"))
            .unwrap_or_default()
    };
    assert!(menu(r1).contains("click"), "round 1 has the click tail menu: {}", menu(r1));
    assert!(menu(r2).contains("speak"), "round 2 has the speak tail menu: {}", menu(r2));
    assert_ne!(menu(r1), menu(r2), "the tools differ per suffix without touching the prefix");
    let node_items: Vec<Value> = node.items().cloned().collect();
    assert_eq!(node_items, history, "the completed node itself is never rewritten");

    // B forks from the same node with follow=true; its child branch must not
    // alter the node or leak into A.
    let b = rig
        .host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(prefix_config("branch", "branch-b", "speak", true)), rig.now)
        .expect("B registers");
    assert!(rig.host.kernel_mut().retarget_prompt(b, node.clone()));
    sent = rig.now + 1_000_000;
    install_media(&mut rig, "B1");
    let (b1_input, _) = run_external_round(&mut rig, "branch", sent);
    let mut committed_suffix = b1_input.as_array().unwrap().last().unwrap().clone();
    let content = committed_suffix["content"].as_array_mut().unwrap();
    assert_eq!(clock_tail_ms(content), sent / 1_000);
    content.pop(); // Only the final clock is request-local. Keep all media and tools.
    sent = rig.now + 1_000_000;
    install_media(&mut rig, "B2");
    let (b2_input, _) = run_external_round(&mut rig, "branch", sent);
    let b2_items = b2_input.as_array().unwrap();
    assert_eq!(b2_items[..2], history[..], "B's first child keeps the shared node as prefix");
    assert_eq!(b2_items.len(), 4, "B's second round has node, first suffix, first output, second suffix");
    assert_eq!(b2_items[2], committed_suffix, "B's stable suffix becomes part of its branch");
    assert!(!serde_json::to_string(&b2_items[..3]).unwrap().contains("[HR_CLOCK]"));
    assert_eq!(clock_tail_ms(&content_of(&b2_input)), sent / 1_000);

    // A still sees the original node only.
    sent = rig.now + 1_000_000;
    rig.host
        .kernel_mut()
        .replace_config(
            a,
            Arc::new(prefix_config("go", "alpha-again", "click", false)),
            hyperreactor_kernel::contract::ConfigVersion::new(3).unwrap(),
            rig.now,
        )
        .expect("A's third suffix replaces");
    install_media(&mut rig, "A3");
    let (a3_input, _) = run_external_round(&mut rig, "go", sent);
    let a3_items = a3_input.as_array().unwrap();
    assert_eq!(a3_items.len(), 3, "A keeps the node plus its own suffix");
    assert_eq!(a3_items[..2], history[..]);
    assert!(!serde_json::to_string(&a3_input).unwrap().contains("branch-b"));

    // A different node for a restricted principal is not shared.
    let restricted_node = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![serde_json::json!({"role": "system", "content": "restricted-only-secret"})],
        core,
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .expect("the restricted node")
    .clone();
    let mut restricted_config = prefix_config("restricted", "restricted-suffix", "click", false);
    restricted_config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "restricted-suffix".to_owned(),
        ..Default::default()
    }];
    let c = rig
        .host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(restricted_config), rig.now)
        .expect("C registers");
    assert!(rig.host.kernel_mut().retarget_prompt(c, restricted_node.clone()));
    sent = rig.now + 1_000_000;
    clear_live_staged(&mut rig);
    let (c_input, _) = run_external_round(&mut rig, "restricted", sent);
    assert!(serde_json::to_string(&c_input).unwrap().contains("restricted-only-secret"));
    for input in [&a3_input, &b1_input, &b2_input] {
        assert!(!serde_json::to_string(input).unwrap().contains("restricted-only-secret"));
    }
    // Revoking FIRE stops the restricted principal without any cached reuse.
    assert!(rig.host.kernel_mut().revoke(None, c, Rights::FIRE, |_, _, _| true));
    let before = rig.transport.requests().len();
    sent = rig.now + 1_000_000;
    let started = rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "restricted".to_owned(),
        },
        sent,
    );
    assert_eq!(started, 0);
    assert_eq!(rig.transport.requests().len(), before);
    let _ = restricted_node.parent();
    rig.host.shutdown();
}

#[test]
fn w5_5_cache_hit_is_reported_only_from_the_provider_receipt() {
    let mut rig = Rig::new();
    let h = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(route_config(Protocol::Functions)), rig.now)
        .expect("trigger registers");
    let _ = h;
    let mut sent = rig.now + 1_000_000;
    // Round 1: the provider receipt reports 80 cached input tokens.
    rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "go".to_owned(),
        },
        sent,
    );
    let sink = rig.transport.sink(0);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    let _ = sink.send(TransportEvent::Completed {
        usage: Some(serde_json::json!({
            "input_tokens": 100,
            "input_tokens_details": {"cached_tokens": 80},
            "output_tokens": 3
        })),
    });
    rig.settle_at(sent + 400_000);
    // Round 2: same local prefix, but the provider receipt has no cache field.
    sent = rig.now + 1_000_000;
    rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "go".to_owned(),
        },
        sent,
    );
    let sink = rig.transport.sink(1);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    let _ = sink.send(TransportEvent::Completed {
        usage: Some(serde_json::json!({"input_tokens": 100, "output_tokens": 3})),
    });
    rig.settle_at(sent + 400_000);
    // Round 3: no usage at all.
    sent = rig.now + 1_000_000;
    rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "go".to_owned(),
        },
        sent,
    );
    let sink = rig.transport.sink(2);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.settle_at(sent + 400_000);
    let committed: Vec<_> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundCommitted)
        .collect();
    assert_eq!(committed.len(), 3);
    assert_eq!(
        committed[0].data["cache_hit_tokens"],
        serde_json::json!(80),
        "the provider receipt's cached token count is reported: {}",
        committed[0].data
    );
    assert!(
        committed[1].data["cache_hit_tokens"].is_null(),
        "an identical local prefix without a receipt cache field is not a hit: {}",
        committed[1].data
    );
    assert!(
        committed[2].data["cache_hit_tokens"].is_null(),
        "no usage receipt means no hit claim: {}",
        committed[2].data
    );
    rig.host.shutdown();
}


fn provider_rule(
    name: &str,
    model: &str,
    efforts: &[&str],
    max_output_tokens: Option<u32>,
) -> ProviderConfig {
    ProviderConfig {
        name: name.to_owned(),
        endpoint: format!("https://{name}.invalid/v1/responses"),
        accept_event_stream: true,
        send_tools: true,
        max_output_tokens,
        models: Some(vec![ModelRule::new(model, efforts)]),
        connect_timeout: Duration::from_secs(1),
        response_timeout: Duration::from_secs(1),
        stream_timeout: Duration::from_secs(1),
        idle_timeout: None,
        idle_connection_age: Duration::from_secs(10),
    }
}

fn bare_host(model: Arc<dyn ModelTransport + Send + Sync>) -> (Host, u64) {
    bare_host_with_config(model, HostConfig::default())
}

fn bare_host_with_config(model: Arc<dyn ModelTransport + Send + Sync>, mut config: HostConfig) -> (Host, u64) {
    config.security.policy = test_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device: Arc::new(RecordingDevice::default()),
            output: Arc::new(RecordingOutput::new()),
            model: Some(model),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        host.step(now);
        now += 1_000;
        if host.scene().observed {
            break;
        }
        assert!(Instant::now() < deadline, "the bare host observed the scene");
        std::thread::sleep(Duration::from_micros(200));
    }
    (host, now)
}

fn settle_bare(host: &mut Host, mut now: u64) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(5);
    for _ in 0..2_000 {
        host.step(now);
        now += 1_000;
        if host.llm_rounds().is_empty() && host.rounds().is_empty() {
            return now;
        }
        assert!(Instant::now() < deadline, "the bare round did not settle");
        std::thread::sleep(Duration::from_micros(100));
    }
    panic!("the bare round did not settle");
}

fn external_route(channel: &str, provider: &str, model: &str, protocol: Protocol) -> TriggerConfig {
    let mut c = route_config(protocol);
    c.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    c.inference.provider = Some(provider.to_owned());
    c.inference.model = Some(model.to_owned());
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: format!("for-{channel}"),
        ..Default::default()
    }];
    c.input.tools.tail = match protocol {
        Protocol::Functions => vec!["click".to_owned()],
        _ => vec!["click".to_owned(), "speak".to_owned()],
    };
    c
}

#[test]
fn w5_3_two_routes_keep_model_effort_tools_budget_stats_and_reject_mismatch() {
    use hyperreactor_kernel::inference::{Effort as IEffort, Protocol as IProtocol};
    let ta = ManualTransport::default();
    let tb = ManualTransport::default();
    let router = ModelRouter::new(vec![
        ModelRoute::new(
            provider_rule("svc-a", "model-a", &["low", "high"], None),
            ModelCapabilities::legacy(),
            Arc::new(ta.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        ),
        ModelRoute::new(
            provider_rule("svc-b", "model-b", &["low", "high", "max"], Some(4096)),
            ModelCapabilities::legacy(),
            Arc::new(tb.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        ),
    ]);
    let (mut host, mut now) = bare_host(Arc::new(router));
    let mut a = external_route("a", "svc-a", "model-a", Protocol::Functions);
    a.inference.effort = Effort::Low;
    a.inference.max_output = Some(1024);
    let mut b = external_route("b", "svc-b", "model-b", Protocol::Compact);
    b.inference.effort = Effort::High;
    b.inference.max_output = Some(2048);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(a), now)
        .expect("route A registers");
    host.register(1, Ring::Reactor, Rights::ALL, Arc::new(b), now)
        .expect("route B registers");

    let mut sent = now + 1_000_000;
    for round in 0..20 {
        let ia = ta.requests.lock().unwrap().len();
        let ib = tb.requests.lock().unwrap().len();
        assert_eq!(
            host.deliver(
                hyperreactor_kernel::triggers::Event::ExternalChannel {
                    channel: "a".to_owned(),
                },
                sent,
            ),
            1
        );
        assert_eq!(
            host.deliver(
                hyperreactor_kernel::triggers::Event::ExternalChannel {
                    channel: "b".to_owned(),
                },
                sent + 1_000,
            ),
            1
        );
        let sa = ta.sink(ia);
        let sb = tb.sink(ib);
        let _ = sa.send(TransportEvent::TextDelta("a-ok".to_owned()));
        let _ = sb.send(TransportEvent::TextDelta("S hi;".to_owned()));
        let _ = sa.send(TransportEvent::Completed { usage: None });
        let _ = sb.send(TransportEvent::Completed { usage: None });
        host.step(sent + 300_000);
        now = settle_bare(&mut host, sent + 400_000);
        sent = now + 1_000_000;
        if round == 0 {
            let ra = ta.requests.lock().unwrap()[0].clone();
            let rb = tb.requests.lock().unwrap()[0].clone();
            assert_eq!(ra.provider, "svc-a");
            assert_eq!(ra.model, "model-a");
            assert_eq!(ra.effort.as_deref(), Some("low"));
            assert_eq!(ra.max_output, Some(1024));
            assert!(ra.instructions.is_none(), "Functions sends no Compact instructions");
            let ta_texts = texts(&ra.input).join(" | ");
            assert!(ta_texts.contains("for-a"), "{ta_texts}");
            assert!(ta_texts.contains("Actions: [click]"), "{ta_texts}");
            assert_eq!(rb.provider, "svc-b");
            assert_eq!(rb.model, "model-b");
            assert_eq!(rb.effort.as_deref(), Some("high"));
            assert_eq!(rb.max_output, Some(2048));
            assert!(
                rb.instructions
                    .as_deref()
                    .is_some_and(|text| text.contains("Commands only")),
                "Compact instructions reach the selected transport: {:?}",
                rb.instructions
            );
            let tb_texts = texts(&rb.input).join(" | ");
            assert!(tb_texts.contains("for-b"), "{tb_texts}");
            assert!(tb_texts.contains("Actions: [C, S]"), "{tb_texts}");
        }
    }
    assert_eq!(ta.requests.lock().unwrap().len(), 20);
    assert_eq!(tb.requests.lock().unwrap().len(), 20);
    let key_a = host.latency().key(
        "model-a",
        "svc-a",
        IEffort::Low,
        IProtocol::Functions,
        Default::default(),
    );
    let key_b = host.latency().key(
        "model-b",
        "svc-b",
        IEffort::High,
        IProtocol::Compact,
        Default::default(),
    );
    assert_eq!(host.latency().bucket_count(), 2, "routes keep separate statistics buckets");
    assert_eq!(
        host.latency().snapshot(&key_a).ttft.expect("route A TTFT samples").samples,
        20
    );
    assert_eq!(
        host.latency().snapshot(&key_b).ttft.expect("route B TTFT samples").samples,
        20
    );

    // Mismatches are refused before a stream opens; nothing reaches either
    // endpoint and no route silently falls back to the other one.
    let before_a = ta.requests.lock().unwrap().len();
    let before_b = tb.requests.lock().unwrap().len();
    let mut bad_route = external_route("bad-route", "svc-a", "model-b", Protocol::Functions);
    bad_route.input.tools.tail = vec!["click".to_owned()];
    let mut bad_effort = external_route("bad-effort", "svc-a", "model-a", Protocol::Functions);
    bad_effort.inference.effort = Effort::Max;
    let mut bad_output = external_route("bad-output", "svc-b", "model-b", Protocol::Functions);
    bad_output.inference.max_output = Some(8192);
    for (slot, channel, config, expected) in [
        (2, "bad-route", bad_route, "no model route"),
        (3, "bad-effort", bad_effort, "effort max is not allowed"),
        (4, "bad-output", bad_output, "exceeds the provider limit"),
    ] {
        host.register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), now)
            .expect("the mismatched trigger registers");
        let started = host.deliver(
            hyperreactor_kernel::triggers::Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            now + 1_000_000,
        );
        assert_eq!(started, 1, "the kernel emitted the turn for {channel}");
        now = settle_bare(&mut host, now + 2_000_000);
        let aborted: Vec<_> = host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::RoundAborted)
            .collect();
        let last = aborted.last().expect("the mismatched round aborted");
        let reason = last.data["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("RouteRejected") && reason.contains(expected),
            "{channel}: expected RouteRejected with {expected:?}, got {reason}"
        );
    }
    assert_eq!(ta.requests.lock().unwrap().len(), before_a, "no mismatch reached endpoint A");
    assert_eq!(tb.requests.lock().unwrap().len(), before_b, "no mismatch reached endpoint B");
    host.shutdown();
}

fn media_config(channel: &str, provider: &str, model: &str, reject_image: bool, empty_text: bool) -> TriggerConfig {
    let mut c = external_route(channel, provider, model, Protocol::Functions);
    let mut params = serde_json::Map::new();
    if reject_image {
        params.insert("on_unsupported".to_owned(), serde_json::json!("reject"));
    }
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: if empty_text { String::new() } else { "describe all".to_owned() },
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:11".to_owned()),
            params,
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Video,
            source: Some("feed:12".to_owned()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Audio,
            source: Some("program:17.filter".to_owned()),
            ..Default::default()
        },
    ];
    let window = || hyperreactor_kernel::contract::config::FeedWindow {
        latest: Some(hyperreactor_kernel::contract::config::LatestWindow {
            count: 1,
            max_age_ms: 1_000,
        }),
        ..Default::default()
    };
    c.capture.feeds = vec![
        hyperreactor_kernel::contract::config::FeedSpec {
            id: 11,
            window: window(),
            ..Default::default()
        },
        hyperreactor_kernel::contract::config::FeedSpec {
            id: 12,
            window: window(),
            ..Default::default()
        },
    ];
    c.input.tools.core = false;
    c.input.tools.tail = vec!["click".to_owned()];
    c
}

fn install_media_blocks(rig: &mut Rig) {
    use hyperreactor_kernel::host::assembly::{PreparedBlock, PreparedSample, capture_feed_key};
    clear_live_staged(rig);
    let images = |tag: &str, count: usize, now: u64| {
        (0..count)
            .map(|i| prepared_image(&format!("data:image/jpeg;base64,{tag}-{i}"), now))
            .collect::<Vec<_>>()
    };
    let install = |rig: &mut Rig, feed: u32, sample: PreparedSample| {
        rig.host.stage_for_live(PreparedBlock {
            feed,
            sample,
            prepared_us: rig.now,
            generation: 1,
        });
    };
    // The explicit image/video blocks source capture feeds 11/12, so their
    // frames are staged under those capture keys; the audio block and its
    // program-fed clip keep the positional key 3.
    install(
        rig,
        3,
        PreparedSample::Audio(vec!["data:audio/wav;base64,AUDIO-A".to_owned()]),
    );
    install(
        rig,
        capture_feed_key(11),
        PreparedSample::Images(images("CAP-IMG11", 1, rig.now)),
    );
    install(
        rig,
        capture_feed_key(12),
        PreparedSample::Images(images("CAP-VID12", 1, rig.now)),
    );
}

#[test]
fn w5_4_capabilities_accept_or_explain_each_media_modality() {
    let capable = ManualTransport::default();
    let basic = ManualTransport::default();
    let router = ModelRouter::new(vec![
        ModelRoute::new(
            provider_rule("capable", "vision-pro", &["low", "high"], None),
            ModelCapabilities::all(),
            Arc::new(capable.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        ),
        ModelRoute::new(
            provider_rule("basic", "text-only", &["low", "high"], None),
            ModelCapabilities::text_only(),
            Arc::new(basic.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        ),
    ]);
    let (host, _) = bare_host(Arc::new(router));
    let mut rig = Rig {
        host,
        now: NOW,
        transport: ManualTransport::default(),
        device: Arc::new(RecordingDevice::default()),
    };
    // Use the rig only for its stepping helpers; its own transport is unused.
    rig.now = NOW + 10_000;
    let capable_handle = rig
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(media_config("capable", "capable", "vision-pro", false, false)),
            rig.now,
        )
        .expect("capable trigger registers");
    let basic_handle = rig
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(media_config("basic", "basic", "text-only", false, false)),
            rig.now,
        )
        .expect("basic trigger registers");
    let reject_handle = rig
        .host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(media_config("reject", "basic", "text-only", true, false)),
            rig.now,
        )
        .expect("rejecting trigger registers");
    let only_handle = rig
        .host
        .register(
            3,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(media_config("onlymedia", "basic", "text-only", false, true)),
            rig.now,
        )
        .expect("only-media trigger registers");
    let _ = (capable_handle, basic_handle, reject_handle, only_handle);
    install_media_blocks(&mut rig);

    // Capable route: every modality reaches the selected endpoint.
    let mut sent = rig.now + 1_000_000;
    assert_eq!(
        rig.host.deliver(
            hyperreactor_kernel::triggers::Event::ExternalChannel {
                channel: "capable".to_owned(),
            },
            sent,
        ),
        1
    );
    let early_aborts: Vec<_> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    assert!(
        early_aborts.is_empty(),
        "capable round aborted before sending: {:?}",
        early_aborts.iter().map(|e| e.data.clone()).collect::<Vec<_>>()
    );
    let sink = capable.sink(0);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.settle_at(sent + 400_000);
    let request = capable.requests.lock().unwrap()[0].clone();
    let content = content_of(&serde_json::to_value(&request.input).unwrap());
    let text_content = texts(&request.input).join(" | ");
    assert!(text_content.contains("describe all"), "{text_content}");
    assert!(
        text_content.contains("[host] video block 12: 1 pre-rolled frame(s)"),
        "the video block announces its pre-rolled frames: {text_content}"
    );
    assert!(text_content.contains("Actions: [click]"), "{text_content}");
    let images: Vec<String> = content
        .iter()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        images,
        vec![
            "data:image/jpeg;base64,CAP-IMG11-0",
            "data:image/jpeg;base64,CAP-VID12-0",
        ],
        "image and video frames reach the capable route in recipe order"
    );
    let audio: Vec<String> = content
        .iter()
        .filter(|part| part["type"] == "input_audio")
        .filter_map(|part| part["audio_url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(audio, vec!["data:audio/wav;base64,AUDIO-A"]);

    // Basic route: each unsupported modality is omitted with a note and a
    // degraded reason; nothing is silently treated as delivered.
    sent = rig.now + 1_000_000;
    assert_eq!(
        rig.host.deliver(
            hyperreactor_kernel::triggers::Event::ExternalChannel {
                channel: "basic".to_owned(),
            },
            sent,
        ),
        1
    );
    let sink = basic.sink(0);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.settle_at(sent + 400_000);
    let request = basic.requests.lock().unwrap()[0].clone();
    let content = content_of(&serde_json::to_value(&request.input).unwrap());
    assert!(content.iter().all(|part| part["type"] != "input_image"));
    assert!(content.iter().all(|part| part["type"] != "input_audio"));
    let basic_texts = texts(&request.input);
    let joined = basic_texts.join(" | ");
    for needle in [
        "block 3: audio is not supported by route basic/text-only; omitted",
        "block 11: image is not supported by route basic/text-only; omitted",
        "block 12: video is not supported by route basic/text-only; omitted",
    ] {
        assert!(joined.contains(needle), "missing degraded note {needle:?}: {joined}");
    }
    assert!(joined.contains("describe all"));
    let degraded = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAssembled)
        .last()
        .expect("basic round assembled")
        .data["degraded"]
        .clone();
    let reasons = degraded.as_array().cloned().unwrap_or_default();
    assert_eq!(reasons.len(), 3, "each capture/audio omission is reported once: {reasons:?}");
    assert!(reasons.iter().any(|r| r.as_str().is_some_and(|s| s.contains("video"))));
    assert!(reasons.iter().any(|r| r.as_str().is_some_and(|s| s.contains("audio"))));

    // A block configured to reject unsupported content refuses the round
    // before sending.
    let before_basic = basic.requests.lock().unwrap().len();
    sent = rig.now + 1_000_000;
    rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "reject".to_owned(),
        },
        sent,
    );
    rig.settle_at(sent + 400_000);
    assert_eq!(basic.requests.lock().unwrap().len(), before_basic);
    let aborted: Vec<_> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    let reason = aborted.last().unwrap().data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(
        reason.contains("UnsupportedModality") && reason.contains("block 11"),
        "the reject policy names the block and modality: {reason}"
    );

    // If the only observation is unsupported media, no request is sent and
    // the missing content is not reported as success.
    sent = rig.now + 1_000_000;
    rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: "onlymedia".to_owned(),
        },
        sent,
    );
    rig.settle_at(sent + 400_000);
    assert_eq!(basic.requests.lock().unwrap().len(), before_basic);
    let aborted: Vec<_> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .collect();
    let reason = aborted.last().unwrap().data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(
        reason.contains("UnsupportedModality"),
        "an unsupported-only round fails explicitly: {reason}"
    );
    rig.host.shutdown();
}


#[test]
fn w5_real_wav_file_producer_reaches_formal_audio_input_request() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use hyperreactor_kernel::media::audio::{AUDIO_WAV_DATA_URL_PREFIX, AudioFileProducer, decode_wav};
    use std::fs;

    // Real PCM16LE stereo samples, written as an ordinary RIFF/WAVE file on disk.
    let rate = 16_000u32; let channels = 2u16;
    let samples: Vec<i16> = (0..32).map(|i| match i % 8 { 0 => -32768, 1 => -1234, 2 => 0, 3 => 1234, 4 => 32767, 5 => 30000, 6 => -30000, _ => 7 }).collect();
    let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF"); wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes()); wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt "); wav.extend_from_slice(&16u32.to_le_bytes()); wav.extend_from_slice(&1u16.to_le_bytes()); wav.extend_from_slice(&channels.to_le_bytes()); wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes()); wav.extend_from_slice(&(channels * 2).to_le_bytes()); wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data"); wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes()); wav.extend_from_slice(&pcm);
    let dir = std::env::temp_dir().join(format!("hr-phase48-audio-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir); fs::create_dir_all(&dir).unwrap();
    let path = dir.join("captured_pcm16_stereo.wav"); fs::write(&path, &wav).unwrap();

    // The producer reads and decodes the actual file; no PreparedSample is hand-built.
    let captured = AudioFileProducer::capture(&path).expect("real PCM16 WAVE file is decoded");
    assert_eq!((captured.sample_rate(), captured.channels(), captured.frames(), captured.duration_us()), (rate, channels, 16, 1_000));
    assert_eq!(captured.samples(), samples.as_slice());
    assert_eq!(captured.pcm_s16le(), pcm, "PCM16LE input bytes survive decode/canonicalization exactly");
    assert_eq!(decode_wav(&captured.canonical_wav()).unwrap(), captured, "canonical WAVE is itself a valid decoded audio value");

    let audio = ManualTransport::default();
    let router = ModelRouter::new(vec![ModelRoute::new(
        provider_rule("audio-local", "audio-model", &["low", "high"], None),
        ModelCapabilities::all(),
        Arc::new(audio.clone()) as Arc<dyn ModelTransport + Send + Sync>,
    )]);
    let (host, _) = bare_host(Arc::new(router));
    let mut rig = Rig { host, now: NOW + 10_000, transport: ManualTransport::default(), device: Arc::new(RecordingDevice::default()) };
    let mut config = external_route("audio-file", "audio-local", "audio-model", Protocol::Functions);
    config.input.blocks = vec![
        BlockSpec { kind: BlockKind::Text, text: "listen to the captured wav".to_owned(), ..Default::default() },
        BlockSpec { kind: BlockKind::Audio, source: Some("program:17.filter".to_owned()), ..Default::default() },
    ];
    let handle = rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).expect("audio trigger registers");
    let captured_us = rig.now + 1;
    let generation = rig.host.scene().generation;
    let staged_live = rig.host.stage_captured_audio(&captured, 1, captured_us);
    assert!(staged_live >= 1, "producer block is staged through the formal live-instance path");
    {
        let staged = rig.host.staged_for_mut(handle).expect("registered trigger has a scoped staging area").get(1).expect("audio feed 1 is visible to this live handle");
        assert_eq!(staged.sample, hyperreactor_kernel::host::assembly::PreparedSample::Audio(vec![captured.data_url()]));
        assert_eq!((staged.generation, staged.prepared_us), (generation, captured_us));
    }

    let sent = rig.now + 1_000_000;
    assert_eq!(rig.host.deliver(hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "audio-file".to_owned() }, sent), 1);
    let sink = audio.sink(0);
    let _ = sink.send(TransportEvent::TextDelta("heard".to_owned()));
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.settle_at(sent + 400_000);
    let requests = audio.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "the audio block is an observation and produces one formal model request");
    let value = serde_json::to_value(&requests[0].input).unwrap();
    let content = content_of(&value);
    let audio_urls: Vec<String> = content.iter().filter(|part| part["type"] == "input_audio").filter_map(|part| part["audio_url"].as_str().map(str::to_owned)).collect();
    let expected_url = captured.data_url();
    assert!(expected_url.starts_with(AUDIO_WAV_DATA_URL_PREFIX));
    assert_eq!(audio_urls, vec![expected_url.clone()], "model sees the real decoded canonical WAVE, not a fabricated marker");
    let encoded = audio_urls[0].strip_prefix(AUDIO_WAV_DATA_URL_PREFIX).unwrap();
    let carried = STANDARD.decode(encoded).expect("request audio_url carries strict base64");
    assert_eq!(carried, captured.canonical_wav());
    let decoded_back = decode_wav(&carried).expect("the exact bytes on the model wire decode as the captured WAVE");
    assert_eq!(decoded_back.samples(), samples.as_slice());
    let prompt = texts(&requests[0].input).join(" | ");
    assert!(prompt.contains("listen to the captured wav"), "same round also carries its text instruction: {prompt}");
    let _ = fs::remove_file(&path); let _ = fs::remove_dir(&dir);
}


#[test]
fn w5_real_extensible_pcm_and_float32_files_reach_formal_audio_request() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use hyperreactor_kernel::media::audio::{AudioFileProducer, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE, WAVE_FORMAT_IEEE_FLOAT, decode_wav};
    use std::fs;
    fn with_fmt(fmt: &[u8], data: &[u8]) -> Vec<u8> {
        let mut v = Vec::new(); v.extend_from_slice(b"RIFF"); v.extend_from_slice(&((4 + 8 + fmt.len() + 8 + data.len()) as u32).to_le_bytes()); v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt "); v.extend_from_slice(&(fmt.len() as u32).to_le_bytes()); v.extend_from_slice(fmt);
        v.extend_from_slice(b"data"); v.extend_from_slice(&(data.len() as u32).to_le_bytes()); v.extend_from_slice(data); v
    }
    fn ext_fmt(guid: &[u8; 16], channels: u16, rate: u32, bits: u16, valid: u16) -> Vec<u8> {
        let align = channels * bits / 8; let mut f = Vec::new();
        f.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes()); f.extend_from_slice(&channels.to_le_bytes()); f.extend_from_slice(&rate.to_le_bytes()); f.extend_from_slice(&(rate * u32::from(align)).to_le_bytes()); f.extend_from_slice(&align.to_le_bytes()); f.extend_from_slice(&bits.to_le_bytes());
        f.extend_from_slice(&22u16.to_le_bytes()); f.extend_from_slice(&valid.to_le_bytes()); f.extend_from_slice(&0u32.to_le_bytes()); f.extend_from_slice(guid); assert_eq!(f.len(), 40); f
    }
    let pcm_samples: Vec<i16> = [0, 32767, -32768, 1234, -2345, 30000, 1, -1].to_vec();
    let pcm_bytes: Vec<u8> = pcm_samples.iter().flat_map(|x| x.to_le_bytes()).collect();
    let ext_pcm = with_fmt(&ext_fmt(&KSDATAFORMAT_SUBTYPE_PCM, 2, 44_100, 16, 16), &pcm_bytes);
    let classic_float_samples = [0.0f32, -0.0, 1.0, -1.0, 0.5, -0.5, 0.25, -0.25];
    let classic_expected = [0i16, 0, 32767, -32768, 16384, -16384, 8192, -8192];
    let float_bytes: Vec<u8> = classic_float_samples.iter().flat_map(|x| x.to_le_bytes()).collect();
    let mut classic_float_fmt = Vec::new(); classic_float_fmt.extend_from_slice(&WAVE_FORMAT_IEEE_FLOAT.to_le_bytes()); classic_float_fmt.extend_from_slice(&1u16.to_le_bytes()); classic_float_fmt.extend_from_slice(&48_000u32.to_le_bytes()); classic_float_fmt.extend_from_slice(&(48_000u32 * 4).to_le_bytes()); classic_float_fmt.extend_from_slice(&4u16.to_le_bytes()); classic_float_fmt.extend_from_slice(&32u16.to_le_bytes());
    let classic_float = with_fmt(&classic_float_fmt, &float_bytes);
    let ext_float_input = [0.75f32, -0.75, 1.0, -1.0];
    let ext_float_expected = [24575i16, -24576, 32767, -32768];
    let ext_float_bytes: Vec<u8> = ext_float_input.iter().flat_map(|x| x.to_le_bytes()).collect();
    let ext_float = with_fmt(&ext_fmt(&KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, 1, 16_000, 32, 32), &ext_float_bytes);
    let cases: Vec<(&str, Vec<u8>, Vec<i16>, u32, u16)> = vec![
        ("extensible_pcm16_stereo", ext_pcm, pcm_samples, 44_100, 2),
        ("classic_float32_mono", classic_float, classic_expected.to_vec(), 48_000, 1),
        ("extensible_float32_mono", ext_float, ext_float_expected.to_vec(), 16_000, 1),
    ];
    let audio = ManualTransport::default();
    let router = ModelRouter::new(vec![ModelRoute::new(provider_rule("audio-local", "audio-model", &["low", "high"], None), ModelCapabilities::all(), Arc::new(audio.clone()) as Arc<dyn ModelTransport + Send + Sync>)]);
    let (host, _) = bare_host(Arc::new(router));
    let mut rig = Rig { host, now: NOW + 10_000, transport: ManualTransport::default(), device: Arc::new(RecordingDevice::default()) };
    let mut config = external_route("audio-formats", "audio-local", "audio-model", Protocol::Functions);
    config.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "listen to the real audio formats".to_owned(), ..Default::default() }, BlockSpec { kind: BlockKind::Audio, source: Some("program:17.filter".to_owned()), ..Default::default() }];
    let handle = rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).expect("audio trigger registers");
    let dir = std::env::temp_dir().join(format!("hr-phase49-audio-{}", std::process::id())); let _ = fs::remove_dir_all(&dir); fs::create_dir_all(&dir).unwrap();
    for (index, (name, wav_bytes, expected, rate, channels)) in cases.into_iter().enumerate() {
        let path = dir.join(format!("{name}.wav")); fs::write(&path, &wav_bytes).unwrap();
        let captured = AudioFileProducer::capture(&path).unwrap_or_else(|e| panic!("{name} capture failed: {e:?}"));
        assert_eq!((captured.sample_rate(), captured.channels()), (rate, channels), "{name} metadata");
        assert_eq!(captured.samples(), expected.as_slice(), "{name} normalized samples");
        let canonical = captured.canonical_wav(); assert_eq!(canonical[20..22], [1, 0], "{name} canonical tag is PCM"); assert_eq!(canonical[34..36], [16, 0], "{name} canonical bits16");
        assert_eq!(decode_wav(&canonical).unwrap(), captured, "{name} canonical PCM16 is decodable to the same value");
        let captured_us = rig.now + 1; let generation = rig.host.scene().generation;
        assert!(rig.host.stage_captured_audio(&captured, 1, captured_us) >= 1, "{name} staged through Host");
        { let staged = rig.host.staged_for_mut(handle).unwrap().get(1).unwrap(); assert_eq!(staged.sample, hyperreactor_kernel::host::assembly::PreparedSample::Audio(vec![captured.data_url()]), "{name} scoped official sample"); assert_eq!((staged.generation, staged.prepared_us), (generation, captured_us)); }
        let sent = rig.now + 1_000_000;
        assert_eq!(rig.host.deliver(hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "audio-formats".to_owned() }, sent), 1, "{name} delivers");
        let sink = audio.sink(index); let _ = sink.send(TransportEvent::TextDelta("heard".to_owned())); let _ = sink.send(TransportEvent::Completed { usage: None });
        rig.settle_at(sent + 400_000);
        let requests = audio.requests.lock().unwrap().clone(); assert_eq!(requests.len(), index + 1, "{name} yields one request per delivery");
        let value = serde_json::to_value(&requests[index].input).unwrap(); let content = content_of(&value);
        let urls: Vec<String> = content.iter().filter(|part| part["type"] == "input_audio").filter_map(|part| part["audio_url"].as_str().map(str::to_owned)).collect();
        let expected_url = captured.data_url(); assert_eq!(urls, vec![expected_url.clone()], "{name} carries exactly the producer URL");
        let carried = STANDARD.decode(urls[0].strip_prefix(hyperreactor_kernel::media::audio::AUDIO_WAV_DATA_URL_PREFIX).unwrap()).unwrap();
        assert_eq!(carried, canonical, "{name} actual request wire bytes equal canonical PCM16 WAVE");
        assert_eq!(decode_wav(&carried).unwrap().samples(), expected.as_slice(), "{name} wire decodes to expected finite PCM16 samples");
        assert!(texts(&requests[index].input).join(" | ").contains("listen to the real audio formats"), "{name} preserves instruction");
        let _ = fs::remove_file(&path);
    }
    let _ = fs::remove_dir(&dir);
}


#[test]
fn w5_nonframe_max_age_signal_payload_guard_keeps_fresh_guarded_positive_path() {
    let run = |max_age_ms: Option<u64>| -> String {
        let mut rig = Rig::new();
        rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(sender_config()), rig.now).expect("sender registers");
        let mut receiver = signal_receiver_config();
        // blocks[3] is the signal-sourced Program feed that carries the payload.
        assert!(receiver.input.blocks[3].source.as_deref() == Some("signal"));
        receiver.input.blocks[3].max_age_ms = max_age_ms;
        rig.host.register(1, Ring::Reactor, Rights::ALL, Arc::new(receiver), rig.now).expect("receiver registers");
        rig.now += 1_000_000;
        install_receiver_images(&mut rig, true);
        let sent = rig.now;
        let (input, _) = run_signal_round(&mut rig, "guarded-fresh-payload", sent, false);
        texts(input.as_array().expect("receiver input")).join(" | ")
    };
    let unbounded = run(None);
    assert!(unbounded.contains("guarded-fresh-payload"), "unbounded signal payload as before: {unbounded:?}");
    let bounded = run(Some(1_000_000));
    assert!(bounded.contains("guarded-fresh-payload"), "guard with a generous max_age keeps a just-fired signal payload: {bounded:?}");
    assert!(!bounded.contains("signal payload omitted"), "no spurious stale omission: {bounded:?}");
    // Smallest valid bound: the just-fired signal turn is at age <= 1ms and its
    // payload is still delivered; the guard does not reject fresh-origin payloads.
    let tight = run(Some(1));
    assert!(tight.contains("guarded-fresh-payload"), "tight bound accepts just-fired signal: {tight:?}");
    assert!(!tight.contains("signal payload omitted"), "{tight:?}");
}

#[test]
fn w5_nonframe_max_age_receipts_use_kernel_at_us_and_omit_stale_entries() {
    let run = |max_age_ms: Option<u64>| -> (usize, String, Vec<String>) {
        let transport = ManualTransport::default();
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider_rule("receipt-age", "receipt-model", &["low", "high"], None),
            ModelCapabilities::text_only(),
            Arc::new(transport.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        )]);
        let (host, _) = bare_host(Arc::new(router));
        let mut rig = Rig { host, now: NOW + 10_000, transport: ManualTransport::default(), device: Arc::new(RecordingDevice::default()) };
        let config = text_feed_config("receipt-age", "receipt-age", "receipt-model", vec![
            BlockSpec { kind: BlockKind::Text, text: "receipt summary".to_owned(), ..Default::default() },
            BlockSpec { kind: BlockKind::Receipts, source: Some("receipts".to_owned()), max_age_ms, ..Default::default() },
        ]);
        rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).expect("receipt trigger registers");
        // Round 0 performs a real action so the kernel records an actual receipt.at_us.
        let first = rig.now + 1_000_000;
        let warm = run_route_round(&mut rig, &transport, "receipt-age", first, true);
        assert!(!texts(warm.as_array().unwrap()).join(" | ").contains("reported="), "no action receipt existed before the click");
        let sent = rig.now + 1_000_000;
        let input = run_route_round(&mut rig, &transport, "receipt-age", sent, false);
        let prompt = texts(input.as_array().unwrap()).join(" | ");
        let aborted = rig.host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::RoundAborted).filter_map(|event| event.data["reason"].as_str().map(str::to_owned)).collect();
        (transport.requests.lock().unwrap().len(), prompt, aborted)
    };
    let (count, prompt, aborted) = run(None);
    assert_eq!(count, 2, "unbounded receipts control sends both rounds: {aborted:?}");
    assert!(prompt.contains("reported="), "real kernel receipt is rendered without a bound: {prompt:?}");
    let (count, prompt, aborted) = run(Some(100_000));
    assert_eq!(count, 2, "loose 100s age keeps actual receipt: {aborted:?}");
    assert!(prompt.contains("reported=") && !prompt.contains("omitted") && !prompt.contains("no action receipt"), "fresh receipt rendered: {prompt:?}");
    let (count, prompt, aborted) = run(Some(1));
    assert_eq!(count, 2, "static text keeps the stale-receipt round observable: {aborted:?}");
    assert!(!prompt.contains("reported="), "stale receipt lines are never sent: {prompt:?}");
    assert!(prompt.contains("no action receipt within max_age_ms"), "explicit missing diagnostic for all-stale receipts: {prompt:?}");
}

fn followed_audio() -> (Host, ManualTransport, Handle, u64) {
    followed_audio_with_age(0, Some(100))
}

fn followed_audio_with_age(offset: u64, max_age_ms: Option<u64>) -> (Host, ManualTransport, Handle, u64) {
    use hyperreactor_kernel::{media::audio::CapturedAudio, triggers::Event};
    let transport = ManualTransport::default();
    let routes = [("sound", ModelCapabilities::all()), ("plain", ModelCapabilities::text_only())]
        .into_iter()
        .map(|(name, caps)| ModelRoute::new(
            provider_rule("local", name, &["high"], None), caps, Arc::new(transport.clone()),
        ))
        .collect();
    let (mut host, now) = bare_host(Arc::new(ModelRouter::new(routes)));
    let mut config = external_route("listen", "local", "sound", Protocol::Functions);
    config.context.follow = true;
    config.input.blocks.push(BlockSpec {
        kind: BlockKind::Audio,
        source: Some("program:17.filter".into()),
        max_age_ms,
        ..Default::default()
    });
    let owner = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), now).unwrap();
    let pcm = CapturedAudio::from_pcm16(16_000, 1, vec![13, -9, 2, -1]).unwrap();
    let block = pcm.prepared_block(1, host.scene().generation, now + offset);
    host.staged_for_mut(owner).unwrap().install(block);
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now), 1);
    let sink = transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("heard".into())));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    settle_bare(&mut host, now + 1_000);
    assert!(host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted));
    host.staged_for_mut(owner).unwrap().clear();
    (host, transport, owner, now)
}

#[test]
fn audio_history_respects_the_original_deadline_without_an_active_clip() {
    use hyperreactor_kernel::triggers::Event;
    for delay in [150_000, 10_000] {
        let (mut host, transport, owner, captured) = followed_audio();
        let now = captured + delay;
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now), 1);
        let sink = transport.sink(1);
        let input = &transport.requests()[1].input;
        let (suffix, history) = input.split_last().unwrap();
        assert!(history.iter().any(|item| item["content"].as_array().is_some_and(
            |parts| parts.iter().any(|part| part["type"] == "input_audio")
        )), "first clip must actually be in history");
        assert!(!suffix["content"].as_array().unwrap().iter().any(|part| part["type"] == "input_audio"));
        let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
        let bounds = (round.evidence_us, round.evidence_deadline_us);
        assert!(sink.send(TransportEvent::FunctionArgsDone {
            call_id: "followed-decision".into(),
            name: "click".into(),
            arguments: r#"{"x":10,"y":20}"#.into(),
        }));
        assert!(sink.send(TransportEvent::Completed { usage: None }));
        settle_bare(&mut host, now + 1_000);
        let fresh = delay < 100_000;
        assert_eq!(host.bridge().stats().applied, u64::from(fresh), "delay={delay}, bounds={bounds:?}");
        assert_eq!(bounds, (Some(captured), Some(captured + 100_000)));
        host.shutdown();
    }
}

#[test]
fn audio_history_config_edits_can_tighten_but_never_refresh_a_clip() {
    use hyperreactor_kernel::{contract::ConfigVersion, triggers::Event};
    for (limit, deadline) in [(Some(20), 20_000), (Some(500), 100_000), (None, 100_000)] {
        let (mut host, transport, owner, captured) = followed_audio();
        let mut config = external_route("listen", "local", "sound", Protocol::Functions);
        config.context.follow = true;
        if let Some(ms) = limit {
            config.input.blocks.push(BlockSpec {
                kind: BlockKind::Audio,
                source: Some("program:17.filter".into()),
                max_age_ms: Some(ms),
                ..Default::default()
            });
        }
        let now = captured + 50_000;
        host.kernel_mut().replace_config(
            owner, Arc::new(config), ConfigVersion::new(2).unwrap(), now,
        ).unwrap();
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now), 1);
        let sink = transport.sink(1);
        let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
        assert_eq!(round.evidence_us, Some(captured));
        assert_eq!(round.evidence_deadline_us, Some(captured + deadline));
        assert!(sink.send(TransportEvent::Completed { usage: None }));
        settle_bare(&mut host, now + 1_000);
        host.shutdown();
    }
}

#[test]
fn audio_history_future_capture_cannot_extend_a_new_age_limit() {
    use hyperreactor_kernel::{contract::ConfigVersion, triggers::Event};
    let (mut host, transport, owner, first) = followed_audio_with_age(1_000_000, None);
    let mut config = external_route("listen", "local", "sound", Protocol::Functions);
    config.context.follow = true;
    config.input.blocks.push(BlockSpec {
        kind: BlockKind::Audio,
        source: Some("program:17.filter".into()),
        max_age_ms: Some(20),
        ..Default::default()
    });
    let now = first + 50_000;
    host.kernel_mut().replace_config(
        owner, Arc::new(config), ConfigVersion::new(2).unwrap(), now,
    ).unwrap();
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now), 1);
    let sink = transport.sink(1);
    let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
    let deadline = round.evidence_deadline_us;
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: "future".into(),
        name: "click".into(),
        arguments: r#"{"x":10,"y":20}"#.into(),
    }));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    settle_bare(&mut host, now + 1_000);
    assert_eq!(host.bridge().stats().applied, 0, "deadline={deadline:?}");
    assert_eq!(deadline, Some(0));
    assert!(host.bus().snapshot(0).iter().any(|event| event.kind == EventKind::EffectRejected));
    host.shutdown();
}

#[test]
fn audio_history_copy_does_not_borrow_an_identical_messages_time() {
    use hyperreactor_kernel::{host::assembly, inference, prompt::CachePoint, triggers::Event};
    let (mut host, transport, owner, captured) = followed_audio();
    // Import the same bytes as an independent history. A matching URL alone
    // cannot prove when the recording was captured in this Host.
    let message = transport.requests()[0].input.last().unwrap().clone();
    let point = CachePoint::committed(
        vec![message], assembly::core_tools(), inference::Protocol::Functions,
    ).unwrap();
    assert!(host.kernel_mut().retarget_prompt(owner, point));
    let now = captured + 10_000;
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now), 1);
    let sink = transport.sink(1);
    let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
    assert_eq!((round.evidence_us, round.evidence_deadline_us), (Some(0), Some(0)));
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: "imported".into(),
        name: "click".into(),
        arguments: r#"{"x":10,"y":20}"#.into(),
    }));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    settle_bare(&mut host, now + 1_000);
    assert_eq!(host.bridge().stats().applied, 0);
    assert!(host.bus().snapshot(0).iter().any(|event| event.kind == EventKind::EffectRejected));
    host.shutdown();
}

#[test]
fn audio_history_never_reaches_a_text_only_route_after_an_edit() {
    use hyperreactor_kernel::{contract::ConfigVersion, triggers::Event};
    let (mut host, transport, owner, captured) = followed_audio();
    let mut config = external_route("listen", "local", "plain", Protocol::Functions);
    config.context.follow = true;
    let now = captured + 20_000;
    host.kernel_mut().replace_config(
        owner, Arc::new(config), ConfigVersion::new(2).unwrap(), now,
    ).unwrap();
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now), 1);
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "text-only transport was handed history containing audio: {:?}",
        requests.last().map(|req| req.input.iter().filter_map(|item| item["content"].as_array())
            .flatten().filter_map(|part| part["type"].as_str()).collect::<Vec<_>>()));
    assert!(host.bus().snapshot(0).iter().any(|event| {
        event.kind == EventKind::RoundAborted
            && event.data["reason"].as_str().is_some_and(|reason| reason.contains("audio"))
    }));
    // An explicit switch to a clean point lets the new route proceed.
    let clean = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![], hyperreactor_kernel::host::assembly::core_tools(),
        hyperreactor_kernel::inference::Protocol::Functions,
    ).unwrap();
    assert!(host.kernel_mut().retarget_prompt(owner, clean));
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "listen".into() }, now + 50_000), 1);
    let sink = transport.sink(1);
    let requests = transport.requests();
    assert_eq!(requests[1].model, "plain");
    assert!(!requests[1].input.iter().filter_map(|item| item["content"].as_array())
        .flatten().any(|part| part["type"] == "input_audio"));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    settle_bare(&mut host, now + 51_000);
    host.shutdown();
}

#[test]
fn targeted_audio_never_replaces_another_live_triggers_feed() {
    use hyperreactor_kernel::{contract::ConfigVersion, media::audio::CapturedAudio, triggers::Event};

    let transport = ManualTransport::default();
    let router = ModelRouter::new(vec![ModelRoute::new(
        provider_rule("local", "sound", &["high"], None),
        ModelCapabilities::all(),
        Arc::new(transport.clone()),
    )]);
    let (mut host, mut now) = bare_host(Arc::new(router));
    let config = |channel| {
        let mut c = external_route(channel, "local", "sound", Protocol::Functions);
        c.input.blocks.push(serde_json::from_value(serde_json::json!({
            "kind":"audio", "source":"program:17.filter", "params":{"min_media_items":1}
        })).unwrap());
        Arc::new(c)
    };
    let a = host.register(0, Ring::Reactor, Rights::ALL, config("draft"), now).unwrap();
    let b = host.register(1, Ring::Reactor, Rights::ALL, config("listen"), now).unwrap();
    let left = CapturedAudio::from_pcm16(16_000, 1, vec![3, -1, 4, -1]).unwrap();
    let right = CapturedAudio::from_pcm16(16_000, 1, vec![5, -9, 2, -6]).unwrap();
    let generation = host.scene().generation;
    let block = host.stage_captured_audio_for(a, &left, 1, now).unwrap();
    assert_eq!((block.feed, block.generation, block.prepared_us), (1, generation, now));
    assert!(host.staged_for_mut(b).unwrap().get(1).is_none());
    host.stage_captured_audio_for(b, &right, 1, now + 1).unwrap();

    // An edit changes the staging scope even though the Handle is unchanged.
    host.kernel_mut().replace_config(
        a, config("revised"), ConfigVersion::new(2).unwrap(), now + 2,
    ).unwrap();
    assert!(host.staged_for_mut(a).unwrap().get(1).is_none());
    host.stage_captured_audio_for(a, &left, 1, now + 3).unwrap();
    assert_eq!(host.staged_for_mut(b).unwrap().get(1).unwrap().prepared_us, now + 1);

    now += 4;
    for (i, (channel, expected)) in [("listen", &right), ("revised", &left)].into_iter().enumerate() {
        assert_eq!(host.deliver(Event::ExternalChannel { channel: channel.into() }, now), 1);
        let sink = transport.sink(i);
        let request = &transport.requests()[i];
        let content = content_of(&serde_json::to_value(&request.input).unwrap());
        let clips: Vec<_> = content.iter()
            .filter(|part| part["type"] == "input_audio")
            .map(|part| part["audio_url"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(clips, [expected.data_url()]);
        assert!(sink.send(TransportEvent::Completed { usage: None }));
        now = settle_bare(&mut host, now);
    }
    host.shutdown();
}

#[test]
fn targeted_audio_does_not_follow_a_retired_handle_into_a_reused_slot() {
    use hyperreactor_kernel::{media::audio::CapturedAudio, triggers::Event};

    let transport = ManualTransport::default();
    let (mut host, now) = bare_host(Arc::new(transport.clone()));
    let mut config = route_config(Protocol::Functions);
    config.limits.max_fires = Some(1);
    let config = Arc::new(config);
    let old = host.register(0, Ring::Reactor, Rights::ALL, config.clone(), now).unwrap();
    let pcm = CapturedAudio::from_pcm16(16_000, 1, vec![1, -2]).unwrap();
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, now), 1);
    assert!(transport.sink(0).send(TransportEvent::Completed { usage: None }));
    let now = settle_bare(&mut host, now);
    assert!(host.stage_captured_audio_for(old, &pcm, 1, now).is_none());
    let current = host.register(0, Ring::Reactor, Rights::ALL, config, now).unwrap();
    assert_ne!(old, current);
    assert!(host.stage_captured_audio_for(old, &pcm, 1, now).is_none());
    assert!(host.staged_for_mut(current).unwrap().get(1).is_none());
    host.shutdown();
}

#[test]
fn required_audio_is_not_satisfied_by_an_omission_note() {
    use hyperreactor_kernel::{media::audio::CapturedAudio, triggers::Event};

    for (capabilities, stale) in [(ModelCapabilities::text_only(), false), (ModelCapabilities::all(), true)] {
        let transport = ManualTransport::default();
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider_rule("local", "decision", &["high"], None),
            capabilities,
            Arc::new(transport.clone()),
        )]);
        let (mut host, now) = bare_host(Arc::new(router));
        let mut config = external_route("decide", "local", "decision", Protocol::Functions);
        config.input.blocks.push(serde_json::from_value(serde_json::json!({
            "kind":"audio", "source":"program:17.filter", "max_age_ms":20,
            "params":{"min_media_items":1}
        })).unwrap());
        let owner = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), now).unwrap();
        let pcm = CapturedAudio::from_pcm16(16_000, 1, vec![1, -1, 2, -2]).unwrap();
        assert!(host.stage_captured_audio(&pcm, 1, now) > 0);
        let when = if stale { now + 20_001 } else { now };
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "decide".into() }, when), 1);
        assert!(transport.requests().is_empty());
        assert!(host.rounds().is_empty());
        assert!(host.bus().snapshot(0).iter().any(|event| {
            event.kind == EventKind::FrameMissing && event.trigger == Some(owner)
                && event.data["block"] == 1 && event.data["available"] == 0
        }));
        host.shutdown();
    }
}

#[test]
fn audio_deadline_follows_the_request_sent_to_the_model() {
    use hyperreactor_kernel::{media::audio::CapturedAudio, triggers::Event};

    for accepts_audio in [true, false] {
        let transport = ManualTransport::default();
        let capabilities = if accepts_audio {
            ModelCapabilities::all()
        } else {
            ModelCapabilities::text_only()
        };
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider_rule("local", "decision", &["high"], None),
            capabilities,
            Arc::new(transport.clone()),
        )]);
        let (mut host, now) = bare_host(Arc::new(router));
        let mut config = external_route("decide", "local", "decision", Protocol::Functions);
        config.input.blocks.push(BlockSpec {
            kind: BlockKind::Audio,
            source: Some("program:17.filter".into()),
            max_age_ms: Some(20),
            ..Default::default()
        });
        let owner = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), now).unwrap();
        let pcm = CapturedAudio::from_pcm16(16_000, 1, vec![1, -1, 2, -2]).unwrap();
        assert!(host.stage_captured_audio(&pcm, 1, now) > 0);
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "decide".into() }, now), 1);
        let sink = transport.sink(0);
        let request = &transport.requests()[0];
        let content = content_of(&serde_json::to_value(&request.input).unwrap());
        assert_eq!(content.iter().any(|part| part["type"] == "input_audio"), accepts_audio);
        let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
        let bounds = (round.evidence_us, round.evidence_deadline_us);

        // A late answer based on the clip expires. A text-only answer was
        // independent of that clip and the omission notice carries no audio.
        assert!(sink.send(TransportEvent::FunctionArgsDone {
            call_id: "decision".into(),
            name: "click".into(),
            arguments: r#"{"x":10,"y":20}"#.into(),
        }));
        assert!(sink.send(TransportEvent::Completed { usage: None }));
        settle_bare(&mut host, now + 20_001);
        assert_eq!(
            host.bridge().stats().applied, u64::from(!accepts_audio),
            "audio={accepts_audio}, bounds={bounds:?}",
        );
        let expired = host.bus().snapshot(0).iter().filter(|event| {
            event.kind == EventKind::EffectRejected
                && event.data["reason"].as_str().is_some_and(|s| s.starts_with("stale before dispatch"))
        }).count();
        assert_eq!(expired, usize::from(accepts_audio));
        assert_eq!(bounds, (accepts_audio.then_some(now), accepts_audio.then_some(now + 20_000)));
        host.shutdown();
    }
}

fn trimmed_audio_round(required: Option<usize>) -> (Host, ManualTransport, Handle, u64, String) {
    use hyperreactor_kernel::{
        budget::ModelLimits,
        host::assembly::{PreparedBlock, PreparedSample},
        media::audio::CapturedAudio,
        triggers::Event,
    };

    let transport = ManualTransport::default();
    let router = ModelRouter::new(vec![ModelRoute::new(
        provider_rule("local", "decision", &["high"], None),
        ModelCapabilities::all(),
        Arc::new(transport.clone()),
    )]);
    let mut options = HostConfig::default();
    options.budget.model = Some(ModelLimits {
        context: 8_192,
        max_output: 128,
        default_output: 128,
        ..ModelLimits::deepseek()
    });
    let (mut host, now) = bare_host_with_config(Arc::new(router), options);
    let mut config = external_route("decide", "local", "decision", Protocol::Functions);
    config.context.follow = true;
    config.input.tools.core = false;
    config.input.tools.tail.clear();
    for ms in [20, 100] {
        config.input.blocks.push(BlockSpec {
            kind: BlockKind::Audio,
            source: Some("program:17.filter".into()),
            max_age_ms: Some(ms),
            ..Default::default()
        });
    }
    if let Some(block) = required {
        config.input.blocks[block].params.insert("min_media_items".into(), serde_json::json!(1));
    }
    let owner = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), now).unwrap();
    // The first and last clips have identical bytes but different capture times.
    // Fitting the window requires removing both clips of the first feed.
    let small = CapturedAudio::from_pcm16(16_000, 1, vec![1, -1]).unwrap();
    let large = CapturedAudio::from_pcm16(16_000, 1, vec![2; 64_000]).unwrap();
    let generation = host.scene().generation;
    host.staged_for_mut(owner).unwrap().install(PreparedBlock {
        feed: 1, generation, prepared_us: now - 5_000,
        sample: PreparedSample::Audio(vec![small.data_url(), large.data_url()]),
    });
    host.staged_for_mut(owner).unwrap().install(small.prepared_block(2, generation, now));
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "decide".into() }, now), 1);
    (host, transport, owner, now, small.data_url())
}

#[test]
fn required_audio_must_survive_the_budget_in_its_own_block() {
    use hyperreactor_kernel::triggers::Event;
    for block in [1, 2] {
        let (mut host, transport, owner, now, _) = trimmed_audio_round(Some(block));
        if block == 2 {
            let sink = transport.sink(0);
            assert!(sink.send(TransportEvent::TextDelta("ok".into())));
            assert!(sink.send(TransportEvent::Completed { usage: None }));
            settle_bare(&mut host, now + 1);
            assert!(host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted));
            // The second clip is now in the selected history and still fresh.
            // An absent current clip must stop the next request anyway.
            host.staged_for_mut(owner).unwrap().clear();
            assert_eq!(host.deliver(Event::ExternalChannel { channel: "decide".into() }, now + 10_000), 1);
        }
        assert_eq!(transport.requests().len(), usize::from(block == 2));
        assert!(host.rounds().is_empty());
        assert!(host.bus().snapshot(0).iter().any(|event| {
            event.kind == EventKind::FrameMissing && event.trigger == Some(owner)
                && event.data["block"] == block && event.data["available"] == 0
                && event.data["required"] == 1 && event.data["count"] == 1
        }));
        host.shutdown();
    }
}

#[test]
fn required_frame_minimum_counts_distinct_slots_not_repeated_references() {
    use hyperreactor_kernel::{
        contract::config::{FeedSpec, FeedWindow, LatestWindow},
        host::assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
        triggers::Event,
    };
    let mut rig = Rig::new();
    let mut config = route_config(Protocol::Functions);
    config.source.external = Some(ExternalSpec {
        channel: "frames".to_owned(),
    });
    let mut second = BlockSpec {
        kind: BlockKind::Image,
        source: Some("feed:11".to_owned()),
        ..Default::default()
    };
    second
        .params
        .insert("min_media_items".into(), serde_json::json!(2));
    config.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "describe frames".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:11".to_owned()),
            ..Default::default()
        },
        second,
    ];
    config.capture.feeds = vec![FeedSpec {
        id: 11,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 2,
                max_age_ms: 10_000,
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    let handle = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now)
        .expect("frame trigger registers");
    let stage = |rig: &mut Rig, images: Vec<PreparedImage>| {
        rig.host.stage_for_live(PreparedBlock {
            feed: capture_feed_key(11),
            sample: PreparedSample::Images(images),
            prepared_us: rig.now,
            generation: 1,
        });
    };
    // One frame slot referenced by both image blocks still counts once.
    let captured = rig.now;
    stage(
        &mut rig,
        vec![prepared_image("data:image/jpeg;base64,ONE", captured)],
    );
    let sent = rig.now + 1_000_000;
    assert_eq!(
        rig.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            sent,
        ),
        1
    );
    assert!(
        rig.transport.requests().is_empty(),
        "one frame slot cannot satisfy a required count of two"
    );
    assert!(rig.host.rounds().is_empty());
    let events = rig.host.bus().snapshot(0);
    assert!(
        events.iter().any(|event| {
            event.kind == EventKind::FrameMissing
                && event.trigger == Some(handle)
                && event.data["block"] == 2
                && event.data["feed"] == 11
                && event.data["required"] == 2
                && event.data["available"] == 1
                && event.data["count"] == 1
                && event.data["reason"] == "insufficient media in final input"
        }),
        "a repeated reference reports one available frame slot"
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundAborted && event.trigger == Some(handle)),
        "the shortfall aborts the round"
    );
    // Two independent samples of a stationary scene are two frame slots even
    // when their encoded bytes are identical.
    let same = "data:image/jpeg;base64,STATIONARY";
    let captured = rig.now;
    stage(
        &mut rig,
        vec![
            prepared_image(same, captured),
            prepared_image(same, captured),
        ],
    );
    let sent = rig.now + 2_000_000;
    assert_eq!(
        rig.host.deliver(
            Event::ExternalChannel {
                channel: "frames".to_owned(),
            },
            sent,
        ),
        1
    );
    let sink = rig.transport.sink(0);
    let content = content_of(&serde_json::to_value(&rig.transport.requests()[0].input).unwrap());
    let images = content
        .iter()
        .filter(|part| part["type"] == "input_image")
        .count();
    assert_eq!(
        images, 4,
        "each of the two blocks renders both distinct frame slots"
    );
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    rig.settle_at(sent + 400_000);
    rig.host.shutdown();
}

#[test]
fn required_frame_minimum_is_not_filled_by_committed_history() {
    use hyperreactor_kernel::{
        contract::config::{FeedSpec, FeedWindow, LatestWindow},
        host::assembly::{PreparedBlock, PreparedSample, capture_feed_key},
        triggers::Event,
    };
    let mut rig = Rig::new();
    let mut config = route_config(Protocol::Functions);
    config.source.external = Some(ExternalSpec {
        channel: "follow".to_owned(),
    });
    config.context.follow = true;
    let mut required = BlockSpec {
        kind: BlockKind::Image,
        source: Some("feed:11".to_owned()),
        ..Default::default()
    };
    required
        .params
        .insert("min_media_items".into(), serde_json::json!(1));
    config.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "keep looking".to_owned(),
            ..Default::default()
        },
        required,
    ];
    config.capture.feeds = vec![FeedSpec {
        id: 11,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1_000,
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    let handle = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now)
        .expect("follow trigger registers");
    rig.host.stage_for_live(PreparedBlock {
        feed: capture_feed_key(11),
        sample: PreparedSample::Images(vec![prepared_image(
            "data:image/jpeg;base64,FIRST",
            rig.now,
        )]),
        prepared_us: rig.now,
        generation: 1,
    });
    let sent = rig.now + 1_000_000;
    assert_eq!(
        rig.host.deliver(
            Event::ExternalChannel {
                channel: "follow".to_owned(),
            },
            sent,
        ),
        1
    );
    let sink = rig.transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("seen".to_owned())));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    rig.settle_at(sent + 400_000);
    assert!(
        rig.host
            .bus()
            .snapshot(0)
            .iter()
            .any(|event| event.kind == EventKind::RoundCommitted),
        "the first round commits its frame into history"
    );
    assert_eq!(rig.transport.requests().len(), 1);
    // Drop the current frame; the committed history still carries its image.
    rig.host.staged_for_mut(handle).unwrap().clear();
    let sent = rig.now + 1_000_000;
    assert_eq!(
        rig.host.deliver(
            Event::ExternalChannel {
                channel: "follow".to_owned(),
            },
            sent,
        ),
        1
    );
    assert_eq!(
        rig.transport.requests().len(),
        1,
        "committed history cannot satisfy the current required frame"
    );
    assert!(rig.host.rounds().is_empty());
    let events = rig.host.bus().snapshot(0);
    assert!(
        events.iter().any(|event| {
            event.kind == EventKind::FrameMissing
                && event.trigger == Some(handle)
                && event.data["block"] == 1
                && event.data["feed"] == 11
                && event.data["required"] == 1
                && event.data["available"] == 0
                && event.data["count"] == 1
                && event.data["reason"] == "insufficient media in final input"
        }),
        "history is not counted as a current frame"
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundAborted && event.trigger == Some(handle)),
        "the shortfall aborts the second round"
    );
    rig.host.shutdown();
}

#[test]
fn audio_deadline_tracks_the_surviving_clip_after_budget_trimming() {
    use hyperreactor_kernel::triggers::Event;
    let (mut host, transport, owner, now, small_url) = trimmed_audio_round(None);
    let sink = transport.sink(0);
    let content = content_of(&serde_json::to_value(&transport.requests()[0].input).unwrap());
    let clips: Vec<_> = content.iter().filter_map(|part| part["audio_url"].as_str()).collect();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0], small_url);
    let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
    assert_eq!(round.evidence_us, Some(now));
    assert_eq!(round.evidence_deadline_us, Some(now + 100_000));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    settle_bare(&mut host, now + 1);
    // The earlier, stricter feed was not committed. Following this point
    // must preserve the later clip's own deadline without reviving the first.
    host.staged_for_mut(owner).unwrap().clear();
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "decide".into() }, now + 50_000), 1);
    let second = transport.sink(1);
    let round = host.rounds().iter().find(|round| round.source == owner).unwrap();
    assert_eq!(round.evidence_us, Some(now));
    assert_eq!(round.evidence_deadline_us, Some(now + 100_000));
    assert!(second.send(TransportEvent::Completed { usage: None }));
    settle_bare(&mut host, now + 51_000);
    host.shutdown();
}

#[test]
fn w5_nonframe_max_age_audio_uses_formal_prepared_us_and_fails_closed_without_trusted_age() {
    use hyperreactor_kernel::media::audio::AudioFileProducer;
    // Minimal valid PCM16 mono WAV, decoded by the real producer. The formal
    // stage_captured_audio path writes its captured_us into PreparedBlock.prepared_us.
    let mut wav = Vec::new();
    let pcm = [1i16, -2, 3, -4];
    wav.extend_from_slice(b"RIFF"); wav.extend_from_slice(&(36u32 + 8).to_le_bytes()); wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt "); wav.extend_from_slice(&16u32.to_le_bytes()); wav.extend_from_slice(&1u16.to_le_bytes()); wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&8000u32.to_le_bytes()); wav.extend_from_slice(&16000u32.to_le_bytes()); wav.extend_from_slice(&2u16.to_le_bytes()); wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data"); wav.extend_from_slice(&8u32.to_le_bytes()); for sample in pcm { wav.extend_from_slice(&sample.to_le_bytes()); }
    let captured = AudioFileProducer::decode(&wav).expect("formal audio producer decodes the WAV");
    let run = |max_age_ms: Option<u64>, age_offset_i128: i128, with_text: bool| -> (usize, bool, String, Vec<String>) {
        let audio = ManualTransport::default();
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider_rule("audio-age", "audio-model", &["low", "high"], None),
            ModelCapabilities::all(),
            Arc::new(audio.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        )]);
        let (host, _) = bare_host(Arc::new(router));
        let mut rig = Rig { host, now: NOW + 10_000, transport: ManualTransport::default(), device: Arc::new(RecordingDevice::default()) };
        let mut config = external_route("audio-age", "audio-age", "audio-model", Protocol::Functions);
        let mut blocks = Vec::new();
        if with_text { blocks.push(BlockSpec { kind: BlockKind::Text, text: "listen".to_owned(), ..Default::default() }); }
        blocks.push(BlockSpec { kind: BlockKind::Audio, source: Some("program:17.filter".to_owned()), max_age_ms, ..Default::default() });
        config.input.blocks = blocks;
        rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).expect("audio trigger registers");
        let sent = rig.now + 1_000_000;
        let captured_us = if age_offset_i128 == i128::MIN { 0 } else { u64::try_from(i128::from(sent) + age_offset_i128).expect("nonnegative declared time") };
        assert!(rig.host.stage_captured_audio(&captured, 1, captured_us) >= 1, "official stage_captured_audio path");
        assert_eq!(rig.host.deliver(hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "audio-age".to_owned() }, sent), 1);
        for _ in 0..2_000 { if !audio.requests.lock().unwrap().is_empty() { break; } std::thread::sleep(Duration::from_millis(1)); }
        if audio.requests.lock().unwrap().is_empty() {
            let aborted = rig.host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::RoundAborted).filter_map(|event| event.data["reason"].as_str().map(str::to_owned)).collect();
            assert!(!with_text, "audio-age scenario max_age={max_age_ms:?} offset={age_offset_i128}: text observation should keep request; aborted={aborted:?}");
            return (0, false, String::new(), aborted);
        }
        let sink = audio.sink(0); let _ = sink.send(TransportEvent::TextDelta("heard".to_owned())); let _ = sink.send(TransportEvent::Completed { usage: None });
        rig.settle_at(sent + 400_000);
        let requests = audio.requests.lock().unwrap().clone();
        let carries_audio = requests.iter().any(|request| serde_json::to_value(&request.input).unwrap().to_string().contains("input_audio"));
        let prompt = requests.iter().map(|request| texts(&request.input).join(" | ")).collect::<Vec<_>>().join(" || ");
        let aborted = rig.host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::RoundAborted).filter_map(|event| event.data["reason"].as_str().map(str::to_owned)).collect();
        (requests.len(), carries_audio, prompt, aborted)
    };
    // Unbounded preserves old behavior even for zero declared time.
    for sent_offset in [-1_000_000i128, 0, 1] {
        let (requests, carried, prompt, aborted) = run(None, sent_offset, true);
        assert_eq!(requests, 1, "unbounded audio age offset {sent_offset} sends: {prompt:?} aborted={aborted:?}");
        assert!(carried, "unbounded audio carries input_audio");
        assert!(!prompt.contains("no audio in the requested window"));
    }
    // Declared 1000ms bound: inclusive fresh boundary accepted; stale/future/missing-time are missing observations.
    let (requests, carried, prompt, aborted) = run(Some(1_000), -1_000_000, true);
    assert_eq!((requests, carried), (1, true), "age==max_age_ms is fresh: {prompt:?} {aborted:?}");
    for (offset, label) in [(-1_000_001i128, "stale by 1us"), (1, "future by 1us"), (i128::MIN, "zero/missing manifest time")] {
        let (requests, carried, prompt, aborted) = run(Some(1_000), offset, true);
        assert_eq!(requests, 1, "{label}: text keeps round; aborted={aborted:?}");
        assert!(!carried, "{label}: stale/future audio must not be sent");
        assert!(prompt.contains("no audio in the requested window") && prompt.contains("prepared_us is from the future or older than max_age_ms"), "{label}: explicit missing diagnostic: {prompt:?}");
        assert!(aborted.is_empty(), "{label}: text observation keeps request");
    }
    // Audio as the ONLY observation fails closed (no request, explicit abort).
    for offset in [-1_000_001i128, 1, i128::MIN] {
        let (requests, carried, prompt, aborted) = run(Some(1_000), offset, false);
        assert_eq!((requests, carried), (0, false), "audio-only stale/future/missing time offset {offset}: {prompt:?} {aborted:?}");
        assert_eq!(aborted.len(), 1, "audio-only stale/future/missing time aborts once: {aborted:?}");
        assert!(aborted[0].to_lowercase().contains("observation"), "abort names missing observation: {aborted:?}");
    }
}

#[test]
fn w5_round119_signal_max_age_runtime_injected_stale_future_mixed_and_all_signal_counts() {
    let run = |blocks: Vec<BlockSpec>, delta_us: i128, payload: &str| -> (usize, String, Vec<String>) {
        let transport = ManualTransport::default();
        let router = ModelRouter::new(vec![ModelRoute::new(
            provider_rule("test-provider", "receiver-model", &["low", "high"], None),
            ModelCapabilities::text_only(),
            Arc::new(transport.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        )]);
        let (mut host, _) = bare_host(Arc::new(router));
        let base = NOW + 10_000;
        let sender = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(sender_config()), base).expect("formal sender registers");
        let mut receiver = signal_receiver_config();
        receiver.input.blocks = blocks;
        receiver.capture.feeds.clear();
        let recv = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(receiver), base).expect("formal signal receiver registers");
        assert!(sender.slot() != recv.slot());
        let assembly_now = base + 100_000;
        let fired_us = u64::try_from(i128::from(assembly_now) - delta_us).expect("fired_us nonnegative");
        // Formal kernel delivery builds a real sender Turn; the payload then goes
        // through the same kernel signal_with payload attachment as the sender
        // model's signal tool. We deliberately control when the child is adopted,
        // so assembly_now can be later (stale) or earlier (future) than fired_us.
        let sender_turns = host.kernel_mut().deliver(hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "sender".to_owned() }, fired_us, |_| true);
        assert!(!sender_turns.is_empty(), "real sender turn created");
        let caller = &sender_turns[0];
        let mut children = host.kernel_mut().signal_named_with(caller, "wake", Some(serde_json::Value::String(payload.to_owned())), fired_us, |_, _| true, || true).expect("signal payload accepted");
        assert_eq!(children.len(), 1, "receiver handle subscribes to wake");
        let child = children.remove(0);
        assert_eq!(child.fired_us(), fired_us, "Turn.fired_us is the kernel emission time, not fabricated");
        host.dispatch(child, assembly_now);
        for _ in 0..2_000 { if !transport.requests.lock().unwrap().is_empty() || host.rounds().is_empty() { break; } std::thread::sleep(Duration::from_millis(1)); }
        let requests = transport.requests.lock().unwrap().clone();
        let prompt = requests.iter().map(|request| texts(&request.input).join(" | ")).collect::<Vec<_>>().join(" || ");
        let aborted = host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::RoundAborted).filter_map(|event| event.data["reason"].as_str().map(str::to_owned)).collect();
        for (index, _) in requests.iter().enumerate() {
            let sink = transport.sink(index); let _ = sink.send(TransportEvent::TextDelta("done".to_owned())); let _ = sink.send(TransportEvent::Completed { usage: None });
        }
        host.shutdown();
        (requests.len(), prompt, aborted)
    };
    let signal_block = |kind: BlockKind, max_age_ms: u64| BlockSpec { kind, source: Some("signal".to_owned()), max_age_ms: Some(max_age_ms), ..Default::default() };
    let static_text = || BlockSpec { kind: BlockKind::Text, text: "static-anchor".to_owned(), ..Default::default() };
    let payload = "OLD-SECRET-PAYLOAD";
    // Future by 1us relative to assembly: all three signal-source kinds reject;
    // static text keeps request with explicit omission note and no old value.
    for kind in [BlockKind::Program, BlockKind::Receipts, BlockKind::Sql] {
        let (count, prompt, aborted) = run(vec![static_text(), signal_block(kind, 1_000)], -1, payload);
        assert_eq!(count, 1, "{kind:?} future with static text sends: {aborted:?}");
        assert!(!prompt.contains(payload), "{kind:?} future must not contain old payload: {prompt:?}");
        assert!(prompt.contains("signal payload omitted (round delivery time is from the future or older than max_age_ms)"), "{kind:?} fixed future omission note: {prompt:?}");
        assert!(prompt.contains("static-anchor"), "static text intact: {prompt:?}");
    }
    // Future-only signal (no other observation) also fails closed: omission is not observation.
    for kind in [BlockKind::Program, BlockKind::Receipts, BlockKind::Sql] {
        let (count, prompt, aborted) = run(vec![signal_block(kind, 1_000)], -1, payload);
        assert_eq!(count, 0, "{kind:?} future-only must send zero requests: {prompt:?} {aborted:?}");
        assert_eq!(aborted.len(), 1, "{kind:?} future-only aborts once: {aborted:?}");
        assert!(aborted[0].to_lowercase().contains("noobservation"), "{kind:?} future-only NoObservation: {aborted:?}");
    }

    // Stale by 1us beyond the 1ms bound: same fixed omission for every signal-source kind.
    for kind in [BlockKind::Program, BlockKind::Receipts, BlockKind::Sql] {
        let (count, prompt, aborted) = run(vec![static_text(), signal_block(kind, 1)], 1_001, payload);
        assert_eq!(count, 1, "{kind:?} stale with static text sends: {aborted:?}");
        assert!(!prompt.contains(payload), "{kind:?} stale must not contain old payload: {prompt:?}");
        assert!(prompt.contains("[host] feed 1: signal payload omitted (round delivery time is from the future or older than max_age_ms)"), "{kind:?} fixed stale omission note/feed id: {prompt:?}");
    }
    // Only stale signal (no static text): omission note must NOT count as an observation.
    for kind in [BlockKind::Program, BlockKind::Receipts, BlockKind::Sql] {
        let (count, prompt, aborted) = run(vec![signal_block(kind, 1)], 1_001, payload);
        assert_eq!(count, 0, "{kind:?} stale-only must send zero requests: prompt={prompt:?} aborted={aborted:?}");
        assert!(!prompt.contains(payload));
        assert_eq!(aborted.len(), 1, "{kind:?} stale-only abort once: {aborted:?}");
        assert!(aborted[0].to_lowercase().contains("noobservation"), "{kind:?} fails NoObservation: {aborted:?}");
    }
    // Exact boundary: age == max_age_ms => fresh full payload and no omission.
    let (count, prompt, aborted) = run(vec![signal_block(BlockKind::Program, 1)], 1_000, payload);
    assert_eq!(count, 1, "boundary age==max sends: {aborted:?}");
    assert!(prompt.contains(payload), "boundary fresh preserves payload: {prompt:?}");
    assert!(!prompt.contains("signal payload omitted"), "no omission at boundary: {prompt:?}");
    // Mixed fresh/stale signal sources in the same receiver: same age1001us,
    // Program max_age1ms is stale (fixed omission), Receipts max_age2ms is fresh.
    // Mixed keeps request/observation via the fresh source; old payload occurs
    // only once (fresh) and stale feed has no old value.
    let mixed_blocks = vec![signal_block(BlockKind::Program, 1), signal_block(BlockKind::Receipts, 2)];
    let (count, prompt, aborted) = run(mixed_blocks.clone(), 1_001, payload);
    assert_eq!(count, 1, "mixed fresh/stale keeps request: {aborted:?}");
    assert_eq!(prompt.matches(payload).count(), 1, "payload only through fresh signal source, not stale Program: {prompt:?}");
    assert!(prompt.contains("[host] feed 0: signal payload omitted"), "stale Program block (position0) fixed omission: {prompt:?}");
    assert!(!prompt.contains("[host] feed 1: signal payload omitted"), "fresh Receipts block (position1) not omitted: {prompt:?}");
    // All signal sources stale but static text present: all_signal_count>0 all stale,
    // yet static text still observation; both notes rendered without old payload.
    let all_signal_stale = vec![static_text(), signal_block(BlockKind::Program, 1), signal_block(BlockKind::Receipts, 1), signal_block(BlockKind::Sql, 1)];
    let (count, prompt, aborted) = run(all_signal_stale, 1_001, payload);
    assert_eq!(count, 1, "all signal stale + static text sends: {aborted:?}");
    assert!(!prompt.contains(payload), "no old value from any stale signal consumer: {prompt:?}");
    assert_eq!(prompt.matches("signal payload omitted").count(), 3, "all three stale signal blocks get fixed omission notes: {prompt:?}");
    assert!(prompt.contains("static-anchor"), "static observation remains: {prompt:?}");
    // All signal sources stale, no static: all-signal count still yields NoObservation.
    let all_only = vec![signal_block(BlockKind::Program, 1), signal_block(BlockKind::Receipts, 1), signal_block(BlockKind::Sql, 1)];
    let (count, prompt, aborted) = run(all_only, 1_001, payload);
    assert_eq!(count, 0, "all-signal stale only sends zero: {prompt:?} {aborted:?}");
    assert!(aborted.iter().any(|reason| reason.to_lowercase().contains("noobservation")), "explicit NoObservation with all_signal_count3: {aborted:?}");
    // Future with static text for mixed kinds also leaves no old value; fresh lower bound preserved for all kinds.
    for kind in [BlockKind::Program, BlockKind::Receipts, BlockKind::Sql] {
        let (count, prompt, _) = run(vec![signal_block(kind, 1_000)], 0, payload);
        assert_eq!(count, 1, "{kind:?} fresh age0 sends");
        assert!(prompt.contains(payload) && !prompt.contains("signal payload omitted"), "{kind:?} fresh payload kept: {prompt:?}");
    }
}

#[test]
fn w5_real_wav_file_stream_chunks_each_reach_formal_audio_request() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use hyperreactor_kernel::media::audio::{AUDIO_WAV_DATA_URL_PREFIX, KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE, decode_wav};
    use hyperreactor_kernel::media::audio_stream::{AudioFileStream, AudioStreamConfig};
    use std::fs;
    fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> { let mut v = Vec::new(); v.extend_from_slice(id); v.extend_from_slice(&(payload.len() as u32).to_le_bytes()); v.extend_from_slice(payload); if payload.len() & 1 == 1 { v.push(0); } v }
    fn riff(parts: &[Vec<u8>]) -> Vec<u8> { let body: usize = parts.iter().map(Vec::len).sum(); let mut v = Vec::new(); v.extend_from_slice(b"RIFF"); v.extend_from_slice(&((4 + body) as u32).to_le_bytes()); v.extend_from_slice(b"WAVE"); for part in parts { v.extend_from_slice(part); } v }
    fn pcm_fmt(tag: u16, channels: u16, rate: u32, bits: u16) -> Vec<u8> { let align = channels * bits / 8; let mut f = Vec::new(); f.extend_from_slice(&tag.to_le_bytes()); f.extend_from_slice(&channels.to_le_bytes()); f.extend_from_slice(&rate.to_le_bytes()); f.extend_from_slice(&(rate * u32::from(align)).to_le_bytes()); f.extend_from_slice(&align.to_le_bytes()); f.extend_from_slice(&bits.to_le_bytes()); f }
    fn ext_pcm12_fmt(channels: u16, rate: u32, bits: u16, valid: u16) -> Vec<u8> { let mut f = pcm_fmt(WAVE_FORMAT_EXTENSIBLE, channels, rate, bits); f.extend_from_slice(&22u16.to_le_bytes()); f.extend_from_slice(&valid.to_le_bytes()); f.extend_from_slice(&0u32.to_le_bytes()); f.extend_from_slice(&KSDATAFORMAT_SUBTYPE_PCM); assert_eq!(f.len(), 40); f }
    let odd_junk = chunk(b"JUNK", &[0x11, 0x22, 0x33, 0x44, 0x55]); let odd_tail = chunk(b"LIST", &[1, 2, 3]);
    // Classic stereo PCM16, 7 frames -> chunks of 2,2,2,1 frames with max raw bound 8 bytes.
    let pcm16_samples: Vec<i16> = vec![0, 1, -1, 100, -100, 32767, -32768, 1234, -2345, 30000, -30000, 7, -7, 42];
    let pcm16_data: Vec<u8> = pcm16_samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let pcm16_file = riff(&[odd_junk.clone(), chunk(b"fmt ", &pcm_fmt(1, 2, 44_100, 16)), chunk(b"data", &pcm16_data), odd_tail.clone()]);
    // Extensible PCM16 stereo, valid_bits12 with zero low padding, 5 frames -> 2,2,1 frames at bound8.
    let raw_pcm: Vec<u32> = vec![0x0000, 0x1000, 0x7ff0, 0x8000, 0xfff0, 0x1230, 0x0000, 0xabc0, 0x8000, 0x7ff0];
    let ext_expected: Vec<i16> = raw_pcm.iter().map(|v| *v as u16 as i16).collect();
    let ext_data: Vec<u8> = raw_pcm.iter().flat_map(|v| (*v as u16).to_le_bytes()).collect();
    let ext_file = riff(&[odd_junk.clone(), chunk(b"fmt ", &ext_pcm12_fmt(2, 48_000, 16, 12)), chunk(b"data", &ext_data), odd_tail.clone()]);
    // Classic IEEE float32 mono, 5 frames -> 2,2,1 frames at bound8; finite normalized values only.
    let float_expected: Vec<i16> = vec![0, 8192, -8192, 32767, -32768];
    let float_data: Vec<u8> = [0.0f32, 0.25, -0.25, 1.0, -1.0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let float_file = riff(&[odd_junk.clone(), chunk(b"fmt ", &pcm_fmt(3, 1, 16_000, 32)), chunk(b"data", &float_data), odd_tail.clone()]);
    // Classic PCM8 unsigned mono, odd data size7 with RIFF pad -> frame chunks of4 then3 frames at bound4.
    let pcm8_raw = [0u8, 128, 255, 64, 192, 32, 224];
    let pcm8_expected: Vec<i16> = pcm8_raw.iter().map(|&b| (i16::from(b) - 128) << 8).collect();
    let pcm8_file = riff(&[odd_junk.clone(), chunk(b"fmt ", &pcm_fmt(1, 1, 8_000, 8)), chunk(b"data", &pcm8_raw), odd_tail.clone()]);
    let cases: Vec<(&str, Vec<u8>, Vec<i16>, u32, u16, usize, Vec<usize>)> = vec![
        ("classic_pcm16_stereo", pcm16_file, pcm16_samples, 44_100, 2, 8, vec![2, 2, 2, 1]),
        ("extensible_pcm16_valid12", ext_file, ext_expected, 48_000, 2, 8, vec![2, 2, 1]),
        ("classic_float32", float_file, float_expected, 16_000, 1, 8, vec![2, 2, 1]),
        ("classic_pcm8_odd_data", pcm8_file, pcm8_expected, 8_000, 1, 4, vec![4, 3]),
    ];
    let audio = ManualTransport::default();
    let router = ModelRouter::new(vec![ModelRoute::new(provider_rule("audio-local", "audio-model", &["low", "high"], None), ModelCapabilities::all(), Arc::new(audio.clone()) as Arc<dyn ModelTransport + Send + Sync>)]);
    let (host, _) = bare_host(Arc::new(router));
    let mut rig = Rig { host, now: NOW + 10_000, transport: ManualTransport::default(), device: Arc::new(RecordingDevice::default()) };
    let mut config = external_route("audio-stream", "audio-local", "audio-model", Protocol::Functions);
    config.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "listen to each streamed file chunk".to_owned(), ..Default::default() }, BlockSpec { kind: BlockKind::Audio, source: Some("program:17.filter".to_owned()), ..Default::default() }];
    let handle = rig.host.register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now).expect("audio trigger registers");
    let dir = std::env::temp_dir().join(format!("hr-phase52-audio-stream-{}", std::process::id())); let _ = fs::remove_dir_all(&dir); fs::create_dir_all(&dir).unwrap();
    let mut total_requests = 0usize; let mut total_chunks = 0usize;
    for (name, file_bytes, expected, rate, channels, bound, expected_chunk_frames) in cases {
        let path = dir.join(format!("{name}.wav")); fs::write(&path, &file_bytes).unwrap();
        let mut stream = AudioFileStream::open(&path, AudioStreamConfig::new(bound)).unwrap();
        assert_eq!((stream.sample_rate(), stream.channels()), (rate, channels), "{name} header metadata");
        assert_eq!(stream.total_frames() as usize, expected.len() / channels as usize, "{name} total frames");
        let opened_read = stream.bytes_read(); assert!(opened_read < file_bytes.len() as u64, "{name} open read only headers/fmt, not whole raw file");
        let mut emitted_frames = 0usize; let mut chunk_frames = Vec::new();
        while let Some(captured) = stream.next_chunk().unwrap_or_else(|e| panic!("{name} chunk failed: {e:?}")) {
            let count = captured.frames(); let first_sample = emitted_frames * channels as usize; let end_sample = first_sample + count * channels as usize;
            assert_eq!(captured.samples(), &expected[first_sample..end_sample], "{name} chunk {total_chunks} normalized samples/order");
            let canonical = captured.canonical_wav(); assert_eq!(canonical[20..22], [1, 0], "{name} chunk canonical PCM tag1"); assert_eq!(canonical[34..36], [16, 0], "{name} chunk canonical bits16");
            assert_eq!(decode_wav(&canonical).unwrap(), captured, "{name} chunk canonical re-decodes to itself");
            let captured_us = rig.now + 1; let generation = rig.host.scene().generation;
            assert!(rig.host.stage_captured_audio(&captured, 1, captured_us) >= 1, "{name} chunk staged via same official Host API");
            { let staged = rig.host.staged_for_mut(handle).unwrap().get(1).unwrap(); assert_eq!(staged.sample, hyperreactor_kernel::host::assembly::PreparedSample::Audio(vec![captured.data_url()])); assert_eq!((staged.generation, staged.prepared_us), (generation, captured_us)); }
            let sent = rig.now + 1_000_000;
            assert_eq!(rig.host.deliver(hyperreactor_kernel::triggers::Event::ExternalChannel { channel: "audio-stream".to_owned() }, sent), 1);
            let sink = audio.sink(total_requests); let _ = sink.send(TransportEvent::TextDelta("heard".to_owned())); let _ = sink.send(TransportEvent::Completed { usage: None });
            rig.settle_at(sent + 400_000);
            let requests = audio.requests.lock().unwrap().clone(); assert_eq!(requests.len(), total_requests + 1, "{name} one formal request per staged chunk");
            let value = serde_json::to_value(&requests[total_requests].input).unwrap(); let content = content_of(&value);
            let urls: Vec<String> = content.iter().filter(|part| part["type"] == "input_audio").filter_map(|part| part["audio_url"].as_str().map(str::to_owned)).collect();
            assert_eq!(urls, vec![captured.data_url()], "{name} request carries exactly this chunk URL");
            let wire = STANDARD.decode(urls[0].strip_prefix(AUDIO_WAV_DATA_URL_PREFIX).unwrap()).unwrap(); assert_eq!(wire, canonical);
            let decoded_back = decode_wav(&wire).unwrap(); assert_eq!(decoded_back.samples(), &expected[first_sample..end_sample], "{name} request wire decodes to this chunk only, exact expected samples");
            assert!(texts(&requests[total_requests].input).join(" | ").contains("listen to each streamed file chunk"));
            emitted_frames += count; chunk_frames.push(count); total_requests += 1; total_chunks += 1;
        }
        assert_eq!(chunk_frames, expected_chunk_frames, "{name} frame-aligned chunk sequence including fractional last chunk");
        assert_eq!(emitted_frames * channels as usize, expected.len()); assert_eq!(stream.frames_emitted() as usize, emitted_frames); assert_eq!(stream.chunks_emitted(), expected_chunk_frames.len());
        assert!(stream.next_chunk().unwrap().is_none(), "{name} clean idempotent EOF after declared frames");
        assert_eq!(stream.bytes_read(), opened_read + stream.data_bytes(), "{name} only header/fmt plus declared raw data read; unknown payload/pads never read");
        assert!(stream.bytes_read() < file_bytes.len() as u64, "{name} sparse unknown chunks/pad bytes remain unread, no whole-file load");
        let _ = fs::remove_file(&path);
    }
    assert_eq!(total_chunks, 12); assert_eq!(total_requests, 12); let _ = fs::remove_dir(&dir);
}


fn text_feed_blocks(reject: bool, with_text: bool, text: &str) -> Vec<BlockSpec> {
    let mut params = serde_json::Map::new();
    if reject {
        params.insert("on_unsupported".to_owned(), serde_json::json!("reject"));
    }
    let mut blocks = Vec::new();
    if with_text {
        blocks.push(BlockSpec {
            kind: BlockKind::Text,
            text: text.to_owned(),
            ..Default::default()
        });
    }
    blocks.push(BlockSpec {
        kind: BlockKind::Receipts,
        source: Some("receipts".to_owned()),
        params: params.clone(),
        ..Default::default()
    });
    blocks.push(BlockSpec {
        kind: BlockKind::Program,
        source: Some("program:17.emit".to_owned()),
        params: params.clone(),
        ..Default::default()
    });
    blocks.push(BlockSpec {
        kind: BlockKind::Sql,
        source: Some("sql:orders".to_owned()),
        params,
        ..Default::default()
    });
    blocks
}

fn text_feed_config(
    channel: &str,
    provider: &str,
    model: &str,
    blocks: Vec<BlockSpec>,
) -> TriggerConfig {
    let mut c = external_route(channel, provider, model, Protocol::Functions);
    c.inference.effort = Effort::High;
    c.input.blocks = blocks;
    c.input.tools.core = false;
    c.input.tools.tail = vec!["click".to_owned()];
    c
}

fn run_route_round(
    rig: &mut Rig,
    transport: &ManualTransport,
    channel: &str,
    sent: u64,
    click: bool,
) -> Value {
    let index = transport.requests.lock().unwrap().len();
    let started = rig.host.deliver(
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: channel.to_owned(),
        },
        sent,
    );
    assert_eq!(started, 1, "the round on {channel} started");
    assert!(
        transport.requests.lock().unwrap().len() > index,
        "the round on {channel} sent a request; aborts: {:?}",
        rig.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::RoundAborted)
            .map(|event| event.data)
            .collect::<Vec<_>>()
    );
    let sink = transport.sink(index);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    if click {
        let _ = sink.send(TransportEvent::FunctionArgsDone {
            call_id: format!("c-{channel}-{sent}"),
            name: "click".to_owned(),
            arguments: r#"{"x":10,"y":20}"#.to_owned(),
        });
    }
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.host.step(sent + 300_000);
    rig.settle_at(sent + 400_000);
    rig.now = rig.now.max(sent + 500_000);
    let request = transport.requests.lock().unwrap()[index].clone();
    serde_json::to_value(&request.input).unwrap()
}

fn round_texts(input: &Value) -> String {
    texts(input.as_array().expect("input array")).join(" | ")
}

#[test]
fn w5_4_text_feeds_are_text_not_images_on_a_text_only_route() {
    let legacy = ManualTransport::default();
    let text_only = ManualTransport::default();
    let router = ModelRouter::new(vec![
        ModelRoute::new(
            provider_rule("legacy", "model-legacy", &["low", "high"], None),
            ModelCapabilities::legacy(),
            Arc::new(legacy.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        ),
        ModelRoute::new(
            provider_rule("text-only", "model-text", &["low", "high"], None),
            ModelCapabilities::text_only(),
            Arc::new(text_only.clone()) as Arc<dyn ModelTransport + Send + Sync>,
        ),
    ]);
    let (host, _) = bare_host(Arc::new(router));
    let mut rig = Rig {
        host,
        now: NOW + 10_000,
        transport: ManualTransport::default(),
        device: Arc::new(RecordingDevice::default()),
    };
    // Two routes share the same recipe whose text-shaped feeds include
    // Receipts, Program and SQL. Only the capability declaration differs.
    let blocks = text_feed_blocks(false, true, "describe");
    rig.host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(text_feed_config("legacy", "legacy", "model-legacy", blocks.clone())),
            rig.now,
        )
        .expect("legacy trigger registers");
    rig.host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(text_feed_config("textonly", "text-only", "model-text", blocks.clone())),
            rig.now,
        )
        .expect("text-only trigger registers");
    let reject_handle = rig.host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(text_feed_config("reject", "text-only", "model-text", blocks.clone())),
            rig.now,
        )
        .expect("reject trigger registers");
    let only_handle = rig.host
        .register(
            3,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(text_feed_config(
                "only",
                "text-only",
                "model-text",
                text_feed_blocks(false, true, "warm"),
            )),
            rig.now,
        )
        .expect("only-text trigger registers");

    // Round 0 on every trigger executes a click so the source has a real,
    // non-empty receipt to inject in round 1.
    let mut sent = rig.now + 1_000_000;
    for (transport, channel) in [
        (&legacy, "legacy"),
        (&text_only, "textonly"),
        (&text_only, "reject"),
        (&text_only, "only"),
    ] {
        let _ = run_route_round(&mut rig, transport, channel, sent, true);
        sent = rig.now + 1_000_000;
    }

    // Legacy control and text-only route both keep the non-empty receipt.
    let legacy_input = run_route_round(&mut rig, &legacy, "legacy", sent, false);
    let legacy_texts = round_texts(&legacy_input);
    assert!(legacy_texts.contains("describe"), "{legacy_texts}");
    assert!(legacy_texts.contains("click Success reported=true"), "{legacy_texts}");
    sent = rig.now + 1_000_000;
    let text_only_input = run_route_round(&mut rig, &text_only, "textonly", sent, false);
    let text_only_texts = round_texts(&text_only_input);
    assert!(text_only_texts.contains("describe"), "{text_only_texts}");
    assert!(
        text_only_texts.contains("click Success reported=true"),
        "a text-only route must still receive its receipt text: {text_only_texts}"
    );
    assert!(
        !text_only_texts.contains("is not supported"),
        "no text feed may be reported as an unsupported image: {text_only_texts}"
    );

    // Reject policy on those text feeds must not refuse or alter the round.
    let aborts_before = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .count();
    rig.host
        .kernel_mut()
        .replace_config(
            reject_handle,
            Arc::new(text_feed_config(
                "reject",
                "text-only",
                "model-text",
                text_feed_blocks(true, true, "describe"),
            )),
            hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("reject config installs");
    sent = rig.now + 1_000_000;
    let reject_input = run_route_round(&mut rig, &text_only, "reject", sent, false);
    let reject_texts = round_texts(&reject_input);
    assert!(reject_texts.contains("describe"), "{reject_texts}");
    assert!(
        reject_texts.contains("click Success reported=true"),
        "on_unsupported=reject on a text feed must not reject it: {reject_texts}"
    );
    assert!(!reject_texts.contains("is not supported"), "{reject_texts}");
    assert_eq!(
        rig.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::RoundAborted)
            .count(),
        aborts_before,
        "reject on text feeds adds no aborted round"
    );

    // With no static text, a non-empty receipt is the only observation; the
    // text-shaped Program/SQL feeds stay text and the reject policy is inert.
    rig.host
        .kernel_mut()
        .replace_config(
            only_handle,
            Arc::new(text_feed_config(
                "only",
                "text-only",
                "model-text",
                text_feed_blocks(true, false, ""),
            )),
            hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("receipt-only config installs");
    sent = rig.now + 1_000_000;
    let only_input = run_route_round(&mut rig, &text_only, "only", sent, false);
    let only_texts = round_texts(&only_input);
    assert!(
        only_texts.contains("click Success reported=true"),
        "a non-empty receipt alone is a real observation: {only_texts}"
    );
    assert!(!only_texts.contains("is not supported"), "{only_texts}");
    assert_eq!(
        rig.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::RoundAborted)
            .count(),
        aborts_before,
        "the receipt-only round is not rejected"
    );
    rig.host.shutdown();
}

#[test]
fn w5_2_timing_uses_final_image_load_bucket_after_capture_budget() {
    use hyperreactor_kernel::contract::config::{FeedSpec, LatestWindow};
    use hyperreactor_kernel::host::assembly::{PreparedBlock, PreparedSample, capture_feed_key};
    use hyperreactor_kernel::inference::{Effort as IEffort, Protocol as IProtocol};
    use hyperreactor_kernel::timing::ImageLoad;

    let mut rig = Rig::new();
    let latest = hyperreactor_kernel::contract::config::FeedWindow {
        latest: Some(LatestWindow {
            count: 1,
            max_age_ms: 1_000,
        }),
        ..Default::default()
    };
    // Warm the 1-image (tier 1) bucket of this route with 20 TTFA samples.
    let mut warm = route_config(Protocol::Functions);
    warm.source.external = Some(ExternalSpec {
        channel: "tier-warm".to_owned(),
    });
    warm.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "tier-warm".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Timing,
            ..Default::default()
        },
    ];
    warm.capture.feeds = vec![FeedSpec {
        id: 20,
        window: latest.clone(),
        ..Default::default()
    }];
    let warm_handle = rig.host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(warm), rig.now)
        .expect("tier-warm trigger registers");
    let mut sent = rig.now + 1_000_000;
    for round in 0..20 {
        rig.now = sent;
        {
            let staged = rig.host.staged_for_mut(warm_handle).expect("live warm scope");
            staged.clear();
            staged.install(PreparedBlock {
                feed: capture_feed_key(20),
                sample: PreparedSample::Images(vec![prepared_image(
                    &format!("data:image/jpeg;base64,T1-{round}"),
                    rig.now,
                )]),
                prepared_us: rig.now,
                generation: 1,
            });
        }
        assert_eq!(
            rig.host.deliver(
                hyperreactor_kernel::triggers::Event::ExternalChannel {
                    channel: "tier-warm".to_owned(),
                },
                sent,
            ),
            1
        );
        let sink = rig.transport.sink(round);
        let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
        let _ = sink.send(TransportEvent::FunctionArgsDone {
            call_id: format!("tier-c{round}"),
            name: "click".to_owned(),
            arguments: r#"{"x":10,"y":20}"#.to_owned(),
        });
        let _ = sink.send(TransportEvent::Completed { usage: None });
        rig.host.step(sent + 300_000);
        rig.settle_at(sent + 400_000);
        sent = rig.now + 1_000_000;
    }
    let one_image = ImageLoad::new(1, 64 * 48);
    let three_images = ImageLoad::new(3, 3 * 64 * 48);
    let key_one = rig.host.latency().key(
        "deepseek-flash",
        "test-provider",
        IEffort::High,
        IProtocol::Functions,
        one_image,
    );
    let key_three = rig.host.latency().key(
        "deepseek-flash",
        "test-provider",
        IEffort::High,
        IProtocol::Functions,
        three_images,
    );
    assert_eq!(
        rig.host.latency().snapshot(&key_one).ttfa.expect("warm tier 1 TTFA").samples,
        20
    );
    assert!(
        rig.host.latency().snapshot(&key_three).ttfa.is_none(),
        "the 3-image tier is cold before the budgeted round"
    );

    // The final trigger starts with 3 prepared images (would be tier 2) but
    // the capture budget keeps only 1 (tier 1). Timing must read the tier of
    // the images the request actually carries. An external source keeps the
    // bucket comparable to the warm rounds and does not schedule a next round
    // while the test settles this one.
    let mut final_cfg = route_config(Protocol::Functions);
    final_cfg.source.external = Some(ExternalSpec {
        channel: "tier-final".to_owned(),
    });
    final_cfg.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "tier-final".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Timing,
            ..Default::default()
        },
    ];
    final_cfg.capture.feeds = vec![FeedSpec {
        id: 21,
        window: latest,
        ..Default::default()
    }];
    final_cfg.capture.budget.max_images = Some(1);
    let final_handle = rig.host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(final_cfg), rig.now)
        .expect("tier-final trigger registers");
    {
        let staged = rig.host.staged_for_mut(final_handle).expect("live final scope");
        staged.clear();
        staged.install(PreparedBlock {
            feed: capture_feed_key(21),
            sample: PreparedSample::Images(
                (0..3)
                    .map(|i| prepared_image(&format!("data:image/jpeg;base64,T3-{i}"), rig.now))
                    .collect(),
            ),
            prepared_us: rig.now,
            generation: 1,
        });
    }
    let sent = rig.now + 1_000_000;
    assert_eq!(
        rig.host.deliver(
            hyperreactor_kernel::triggers::Event::ExternalChannel {
                channel: "tier-final".to_owned(),
            },
            sent,
        ),
        1
    );
    let requests = rig.transport.requests();
    let last = requests.last().expect("tier-final request assembled");
    let timing = texts(&last.input)
        .into_iter()
        .find(|text| text.starts_with("p50/p95"))
        .unwrap_or_else(|| panic!("timing block present: {:?}", texts(&last.input)));
    assert!(
        timing.contains("TTFA=300/300ms"),
        "the hot tier-1 bucket must be used after the budget drops 3 images to 1: {timing}"
    );
    assert!(
        timing.contains("image_tier=1"),
        "the Timing scope names the final image tier: {timing}"
    );
    assert!(!timing.contains("no samples"), "{timing}");
    let assembled = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAssembled)
        .last()
        .expect("the budgeted round assembled");
    let degraded = assembled.data["degraded"].to_string();
    assert!(
        degraded.contains("capture budget"),
        "the image drop is reported: {degraded}"
    );

    // Finish the round: the latency bucket recorded is the final tier-1 key,
    // and no tier-2 bucket is ever created.
    let sink = rig.transport.sink(requests.len() - 1);
    let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
    let _ = sink.send(TransportEvent::Completed { usage: None });
    rig.host.step(sent + 300_000);
    rig.settle_at(sent + 400_000);
    assert_eq!(rig.host.latency().bucket_count(), 1);
    assert!(rig.host.latency().snapshot(&key_three).ttft.is_none());
    rig.host.shutdown();
}

#[test]
fn w4_7_staged_block_spec_max_age_rejects_stale_and_accepts_fresh_frame() {
    use hyperreactor_kernel::host::assembly::{PreparedBlock, PreparedSample, capture_feed_key};
    let mut rig = Rig::new();
    let mut config = prefix_config("w47-age", "age-check", "click", false);
    config.input.blocks[1].max_age_ms = Some(1_000);
    let handle = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now)
        .expect("age trigger registers");
    let sent = rig.now + 2_000_000;
    {
        let staged = rig.host.staged_for_mut(handle).expect("live age scope");
        staged.clear();
        staged.install(PreparedBlock {
            feed: capture_feed_key(1),
            sample: PreparedSample::Images(vec![prepared_image(
                "data:image/jpeg;base64,W47-STALE-BY-AGE",
                sent.saturating_sub(2_000_000),
            )]),
            prepared_us: sent,
            generation: 1,
        });
    }
    let (stale_input, _) = run_external_round(&mut rig, "w47-age", sent);
    assert!(
        !serde_json::to_string(&stale_input)
            .unwrap()
            .contains("W47-STALE-BY-AGE"),
        "a staged block older than BlockSpec.max_age_ms is not sent"
    );
    let sent = rig.now + 1_000_000;
    {
        let staged = rig.host.staged_for_mut(handle).expect("live age scope");
        staged.clear();
        staged.install(PreparedBlock {
            feed: capture_feed_key(1),
            sample: PreparedSample::Images(vec![prepared_image(
                "data:image/jpeg;base64,W47-FRESH-BY-AGE",
                sent,
            )]),
            prepared_us: sent,
            generation: 1,
        });
    }
    let (fresh_input, _) = run_external_round(&mut rig, "w47-age", sent);
    assert!(
        serde_json::to_string(&fresh_input)
            .unwrap()
            .contains("W47-FRESH-BY-AGE"),
        "a fresh staged block within BlockSpec.max_age_ms is sent"
    );
}

#[test]
fn w4_7_staged_capture_latest_max_age_rejects_stale_and_accepts_fresh_frame() {
    use hyperreactor_kernel::host::assembly::{PreparedBlock, PreparedSample, capture_feed_key};
    let mut rig = Rig::new();
    let config = prefix_config("w47-capage", "capture-age-check", "click", false);
    let handle = rig
        .host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now)
        .expect("capture age trigger registers");
    let sent = rig.now + 2_000_000;
    {
        let staged = rig.host.staged_for_mut(handle).expect("live capture age scope");
        staged.clear();
        staged.install(PreparedBlock {
            feed: capture_feed_key(1),
            sample: PreparedSample::Images(vec![prepared_image(
                "data:image/jpeg;base64,W47-STALE-CAPTURE",
                sent.saturating_sub(2_000_000),
            )]),
            prepared_us: sent,
            generation: 1,
        });
    }
    let (stale_input, _) = run_external_round(&mut rig, "w47-capage", sent);
    let stale_text = serde_json::to_string(&stale_input).unwrap();
    assert!(
        !stale_text.contains("W47-STALE-CAPTURE"),
        "a staged capture frame older than FeedSpec.latest.max_age_ms is not sent"
    );
    assert!(
        stale_text.contains("capture-age-check"),
        "the text block keeps the stale-capture round observable: {stale_text}"
    );
    assert!(
        stale_text.contains("[host] feed 1: no frame in the requested window"),
        "the explicit image block reports the missing capture at its position: {stale_text}"
    );
    let assembled = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAssembled)
        .last()
        .expect("the stale capture round assembled");
    let capture = assembled.data["media"]
        .as_array()
        .and_then(|reports| reports.iter().find(|report| report["feed"] == serde_json::json!(1)))
        .expect("capture feed 1 has a media report");
    assert_eq!(capture["staged"], serde_json::json!(false), "{capture}");
    assert_eq!(capture["filled"], serde_json::json!(0), "{capture}");
    assert!(capture["missing"].as_u64().is_some_and(|missing| missing >= 1), "{capture}");
    let sent = rig.now + 1_000_000;
    {
        let staged = rig.host.staged_for_mut(handle).expect("live capture age scope");
        staged.clear();
        staged.install(PreparedBlock {
            feed: capture_feed_key(1),
            sample: PreparedSample::Images(vec![prepared_image(
                "data:image/jpeg;base64,W47-FRESH-CAPTURE",
                sent,
            )]),
            prepared_us: sent,
            generation: 1,
        });
    }
    let (fresh_input, _) = run_external_round(&mut rig, "w47-capage", sent);
    assert!(
        serde_json::to_string(&fresh_input)
            .unwrap()
            .contains("W47-FRESH-CAPTURE"),
        "a fresh staged capture frame within FeedSpec.latest.max_age_ms is sent"
    );
}

#[test]
fn w4_7_staged_capture_fails_closed_for_at_range_and_preroll_windows() {
    use hyperreactor_kernel::contract::config::FeedWindow;
    use hyperreactor_kernel::host::assembly::{PreparedBlock, PreparedSample, capture_feed_key};
    let cases = [
        ("at_ms", FeedWindow { at_ms: Some(-100), ..Default::default() }),
        (
            "range_ms",
            FeedWindow { range_ms: Some([-1_000, 0]), fps: Some(10.0), ..Default::default() },
        ),
        (
            "preroll_ms",
            FeedWindow { preroll_ms: Some(500), fps: Some(10.0), ..Default::default() },
        ),
    ];
    for (label, window) in cases {
        let mut rig = Rig::new();
        let channel = format!("w47-window-{label}");
        let mut config = prefix_config(&channel, "window-check", "click", false);
        config.capture.feeds[0].window = window;
        let handle = rig
            .host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(config), rig.now)
            .expect("window trigger registers");
        let sent = rig.now + 2_000_000;
        let marker = format!("W47-WINDOW-{label}");
        {
            let staged = rig.host.staged_for_mut(handle).expect("live window scope");
            staged.clear();
            staged.install(PreparedBlock {
                feed: capture_feed_key(1),
                sample: PreparedSample::Images(vec![prepared_image(
                    &format!("data:image/jpeg;base64,{marker}"),
                    sent,
                )]),
                prepared_us: sent,
                generation: 1,
            });
        }
        let (input, _) = run_external_round(&mut rig, &channel, sent);
        let text = serde_json::to_string(&input).unwrap();
        assert!(text.contains("window-check"), "{label}: the text block keeps the request observable: {text}");
        assert!(
            text.contains("[host] feed 1: no frame in the requested window"),
            "{label}: the explicit image block reports the unstaged capture at its position: {text}"
        );
        assert!(
            !text.contains(&marker),
            "{label}: a staged capture outside latest is rejected, not sent"
        );
        let assembled = rig
            .host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::RoundAssembled)
            .last()
            .expect("the window round assembled");
        let capture = assembled.data["media"]
            .as_array()
            .and_then(|reports| reports.iter().find(|report| report["feed"] == serde_json::json!(1)))
            .expect("capture feed 1 has a media report");
        assert_eq!(capture["staged"], serde_json::json!(false), "{label}: {capture}");
        assert_eq!(capture["filled"], serde_json::json!(0), "{label}: {capture}");
        assert!(
            capture["missing"].as_u64().is_some_and(|missing| missing >= 1),
            "{label}: {capture}"
        );
        rig.host.shutdown();
    }
}
