//! Directed prepared-block offers: one model subscription, exact scope,
//! explicit admission and subscription-version staging.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            BlockKind, BlockSpec, Budget, Context, Effort, ExternalSpec, Inference, Input,
            KERNEL_PROGRAM_ID, Lifecycle, Limits, ProgramRef, Protocol, RenewMode, RpmClass,
            Schedule, SourceConfig, SourceKind, TargetConfig, TargetKind, ToolSearch, Tools,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        assembly::{PreparedBlock, PreparedSample},
        config::{AdmissionConfig, ConcurrencyConfig, HostConfig, SecurityConfig},
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind, ObsEvent},
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport, TransportEvent,
    },
    triggers::Event,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
/// The audio block sits at position 1 after the leading text block.
const FEED: u32 = 1;

fn audio_model_config(channel: &str, max_fires: u32) -> TriggerConfig {
    TriggerConfig {
        source: SourceConfig {
            kind: SourceKind::External,
            external: Some(ExternalSpec {
                channel: channel.to_owned(),
            }),
            ..Default::default()
        },
        target: TargetConfig {
            kind: TargetKind::Llm,
            ..Default::default()
        },
        inference: Inference {
            model: Some("scripted-audio".to_owned()),
            provider: Some("offline-audio".to_owned()),
            effort: Effort::Low,
            protocol: Protocol::Functions,
            tool_search: ToolSearch::Off,
            ..Default::default()
        },
        context: Context {
            follow: false,
            ..Default::default()
        },
        input: Input {
            blocks: vec![
                BlockSpec {
                    kind: BlockKind::Text,
                    text: "process this prepared audio block".to_owned(),
                    ..Default::default()
                },
                BlockSpec {
                    kind: BlockKind::Audio,
                    source: Some("program:18446744073709551615.capture".to_owned()),
                    ..Default::default()
                },
            ],
            tools: Tools {
                core: true,
                tail: vec!["click".to_owned()],
            },
        },
        limits: Limits {
            max_fires: Some(max_fires),
            expires_at_us: Some(u64::MAX / 2),
            ..Default::default()
        },
        lifecycle: Lifecycle {
            renew_mode: RenewMode::Auto,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn program_config(channel: &str, max_fires: u32) -> TriggerConfig {
    TriggerConfig {
        source: SourceConfig {
            kind: SourceKind::External,
            external: Some(ExternalSpec {
                channel: channel.to_owned(),
            }),
            ..Default::default()
        },
        target: TargetConfig {
            kind: TargetKind::Program,
            program: Some(ProgramRef {
                id: KERNEL_PROGRAM_ID,
                version: None,
                function: "capture".to_owned(),
            }),
            policy: hyperreactor_kernel::contract::config::Policy::Ordered,
            ..Default::default()
        },
        schedule: Schedule {
            max_inflight: Some(1),
            ..Default::default()
        },
        limits: Limits {
            max_fires: Some(max_fires),
            expires_at_us: Some(u64::MAX / 2),
            budget: Budget {
                rpm_class: RpmClass::Shared,
                ..Default::default()
            },
        },
        lifecycle: Lifecycle {
            renew_mode: RenewMode::Auto,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn audio_block(feed: u32, generation: u64, prepared_us: u64, url: &str) -> PreparedBlock {
    PreparedBlock {
        feed,
        sample: PreparedSample::Audio(vec![url.to_owned()]),
        prepared_us,
        generation,
    }
}

#[derive(Clone)]
struct CapturingTransport {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    answer: &'static str,
}

impl CapturingTransport {
    fn new() -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            answer: "direct-answer",
        }
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelTransport for CapturingTransport {
    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities::all())
    }

    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        let _ = sink.send(TransportEvent::TextDelta(self.answer.to_owned()));
        let _ = sink.send(TransportEvent::Completed { usage: None });
        cancel.acknowledge();
    }
}

/// Keeps every stream open until the test sends completion events.
#[derive(Clone, Default)]
struct GatedTransport {
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    sinks: Arc<Mutex<Vec<EventSink>>>,
}

impl GatedTransport {
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn sink(&self, index: usize) -> EventSink {
        self.sinks.lock().unwrap()[index].clone()
    }

    fn sink_count(&self) -> usize {
        self.sinks.lock().unwrap().len()
    }
}

impl ModelTransport for GatedTransport {
    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities::all())
    }

    fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        self.sinks.lock().unwrap().push(sink);
    }
}

fn host_with_config(
    model: Option<Arc<dyn ModelTransport + Send + Sync>>,
    config: HostConfig,
) -> Host {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    Host::new(
        config,
        HostDeps {
            device,
            output,
            model,
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    )
}

fn host_with(model: Option<Arc<dyn ModelTransport + Send + Sync>>) -> Host {
    host_with_config(
        model,
        HostConfig {
            security: SecurityConfig {
                policy: open_policy(),
            },
            ..Default::default()
        },
    )
}

fn observe(host: &mut Host, now: &mut u64) {
    for _ in 0..4_000 {
        host.step(*now);
        *now += 1_000;
        if host.scene().observed {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    panic!("the host observed the scene");
}

fn settle(host: &mut Host, now: &mut u64) {
    for _ in 0..4_000 {
        host.step(*now);
        *now += 1_000;
        if host.rounds().is_empty() && host.llm_rounds().is_empty() {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    panic!("the round did not end");
}

fn register(host: &mut Host, slot: usize, config: TriggerConfig, now: u64) -> Handle {
    host.register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), now)
        .expect("the trigger registers")
}

fn events(host: &Host, kind: &EventKind) -> Vec<ObsEvent> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| &event.kind == kind)
        .collect()
}

fn audio_urls(request: &ModelRequest) -> Vec<String> {
    fn collect(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                if map.get("type").and_then(serde_json::Value::as_str) == Some("input_audio")
                    && let Some(url) = map.get("audio_url").and_then(serde_json::Value::as_str)
                {
                    out.push(url.to_owned());
                }
                for child in map.values() {
                    collect(child, out);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    collect(&serde_json::Value::Array(request.input.clone()), &mut out);
    out
}

fn mentions(request: &ModelRequest, needle: &str) -> bool {
    serde_json::Value::Array(request.input.clone())
        .to_string()
        .contains(needle)
}

#[test]
fn prepared_offer_delivers_only_to_the_named_subscription() {
    let transport = Arc::new(CapturingTransport::new());
    let mut host = host_with(Some(transport.clone()));
    let mut now = NOW;
    observe(&mut host, &mut now);

    let target = register(&mut host, 0, audio_model_config("speech", 20), now);
    let peer = register(&mut host, 1, audio_model_config("speech", 20), now);
    let wildcard = register(&mut host, 2, audio_model_config("*", 20), now);
    assert_eq!(host.kernel().config_version(target), Some(1));
    assert_eq!(host.kernel().config_version(peer), Some(1));
    assert_eq!(host.kernel().config_version(wildcard), Some(1));

    let url = "data:audio/wav;base64,DIRECT-TARGET";
    let block = audio_block(FEED, host.scene().generation, now, url);
    let receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", block.clone(), now)
        .expect("the admitted direct offer starts one round");
    assert_eq!(receipt.source, target);
    settle(&mut host, &mut now);
    assert_eq!(
        receipt.result.try_recv(),
        Ok(Ok("direct-answer".to_owned()))
    );

    let requests = transport.requests();
    assert_eq!(
        requests.len(),
        1,
        "only the named target is offered the prepared block"
    );
    assert_eq!(audio_urls(&requests[0]), vec![url]);
    assert_eq!(host.staged_for_mut(target).unwrap().get(FEED), Some(&block));
    assert!(host.staged_for_mut(peer).unwrap().get(FEED).is_none());
    assert!(host.staged_for_mut(wildcard).unwrap().get(FEED).is_none());
    assert_eq!(host.llm_rounds().len(), 0);
    assert_eq!(host.rounds().len(), 0);
    assert!(events(&host, &EventKind::AdmissionDenied).is_empty());
    assert!(events(&host, &EventKind::AdmissionWait).is_empty());
    let started = events(&host, &EventKind::RoundStarted);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].trigger, Some(target));
}

#[test]
fn prepared_offer_checks_version_scene_channel_and_capture_time_before_install() {
    let transport = Arc::new(CapturingTransport::new());
    let mut host = host_with(Some(transport.clone()));
    let mut now = NOW;
    observe(&mut host, &mut now);
    let target = register(&mut host, 0, audio_model_config("speech", 20), now);
    let generation = host.scene().generation;

    let block = audio_block(FEED, generation, now, "data:audio/wav;base64,DIRECT-VALID");
    for version in [0u64, 2] {
        assert!(
            host.try_deliver_prepared_model_text(target, version, "speech", block.clone(), now)
                .is_none(),
            "version {version} is not the live configuration version"
        );
    }
    let future_capture = audio_block(
        FEED,
        generation,
        now + 1,
        "data:audio/wav;base64,DIRECT-FUTURE",
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", future_capture, now)
            .is_none(),
        "a block prepared after the offer instant is refused"
    );
    let other_scene = audio_block(
        FEED,
        generation + 1,
        now,
        "data:audio/wav;base64,DIRECT-SCENE",
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", other_scene, now)
            .is_none(),
        "a block from another scene generation is refused"
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "other", block.clone(), now)
            .is_none(),
        "a channel the target does not subscribe to is refused"
    );

    assert_eq!(
        transport.count(),
        0,
        "no refused scope starts a model request"
    );
    assert!(host.llm_rounds().is_empty());
    assert!(host.rounds().is_empty());
    assert!(
        host.staged_for_mut(target).unwrap().get(FEED).is_none(),
        "no refused offer installs its block"
    );
    assert!(events(&host, &EventKind::AdmissionDenied).is_empty());
    assert!(events(&host, &EventKind::AdmissionWait).is_empty());
    assert!(!host.kernel().has_pending_event(target));

    let receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", block.clone(), now)
        .expect("the exact live scope is admitted");
    assert_eq!(receipt.source, target);
    settle(&mut host, &mut now);
    assert_eq!(
        receipt.result.try_recv(),
        Ok(Ok("direct-answer".to_owned()))
    );
    assert_eq!(transport.count(), 1);
    assert_eq!(
        audio_urls(&transport.requests()[0]),
        vec!["data:audio/wav;base64,DIRECT-VALID"]
    );
    assert_eq!(host.staged_for_mut(target).unwrap().get(FEED), Some(&block));
}

#[test]
fn prepared_offer_refuses_program_targets_without_a_model_and_after_estop() {
    // A program target is not an external model subscription.
    let transport = Arc::new(CapturingTransport::new());
    let mut host = host_with(Some(transport.clone()));
    let mut now = NOW;
    observe(&mut host, &mut now);
    let program = register(&mut host, 0, program_config("speech", 10), now);
    let block = audio_block(
        FEED,
        host.scene().generation,
        now,
        "data:audio/wav;base64,DIRECT-PROGRAM",
    );
    assert!(
        host.try_deliver_prepared_model_text(program, 1, "speech", block, now)
            .is_none()
    );
    assert_eq!(transport.count(), 0);
    assert!(host.rounds().is_empty());
    assert!(host.llm_rounds().is_empty());
    assert!(host.staged_for_mut(program).unwrap().get(FEED).is_none());
    assert!(events(&host, &EventKind::RoundStarted).is_empty());

    // A host without a model transport never starts a model round.
    let mut host = host_with(None);
    let mut now = NOW;
    observe(&mut host, &mut now);
    let target = register(&mut host, 0, audio_model_config("speech", 10), now);
    let block = audio_block(
        FEED,
        host.scene().generation,
        now,
        "data:audio/wav;base64,DIRECT-NO-MODEL",
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", block, now)
            .is_none()
    );
    assert_eq!(host.model_counters(), (0, 0));
    assert!(host.rounds().is_empty());
    assert!(host.llm_rounds().is_empty());
    assert!(host.staged_for_mut(target).unwrap().get(FEED).is_none());

    // Emergency stop refuses every offer before any staging or request.
    let transport = Arc::new(CapturingTransport::new());
    let mut host = host_with(Some(transport.clone()));
    let mut now = NOW;
    observe(&mut host, &mut now);
    let target = register(&mut host, 0, audio_model_config("speech", 10), now);
    let block = audio_block(
        FEED,
        host.scene().generation,
        now,
        "data:audio/wav;base64,DIRECT-ESTOP",
    );
    host.estop("direct prepared offer test");
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", block, now)
            .is_none()
    );
    assert_eq!(transport.count(), 0);
    assert!(host.rounds().is_empty());
    assert!(host.llm_rounds().is_empty());
    assert!(
        host.staged_for_mut(target)
            .is_none_or(|inputs| inputs.get(FEED).is_none())
    );
    assert!(events(&host, &EventKind::RoundStarted).is_empty());
    assert!(!events(&host, &EventKind::Estop).is_empty());
}

#[test]
fn prepared_offer_admission_refusal_is_reported_and_not_installed() {
    let transport = Arc::new(CapturingTransport::new());
    let config = HostConfig {
        concurrency: ConcurrencyConfig {
            admission: Some(AdmissionConfig {
                base_rpm: 1,
                hard_rpm: 1,
                voice_rpm: 0,
                concurrency: 2,
                voice_slots: 0,
            }),
            ..Default::default()
        },
        security: SecurityConfig {
            policy: open_policy(),
        },
        ..Default::default()
    };
    let mut host = host_with_config(Some(transport.clone()), config);
    let mut now = NOW;
    observe(&mut host, &mut now);
    let target = register(&mut host, 0, audio_model_config("speech", 20), now);
    let generation = host.scene().generation;

    let admitted_url = "data:audio/wav;base64,DIRECT-ADMITTED";
    let first = audio_block(FEED, generation, now, admitted_url);
    let receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", first.clone(), now)
        .expect("the first direct offer uses the one shared RPM");
    settle(&mut host, &mut now);
    assert_eq!(
        receipt.result.try_recv(),
        Ok(Ok("direct-answer".to_owned()))
    );
    assert_eq!(transport.count(), 1);

    let refused = audio_block(
        FEED,
        generation,
        now,
        "data:audio/wav;base64,DIRECT-REFUSED",
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", refused, now)
            .is_none()
    );
    assert_eq!(transport.count(), 1, "the refused offer sends no request");
    assert_eq!(
        host.staged_for_mut(target).unwrap().get(FEED),
        Some(&first),
        "a refused offer leaves the previous staged block untouched"
    );
    let denied = events(&host, &EventKind::AdmissionDenied);
    assert_eq!(denied.len(), 1, "{denied:?}");
    assert_eq!(denied[0].trigger, Some(target));
    assert_eq!(denied[0].data["reason"], json!("per-minute quota spent"));
    assert_eq!(denied[0].data["wait"], json!(false));
    assert!(events(&host, &EventKind::AdmissionWait).is_empty());
    assert!(
        !host.kernel().has_pending_event(target),
        "a refused direct offer is not retained for later dispatch"
    );
    for _ in 0..20 {
        host.step(now);
        now += 1_000;
    }
    assert_eq!(
        transport.count(),
        1,
        "stepping does not replay a refused direct offer"
    );
    assert!(host.rounds().is_empty());
    assert!(host.llm_rounds().is_empty());

    let later = now + 61_000_000;
    let retry = audio_block(
        FEED,
        generation,
        later,
        "data:audio/wav;base64,DIRECT-RETRY",
    );
    let receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", retry.clone(), later)
        .expect("a fresh offer is admitted once the quota refunds");
    now = later;
    settle(&mut host, &mut now);
    assert_eq!(
        receipt.result.try_recv(),
        Ok(Ok("direct-answer".to_owned()))
    );
    assert_eq!(transport.count(), 2);
    assert_eq!(
        audio_urls(&transport.requests()[1]),
        vec!["data:audio/wav;base64,DIRECT-RETRY"]
    );
    assert_eq!(host.staged_for_mut(target).unwrap().get(FEED), Some(&retry));
}

#[test]
fn prepared_offer_does_not_retain_a_capped_offer_for_later_dispatch() {
    let transport = Arc::new(GatedTransport::default());
    let mut host = host_with(Some(transport.clone()));
    let mut now = NOW;
    observe(&mut host, &mut now);
    let target = register(&mut host, 0, audio_model_config("speech", 20), now);
    let generation = host.scene().generation;

    let first_url = "data:audio/wav;base64,DIRECT-FIRST";
    let first = audio_block(FEED, generation, now, first_url);
    let first_receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", first.clone(), now)
        .expect("the first offer starts one round");
    assert_eq!(transport.count(), 1);
    assert_eq!(transport.sink_count(), 1);
    assert_eq!(host.llm_rounds().len(), 1);

    let second_at = now + 1_000;
    let second = audio_block(
        FEED,
        generation,
        second_at,
        "data:audio/wav;base64,DIRECT-SECOND",
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", second, second_at)
            .is_none()
    );
    assert_eq!(
        transport.count(),
        1,
        "a capped offer starts no second request"
    );
    assert!(
        !host.kernel().has_pending_event(target),
        "a capped direct offer is not retained"
    );
    assert_eq!(
        host.staged_for_mut(target).unwrap().get(FEED),
        Some(&first),
        "only the admitted offer installs its block"
    );
    assert!(events(&host, &EventKind::AdmissionDenied).is_empty());
    assert!(events(&host, &EventKind::AdmissionWait).is_empty());

    let sink = transport.sink(0);
    assert!(sink.send(TransportEvent::TextDelta("first-answer".to_owned())));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    now = second_at + 1_000;
    settle(&mut host, &mut now);
    assert_eq!(
        first_receipt.result.try_recv(),
        Ok(Ok("first-answer".to_owned()))
    );
    for _ in 0..20 {
        host.step(now);
        now += 1_000;
    }
    assert_eq!(
        transport.count(),
        1,
        "completing the first round does not replay the capped offer"
    );
    assert!(host.rounds().is_empty());
    assert!(host.llm_rounds().is_empty());

    let third_url = "data:audio/wav;base64,DIRECT-THIRD";
    let third = audio_block(FEED, generation, now, third_url);
    let third_receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", third.clone(), now)
        .expect("a fresh offer after the round ends is admitted");
    assert_eq!(transport.count(), 2);
    assert_eq!(audio_urls(&transport.requests()[1]), vec![third_url]);
    let sink = transport.sink(1);
    assert!(sink.send(TransportEvent::TextDelta("second-answer".to_owned())));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    settle(&mut host, &mut now);
    assert_eq!(
        third_receipt.result.try_recv(),
        Ok(Ok("second-answer".to_owned()))
    );
    assert_eq!(host.staged_for_mut(target).unwrap().get(FEED), Some(&third));
}

#[test]
fn prepared_offer_staging_stays_with_the_subscription_version_and_is_reused() {
    let transport = Arc::new(CapturingTransport::new());
    let mut host = host_with(Some(transport.clone()));
    let mut now = NOW;
    observe(&mut host, &mut now);
    let target = register(&mut host, 0, audio_model_config("speech", 20), now);
    let generation = host.scene().generation;

    let first_url = "data:audio/wav;base64,DIRECT-V1";
    let first = audio_block(FEED, generation, now, first_url);
    let receipt = host
        .try_deliver_prepared_model_text(target, 1, "speech", first.clone(), now)
        .expect("the version 1 offer is admitted");
    settle(&mut host, &mut now);
    assert_eq!(
        receipt.result.try_recv(),
        Ok(Ok("direct-answer".to_owned()))
    );
    assert_eq!(host.staged_for_mut(target).unwrap().get(FEED), Some(&first));

    let delivered = host.deliver(
        Event::ExternalChannel {
            channel: "speech".to_owned(),
        },
        now,
    );
    assert_eq!(
        delivered, 1,
        "the same subscription version reuses its staged block on a later round"
    );
    settle(&mut host, &mut now);
    assert_eq!(transport.count(), 2);
    assert_eq!(audio_urls(&transport.requests()[1]), vec![first_url]);
    assert_eq!(
        host.staged_for_mut(target).unwrap().get(FEED),
        Some(&first),
        "the staged block remains bound to its subscription version"
    );

    let edit_at = now + 1_000;
    let current = host
        .kernel()
        .config(target)
        .expect("live target config")
        .clone();
    let mut next = (*current).clone();
    next.input.blocks[0].text = "prepared-offer-v2-text".to_owned();
    host.kernel_mut()
        .replace_config(
            target,
            Arc::new(next),
            ConfigVersion::new(2).unwrap(),
            edit_at,
        )
        .expect("the text edit installs version 2");
    assert_eq!(host.kernel().config_version(target), Some(2));
    assert!(
        host.staged_for_mut(target).unwrap().get(FEED).is_none(),
        "version 2 does not inherit version 1 staging"
    );

    let old = audio_block(
        FEED,
        generation,
        edit_at,
        "data:audio/wav;base64,DIRECT-OLD",
    );
    assert!(
        host.try_deliver_prepared_model_text(target, 1, "speech", old, edit_at)
            .is_none(),
        "a block collected at version 1 cannot be offered after the edit"
    );
    assert_eq!(transport.count(), 2);

    let second_url = "data:audio/wav;base64,DIRECT-V2";
    let second = audio_block(FEED, generation, edit_at, second_url);
    let receipt = host
        .try_deliver_prepared_model_text(target, 2, "speech", second.clone(), edit_at)
        .expect("the version 2 offer is admitted");
    now = edit_at;
    settle(&mut host, &mut now);
    assert_eq!(
        receipt.result.try_recv(),
        Ok(Ok("direct-answer".to_owned()))
    );
    assert_eq!(transport.count(), 3);
    let request = &transport.requests()[2];
    assert_eq!(audio_urls(request), vec![second_url]);
    assert!(mentions(request, "prepared-offer-v2-text"));
    assert!(!mentions(request, "DIRECT-V1"));
    assert_eq!(
        host.staged_for_mut(target).unwrap().get(FEED),
        Some(&second)
    );
}
