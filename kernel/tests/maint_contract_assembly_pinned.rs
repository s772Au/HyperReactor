//! Regression for pinned-image safety in suffix degradation (PR #457 review).
//!
//! `PreparedImage.pinned` means "never dropped by the budget". When every
//! remaining real suffix block is pinned and the request still does not fit,
//! suffix degradation must stop and let assembly fail closed. It must not
//! remove a pinned block and send the remaining request.
//!
//! A window of 900 tokens holds one 1280x720 image (612 total tokens: 588
//! input + 24 reserved output) but not two (1173 total tokens). The round
//! with two pinned images must therefore abort with `OverBudget` and send
//! no model request; the single-pinned-image control still fits and sends.
use hyperreactor_kernel::{
    Rights, Ring,
    budget::ModelLimits,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, LatestWindow, Protocol,
            SourceKind, TargetKind,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput, scene},
    },
    obs::EventKind,
    security::{Mode, Policy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 1_000_000;
const ONE_IMAGE_CONTEXT: u64 = 900;

fn host_config(context: u64) -> HostConfig {
    let mut c = HostConfig::default();
    c.tools.enabled = false;
    let mut policy = Policy::default();
    for rule in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] {
        policy.set(rule, Mode::Off);
    }
    c.security.policy = policy;
    c.concurrency.slots = 8;
    c.budget.model = Some(ModelLimits {
        name: "maint-pinned-regression".to_owned(),
        context,
        max_output: 24,
        default_output: 24,
        ..Default::default()
    });
    c
}

fn trigger(channel: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    c.target.kind = TargetKind::Llm;
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look at the pinned images".to_owned(),
        ..Default::default()
    }];
    c.input.tools.core = false;
    c.input.tools.tail = Vec::new();
    c.capture.feeds = vec![FeedSpec {
        id: 0,
        window: FeedWindow {
            latest: Some(LatestWindow { count: 2, max_age_ms: 60_000 }),
            ..Default::default()
        },
        ..Default::default()
    }];
    c.limits.max_fires = Some(1);
    c.limits.expires_at_us = Some(1_000_000_000_000);
    c
}

fn deps(model: ScriptedTransport) -> HostDeps {
    let mut d = HostDeps::new(Arc::new(RecordingDevice::new(scene(
        "https://example.com/maint-pinned",
        1,
        1,
    ))));
    d.output = Arc::new(RecordingOutput::new());
    d.model = Some(Arc::new(model));
    d.clock = Arc::new(ManualClock::new(NOW));
    d
}

fn image(tag: &str, pinned: bool) -> PreparedImage {
    PreparedImage {
        url: format!("data:image/png;base64,{tag}"),
        width: 1280,
        height: 720,
        pinned,
        captured_us: NOW + 10_000,
        annotations: Vec::new(),
    }
}

/// Fire one `go` event with `images` staged in capture feed 0 under `context`,
/// step the host until the round reaches a terminal event, and return it.
fn fire(context: u64, images: Vec<PreparedImage>) -> (Host, ScriptedTransport) {
    let transport = ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::TextDelta("ok".to_owned())),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]);
    let mut host = Host::try_new(host_config(context), deps(transport.clone())).expect("host");
    let mut now = NOW + 10_000;
    for _ in 0..5000 {
        now += 1_000;
        host.step(now);
        if host.scene().observed {
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(host.scene().observed, "scene was not observed");
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger("go")), now)
        .expect("trigger");
    let generation = host.scene().generation;
    host.staged_for_mut(handle)
        .expect("live staging scope")
        .install(PreparedBlock {
            feed: capture_feed_key(0),
            sample: PreparedSample::Images(images),
            prepared_us: now,
            generation,
        });
    host.deliver(Event::ExternalChannel { channel: "go".to_owned() }, now);
    for _ in 0..20_000 {
        now += 1_000;
        host.step(now);
        let events = host.bus().snapshot(0);
        let terminal = events.iter().any(|e| {
            matches!(e.kind, EventKind::RoundAborted | EventKind::RoundFinished)
        });
        if terminal && host.rounds().is_empty() && host.llm_rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    (host, transport)
}

fn aborted_reasons(host: &Host) -> Vec<String> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::RoundAborted)
        .map(|e| e.data["reason"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn image_urls(request: &hyperreactor_kernel::transport::ModelRequest) -> Vec<String> {
    request
        .input
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "input_image")
        .filter_map(|part| part["image_url"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn two_pinned_images_in_a_one_image_window_abort_over_budget_without_sending() {
    let (host, transport) = fire(
        ONE_IMAGE_CONTEXT,
        vec![image("PINNED-OLD", true), image("PINNED-NEW", true)],
    );
    let requests = transport.requests();
    assert_eq!(
        requests.len(),
        0,
        "a pinned block is never dropped to make the request fit; nothing was sent (sent images: {:?})",
        requests.iter().map(image_urls).collect::<Vec<_>>()
    );
    let events = host.bus().snapshot(0);
    assert!(
        events.iter().all(|e| e.kind != EventKind::RoundAssembled),
        "the over-budget round was never assembled: {events:?}"
    );
    let reasons = aborted_reasons(&host);
    assert_eq!(reasons.len(), 1, "exactly one round aborted: {reasons:?}");
    assert!(
        reasons[0].contains("OverBudget"),
        "the round fails closed with OverBudget, not by dropping a pinned image: {}",
        reasons[0]
    );
    assert!(
        host.rounds().is_empty() && host.llm_rounds().is_empty(),
        "the aborted round is fully settled, no retry loops"
    );
}

#[test]
fn one_pinned_image_in_the_same_window_is_still_sent() {
    let (host, transport) = fire(ONE_IMAGE_CONTEXT, vec![image("PINNED-ONLY", true)]);
    let requests = transport.requests();
    let reasons = aborted_reasons(&host);
    assert_eq!(requests.len(), 1, "one 1280x720 image fits 900 tokens: aborts={reasons:?}");
    assert_eq!(
        image_urls(&requests[0]),
        vec!["data:image/png;base64,PINNED-ONLY".to_owned()],
        "the single pinned image is sent unchanged"
    );
    assert!(reasons.is_empty(), "the control round does not abort: {reasons:?}");
    let assembled: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::RoundAssembled)
        .map(|e| e.data)
        .collect();
    assert_eq!(assembled.len(), 1, "the control round assembled once");
    let total = assembled[0]["total_tokens"].as_u64().expect("total_tokens");
    assert!(
        total <= ONE_IMAGE_CONTEXT,
        "the control confirms this window fits one image: total_tokens={total} <= {ONE_IMAGE_CONTEXT}"
    );
    assert_eq!(total, 612, "the calibrated single-image total; two images total 1173");
}