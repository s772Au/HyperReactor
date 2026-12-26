//! Independent regression: an LLM effect accepted into the kernel queue but
//! never dispatched must still get its one per-effect terminal when its round
//! ends through cancellation, estop, transport failure or payload overload.
//!
//! Public Host/Kernel/device/testing APIs only. The target round's click is
//! queued behind another round's held click, so the target call is `Waiting`
//! in the kernel and the device bridge has never seen it. These scenarios do
//! not depend on the acceptance suite's harness or fixtures.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, Device, Ticket},
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind,
            TargetKind,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        llm,
        payload_budget::HostAcceptedPayloadBudget,
        round::RoundId,
        testing::{ActScript, RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind, ObsEvent},
    security::{Mode, Policy, Rule},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const NOW: u64 = 10_000_000;
const MS: u64 = 1_000;
const WAIT: Duration = Duration::from_secs(10);

fn open_policy() -> Policy {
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

fn click_model_config(channel: &str, text: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: text.to_owned(),
        ..BlockSpec::default()
    }];
    config.input.tools.tail = vec!["click".to_owned()];
    config.output.actions = vec!["click".to_owned()];
    config.schedule.max_inflight = Some(1);
    config.context.follow = false;
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(u64::MAX / 4);
    config.limits.budget.rpm_class = RpmClass::Shared;
    config.validity.max_age_ms = Some(60_000);
    config.validity.skip_after_newer_success = false;
    config
}

#[derive(Clone, Default)]
struct ManualTransport {
    streams: Arc<Mutex<Vec<(ModelRequest, EventSink, CancelToken)>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.streams.lock().unwrap().push((request, sink, cancel));
    }
}

impl ManualTransport {
    fn find(&self, marker: &str) -> Option<usize> {
        self.streams
            .lock()
            .unwrap()
            .iter()
            .position(|(request, _, _)| {
                serde_json::to_string(&request.input)
                    .unwrap_or_default()
                    .contains(marker)
            })
    }

    fn send(&self, index: usize, event: TransportEvent) -> bool {
        let sink = self.streams.lock().unwrap()[index].1.clone();
        sink.send(event)
    }

    fn cancelled(&self, index: usize) -> bool {
        self.streams.lock().unwrap()[index].2.is_cancelled()
    }
}

struct World {
    host: Host,
    device: Arc<RecordingDevice>,
    output: Arc<RecordingOutput>,
    transport: ManualTransport,
    clock: Arc<ManualClock>,
}

impl World {
    fn new(
        device: Arc<RecordingDevice>,
        output: Arc<RecordingOutput>,
        transport: ManualTransport,
    ) -> Self {
        let clock = Arc::new(ManualClock::new(NOW));
        let mut config = HostConfig::default();
        config.security.policy = open_policy();
        config.tools.enabled = true;
        config.concurrency.slots = 16;
        config.observability.bus_capacity = 200_000;
        let device_dyn: Arc<dyn Device> = device.clone();
        let mut deps = HostDeps::new(device_dyn);
        deps.output = output.clone();
        deps.model = Some(Arc::new(transport.clone()));
        deps.clock = clock.clone();
        deps.bus = EventBus::new(200_000);
        let host = Host::new(config, deps);
        Self {
            host,
            device,
            output,
            transport,
            clock,
        }
    }

    fn pump(&mut self, what: &str, mut pred: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            if pred(self) {
                return;
            }
            if Instant::now() >= deadline {
                panic!(
                    "{what} did not occur within {WAIT:?}; events={:?}",
                    self.events()
                        .iter()
                        .map(|event| (
                            event.seq,
                            event.kind.as_str(),
                            event.trigger.map(|handle| handle.slot()),
                            event.round,
                            event.data.clone(),
                        ))
                        .collect::<Vec<_>>()
                );
            }
            let now = self.clock.advance(10 * MS);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn tick(&mut self, steps: usize) {
        for _ in 0..steps {
            let now = self.clock.advance(10 * MS);
            self.host.step(now);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn events(&self) -> Vec<ObsEvent> {
        self.host.bus().snapshot(0)
    }

    fn of(&self, kind: &EventKind) -> Vec<ObsEvent> {
        self.events()
            .into_iter()
            .filter(|event| &event.kind == kind)
            .collect()
    }

    fn round_events(&self, kind: &EventKind, round: u64) -> Vec<ObsEvent> {
        self.of(kind)
            .into_iter()
            .filter(|event| event.round == Some(round))
            .collect()
    }

    fn latest_round(&self, handle: Handle) -> Option<u64> {
        self.events()
            .into_iter()
            .rev()
            .find(|event| event.kind == EventKind::RoundStarted && event.trigger == Some(handle))
            .and_then(|event| event.round)
    }

    fn deliver(&mut self, channel: &str) -> usize {
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.clock.now(),
        )
    }

    fn assert_no_drops(&self) {
        assert_eq!(
            self.host.bus().stats().dropped,
            0,
            "the audit bus retains every event"
        );
    }
}

fn call_event(call_id: &str, arguments: serde_json::Value) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: "click".to_owned(),
        arguments: arguments.to_string(),
    }
}

fn completed() -> TransportEvent {
    TransportEvent::Completed { usage: None }
}

struct Blocked {
    blocker_round: u64,
    blocker_stream: usize,
    held_ticket: Ticket,
    target_round: u64,
    target_stream: usize,
    target_id: RoundId,
}

/// A held click from an unrelated round owns the HID resource. The target
/// round's click is then queued by the kernel but never reaches the bridge.
fn blocked_fixture(w: &mut World, blocker_text: &str, target_text: &str) -> Blocked {
    w.pump("scene observed", |w| w.host.scene().observed);
    let blocker = w
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(click_model_config("cancel-ledger-blocker", blocker_text)),
            w.clock.now(),
        )
        .unwrap();
    let target = w
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(click_model_config("cancel-ledger-target", target_text)),
            w.clock.now(),
        )
        .unwrap();
    w.device.hold_acts(true);
    assert!(
        w.deliver("cancel-ledger-blocker") >= 1,
        "blocker round is due"
    );
    w.pump("blocker request", |w| {
        w.transport.find(blocker_text).is_some()
    });
    let blocker_stream = w.transport.find(blocker_text).expect("blocker stream");
    let blocker_round = w.latest_round(blocker).expect("blocker round id");
    assert!(w.transport.send(
        blocker_stream,
        call_event("cancel-ledger-blocker-click", json!({"x": 11, "y": 12})),
    ));
    w.pump("blocker click dispatched and held", |w| {
        w.round_events(&EventKind::EffectDispatched, blocker_round)
            .len()
            == 1
            && w.device.held_tickets().len() == 1
    });
    let held_ticket = w.device.held_tickets()[0];
    assert_eq!(
        w.round_events(&EventKind::EffectApplied, blocker_round)
            .len(),
        0,
        "the held blocker has not applied yet"
    );

    assert!(
        w.deliver("cancel-ledger-target") >= 1,
        "target round is due"
    );
    w.pump("target request", |w| {
        w.transport.find(target_text).is_some()
    });
    let target_stream = w.transport.find(target_text).expect("target stream");
    let target_round = w.latest_round(target).expect("target round id");
    let target_id = w
        .host
        .llm_rounds()
        .iter()
        .find(|round| round.id.get() == target_round)
        .map(|round| round.id)
        .expect("the target round is live");
    Blocked {
        blocker_round,
        blocker_stream,
        held_ticket,
        target_round,
        target_stream,
        target_id,
    }
}

/// The target effect is queued once, was never dispatched, and after the
/// abort has exactly one rejected terminal before `round.aborted`. Its ledger
/// snapshot must count the rejection and leave no queued effect unsettled.
fn assert_waiting_effect_rejected_once(w: &World, f: &Blocked) {
    let queued = w.round_events(&EventKind::EffectQueued, f.target_round);
    assert_eq!(
        queued.len(),
        1,
        "target queued exactly one effect: {queued:?}"
    );
    assert_eq!(queued[0].data["effect_id"], json!(1));
    assert_eq!(queued[0].data["op"], json!("click"));
    let rejected = w.round_events(&EventKind::EffectRejected, f.target_round);
    assert_eq!(
        rejected.len(),
        1,
        "queued undispatched target has exactly one rejected terminal: {rejected:?}; round events={:?}",
        w.events()
            .iter()
            .filter(|event| event.round == Some(f.target_round))
            .collect::<Vec<_>>()
    );
    assert_eq!(rejected[0].round, Some(f.target_round));
    assert_eq!(rejected[0].data["effect_id"], json!(1));
    assert_eq!(rejected[0].data["op"], json!("click"));
    let reason = rejected[0].data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("cancelled before dispatch"),
        "the terminal reason states the actual pre-dispatch cancellation: {}",
        rejected[0].data
    );
    assert!(
        rejected[0].data.get("ticket").is_none(),
        "an undispatched rejection has no device ticket: {}",
        rejected[0].data
    );
    assert!(
        w.round_events(&EventKind::EffectDispatched, f.target_round)
            .is_empty(),
        "the target effect was never dispatched"
    );
    assert!(
        w.round_events(&EventKind::EffectApplied, f.target_round)
            .is_empty(),
        "a cancelled pre-dispatch effect is never applied"
    );
    assert!(
        w.round_events(&EventKind::EffectUncertain, f.target_round)
            .is_empty(),
        "a never-dispatched effect is not uncertain"
    );
    let aborted = w.round_events(&EventKind::RoundAborted, f.target_round);
    assert_eq!(
        aborted.len(),
        1,
        "target has exactly one round.aborted: {aborted:?}"
    );
    assert!(
        aborted[0].data.get("effects").is_none(),
        "round.aborted keeps its existing shape and only adds the ledger: {}",
        aborted[0].data
    );
    assert_eq!(
        aborted[0].data["effect_ledger"],
        json!({"queued": 1, "dispatched": 0, "applied": 0, "rejected": 1, "uncertain": 0}),
        "round.aborted ledger accounts for the rejected queued effect: {}",
        aborted[0].data
    );
    assert!(
        rejected[0].seq < aborted[0].seq,
        "the per-effect terminal precedes the round's ledger snapshot"
    );
    let ledger = &aborted[0].data["effect_ledger"];
    let terminals = ledger["applied"].as_u64().unwrap()
        + ledger["rejected"].as_u64().unwrap()
        + ledger["uncertain"].as_u64().unwrap();
    assert_eq!(
        ledger["queued"].as_u64().unwrap(),
        terminals,
        "every queued target effect is settled in the ledger"
    );
    assert_eq!(ledger["dispatched"].as_u64().unwrap(), 0);
}

fn finish_blocker(w: &mut World, f: &Blocked) {
    assert!(w.transport.send(f.blocker_stream, completed()));
    assert!(
        w.device.answer_held(f.held_ticket, ActScript::applied()),
        "the unrelated held click is still held by the recording device"
    );
    w.pump("unrelated blocker applied and committed", |w| {
        w.host.llm_rounds().is_empty() && w.host.rounds().is_empty()
    });
    let applied = w.round_events(&EventKind::EffectApplied, f.blocker_round);
    assert_eq!(
        applied.len(),
        1,
        "the unrelated blocker applies its own click once: {applied:?}"
    );
    assert_eq!(applied[0].data["effect_id"], json!(1));
}

#[test]
fn cancel_round_settles_queued_undispatched_effect_once() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ManualTransport::default();
    let mut w = World::new(device.clone(), output, transport.clone());
    let f = blocked_fixture(&mut w, "CANCEL-LEDGER BLOCKER", "CANCEL-LEDGER TARGET");
    assert!(w.transport.send(
        f.target_stream,
        call_event("cancel-ledger-target-click", json!({"x": 31, "y": 14})),
    ));
    w.pump("target click queued behind the held HID", |w| {
        w.round_events(&EventKind::EffectQueued, f.target_round)
            .iter()
            .any(|event| event.data["op"] == json!("click"))
            && w.round_events(&EventKind::EffectDispatched, f.target_round)
                .is_empty()
    });
    assert_eq!(
        w.device.acts().len(),
        1,
        "only the unrelated blocker reached the device"
    );

    let now = w.clock.now();
    llm::cancel_round(&mut w.host, f.target_id, "cancel-ledger-explicit", now);
    assert!(
        w.transport.cancelled(f.target_stream),
        "cancel_round cancels the target transport token"
    );
    let aborted = w.round_events(&EventKind::RoundAborted, f.target_round);
    assert_eq!(
        aborted.len(),
        1,
        "cancel_round finishes target without in-flight work"
    );
    assert_eq!(aborted[0].data["reason"], json!("cancel-ledger-explicit"));
    assert_waiting_effect_rejected_once(&w, &f);
    assert!(
        w.round_events(&EventKind::RoundAborted, f.blocker_round)
            .is_empty(),
        "the unrelated blocker round is not aborted"
    );
    assert_eq!(w.device.acts().len(), 1);
    assert!(
        !w.device.acts().iter().any(|act| act.op == ActOp::Click
            && act.at.map(|point| (point.x, point.y)) == Some((31.0, 14.0))),
        "the cancelled target click never reached the device"
    );

    // Repeating cancellation or pumping more steps must not emit a second
    // terminal or later dispatch the effect.
    llm::cancel_round(
        &mut w.host,
        f.target_id,
        "cancel-ledger-again",
        w.clock.now(),
    );
    w.tick(4);
    assert_waiting_effect_rejected_once(&w, &f);
    finish_blocker(&mut w, &f);
    assert_waiting_effect_rejected_once(&w, &f);
    assert_eq!(
        w.device.acts().len(),
        1,
        "finishing the blocker adds no target act"
    );
    w.assert_no_drops();
}

/// Regression for the public poll-between window: a deferred `tg new self`
/// reopens the stream, and the drive tail dispatches the dependent click after
/// the last pump body sync. An embedder then drains the bridge receipt via
/// public `Host::poll_device(now)` (no `host.step`, so no pump-entry
/// `sync_timeline`) before calling `llm::cancel_round` directly. The already
/// settled bridge terminal must remain the dispatched effect's only terminal.
#[test]
fn poll_device_then_cancel_after_deferred_drive_tail_dispatch_keeps_one_bridge_terminal() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ManualTransport::default();
    let mut w = World::new(device.clone(), output, transport.clone());
    w.pump("scene observed", |w| w.host.scene().observed);
    let target = w
        .host
        .register(
            0,
            Ring::System,
            Rights::ALL,
            Arc::new(click_model_config(
                "cancel-ledger-poll",
                "CANCEL-LEDGER POLL TARGET",
            )),
            w.clock.now(),
        )
        .unwrap();
    w.device.hold_acts(true);
    assert!(w.deliver("cancel-ledger-poll") >= 1);
    w.pump("poll target request", |w| {
        w.transport.find("CANCEL-LEDGER POLL TARGET").is_some()
    });
    let stream = w.transport.find("CANCEL-LEDGER POLL TARGET").unwrap();
    let round = w.latest_round(target).expect("poll target round id");
    let child = r#"new self {"source":{"kind":"external","external":{"channel":"cancel-ledger-poll-child"}},"limits":{"max_fires":1,"expires_at_us":60000000000},"input":{"blocks":[{"kind":"text","text":"cancel child"}]}}"#;
    assert!(w.transport.send(
        stream,
        TransportEvent::FunctionArgsDone {
            call_id: "cancel-ledger-poll-tg".to_owned(),
            name: "tg".to_owned(),
            arguments: json!({"cmd": child}).to_string(),
        },
    ));
    assert!(w.transport.send(
        stream,
        TransportEvent::FunctionArgsDone {
            call_id: "cancel-ledger-poll-click".to_owned(),
            name: "click".to_owned(),
            arguments: json!({"x": 34, "y": 18, "after": [1]}).to_string(),
        },
    ));
    assert!(w.transport.send(stream, completed()));
    w.pump(
        "deferred new-self reopens stream and drive tail dispatches click",
        |w| w.round_events(&EventKind::EffectDispatched, round).len() == 1,
    );
    assert_eq!(
        w.round_events(&EventKind::EffectQueued, round).len(),
        1,
        "the dependent click was accepted on the reopened stream"
    );
    let round_id = w
        .host
        .llm_rounds()
        .iter()
        .find(|live| live.id.get() == round)
        .expect("round still live after the drive-tail dispatch")
        .id;
    let live = w
        .host
        .llm_rounds()
        .iter()
        .find(|live| live.id == round_id)
        .unwrap();
    assert!(
        live.dispatched_effects.is_empty() && live.settled_effects.is_empty(),
        "the drive-tail dispatch/receipt has not had a pump sync: dispatched={:?} settled={:?}",
        live.dispatched_effects,
        live.settled_effects
    );
    let held = w.device.held_tickets();
    assert_eq!(held.len(), 1, "the drive-tail click is held at the device");
    let held_ticket = held[0];
    let state = w.host.round(round_id).expect("host round ledger is live");
    assert_eq!(
        state.ledger.dispatched, 1,
        "the bridge reached this effect once"
    );
    assert_eq!(
        state.ledger.rejected, 0,
        "no bridge terminal before the poll"
    );

    // Withdraw the unstarted act and drain its bridge reply only through the
    // public poll entry. No host.step means no llm pump-entry sync_timeline.
    w.device.cancel(&held[..]);
    let now = w.clock.now();
    let poll_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let _ = w.host.poll_device(now);
        if !w.round_events(&EventKind::EffectRejected, round).is_empty() {
            break;
        }
        assert!(
            Instant::now() < poll_deadline,
            "bridge terminal did not arrive through direct polling: {:?}",
            w.events()
                .iter()
                .filter(|event| event.round == Some(round))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let bridge_rejected = w.round_events(&EventKind::EffectRejected, round);
    assert_eq!(
        bridge_rejected.len(),
        1,
        "the bridge emitted its ticketed terminal once: {bridge_rejected:?}"
    );
    assert_eq!(bridge_rejected[0].data["effect_id"], json!(1));
    assert_eq!(bridge_rejected[0].data["op"], json!("click"));
    assert_eq!(
        bridge_rejected[0].data["ticket"],
        json!(held_ticket.get()),
        "the bridge terminal carries the device ticket"
    );
    assert!(
        bridge_rejected[0].data["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("cancelled before it started"),
        "the bridge reason reflects the withdrawn act: {}",
        bridge_rejected[0].data
    );
    // The caches are deliberately still stale here; only authoritative host
    // ledger and bridge-emitted bus events have observed dispatch/settlement.
    let live = w
        .host
        .llm_rounds()
        .iter()
        .find(|live| live.id == round_id)
        .expect("round still live before direct cancel");
    assert!(
        live.dispatched_effects.is_empty() && live.settled_effects.is_empty(),
        "poll_device alone must not have populated the llm cache"
    );
    let state = w.host.round(round_id).expect("host round ledger is live");
    assert_eq!(state.ledger.dispatched, 1);
    assert_eq!(
        state.ledger.rejected, 1,
        "the bridge counted its rejection once"
    );

    llm::cancel_round(&mut w.host, round_id, "cancel-ledger-poll-cancel", now);
    let aborted = w.round_events(&EventKind::RoundAborted, round);
    assert_eq!(aborted.len(), 1, "round aborts once: {aborted:?}");
    assert_eq!(
        aborted[0].data["reason"],
        json!("cancel-ledger-poll-cancel")
    );
    let rejected = w.round_events(&EventKind::EffectRejected, round);
    assert_eq!(
        rejected.len(),
        1,
        "a bridge-rejected dispatched effect stays exactly one terminal: {rejected:?}"
    );
    assert_eq!(rejected[0].data["effect_id"], json!(1));
    assert_eq!(rejected[0].data["op"], json!("click"));
    assert_eq!(rejected[0].data["ticket"], json!(held_ticket.get()));
    assert_eq!(rejected[0].seq, bridge_rejected[0].seq);
    assert!(
        rejected[0].data["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("cancelled before it started"),
        "the only terminal remains the bridge's cancelled-before-start rejection: {}",
        rejected[0].data
    );
    assert_eq!(
        aborted[0].data["effect_ledger"],
        json!({"queued": 1, "dispatched": 1, "applied": 0, "rejected": 1, "uncertain": 0}),
        "the ledger counts the one bridge rejection once: {}",
        aborted[0].data
    );
    let ledger = &aborted[0].data["effect_ledger"];
    assert_eq!(ledger["queued"].as_u64().unwrap(), 1);
    assert_eq!(ledger["dispatched"].as_u64().unwrap(), 1);
    assert_eq!(
        ledger["applied"].as_u64().unwrap()
            + ledger["rejected"].as_u64().unwrap()
            + ledger["uncertain"].as_u64().unwrap(),
        1,
        "settled terminals equal the accepted queued effect, not one more"
    );
    assert!(aborted[0].data.get("effects").is_none());
    assert!(w.round_events(&EventKind::EffectApplied, round).is_empty());
    assert!(
        w.round_events(&EventKind::EffectUncertain, round)
            .is_empty()
    );
    assert_eq!(w.round_events(&EventKind::EffectDispatched, round).len(), 1);
    assert_eq!(w.round_events(&EventKind::EffectQueued, round).len(), 1);
    assert_eq!(
        w.device.acts().len(),
        1,
        "no extra act was sent after cancel"
    );
    w.tick(3);
    assert_eq!(
        w.round_events(&EventKind::EffectRejected, round).len(),
        1,
        "later pump steps do not duplicate the bridge terminal"
    );
    assert_eq!(w.round_events(&EventKind::RoundAborted, round).len(), 1);
    w.assert_no_drops();
}

#[test]
fn estop_settles_waiting_effect_and_keeps_dispatched_effect_terminal_truthful() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ManualTransport::default();
    let mut w = World::new(device.clone(), output, transport.clone());
    w.pump("scene observed", |w| w.host.scene().observed);
    let target = w
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(click_model_config(
                "cancel-ledger-estop",
                "CANCEL-LEDGER ESTOP TARGET",
            )),
            w.clock.now(),
        )
        .unwrap();
    w.device.hold_acts(true);
    assert!(w.deliver("cancel-ledger-estop") >= 1);
    w.pump("estop target request", |w| {
        w.transport.find("CANCEL-LEDGER ESTOP TARGET").is_some()
    });
    let stream = w.transport.find("CANCEL-LEDGER ESTOP TARGET").unwrap();
    let round = w.latest_round(target).expect("estop target round id");
    assert!(w.transport.send(
        stream,
        call_event("estop-click-1", json!({"x": 20, "y": 21}))
    ));
    w.pump(
        "first click dispatched but unstarted at the held device",
        |w| {
            w.round_events(&EventKind::EffectDispatched, round).len() == 1
                && w.device.held_tickets().len() == 1
        },
    );
    assert!(w.transport.send(
        stream,
        call_event("estop-click-2", json!({"x": 22, "y": 23}))
    ));
    w.pump(
        "second click queued in the kernel behind the running first",
        |w| {
            w.round_events(&EventKind::EffectQueued, round).len() == 2
                && w.round_events(&EventKind::EffectDispatched, round).len() == 1
        },
    );
    assert_eq!(
        w.device.acts().len(),
        1,
        "only the first click reached the device"
    );

    w.host.estop("cancel-ledger-estop");
    w.pump("estop settles every round", |w| {
        w.host.llm_rounds().is_empty() && w.host.rounds().is_empty()
    });
    assert!(
        w.transport.cancelled(stream),
        "estop cancels the target transport token"
    );
    let aborted = w.round_events(&EventKind::RoundAborted, round);
    assert_eq!(
        aborted.len(),
        1,
        "the target round aborts once at estop: {aborted:?}"
    );
    assert_eq!(aborted[0].data["reason"], json!("cancel-ledger-estop"));
    assert_eq!(
        aborted[0].data["effect_ledger"],
        json!({"queued": 2, "dispatched": 1, "applied": 0, "rejected": 2, "uncertain": 0}),
        "estop ledger: the bridge-settled first rejection plus the helper-settled waiting rejection: {}",
        aborted[0].data
    );
    assert!(
        w.round_events(&EventKind::EffectApplied, round).is_empty(),
        "the withdrawn first click was not applied"
    );
    assert!(
        w.round_events(&EventKind::EffectUncertain, round)
            .is_empty(),
        "a never-started click withdrawn by cancel is rejected, not uncertain"
    );
    let queued = w.round_events(&EventKind::EffectQueued, round);
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].data["effect_id"], json!(1));
    assert_eq!(queued[1].data["effect_id"], json!(2));
    let rejected = w.round_events(&EventKind::EffectRejected, round);
    assert_eq!(
        rejected.len(),
        2,
        "one terminal rejection per effect: {rejected:?}"
    );
    let first = rejected
        .iter()
        .find(|event| event.data["effect_id"] == json!(1))
        .expect("dispatched effect keeps its bridge terminal");
    let second = rejected
        .iter()
        .find(|event| event.data["effect_id"] == json!(2))
        .expect("waiting effect gets its helper terminal");
    assert!(
        first.data.get("ticket").is_some(),
        "the dispatched effect's rejection came from bridge settlement: {}",
        first.data
    );
    assert!(
        second.data.get("ticket").is_none(),
        "the waiting effect had no device ticket: {}",
        second.data
    );
    assert!(
        second.data["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("cancelled before dispatch"),
        "the waiting rejection names pre-dispatch cancellation: {}",
        second.data
    );
    let dispatched = w.round_events(&EventKind::EffectDispatched, round);
    assert_eq!(dispatched.len(), 1, "only the first effect was dispatched");
    assert_eq!(dispatched[0].data["effect_id"], json!(1));
    assert_eq!(w.device.estops(), vec!["cancel-ledger-estop".to_owned()]);
    assert!(
        !w.device.cancels().is_empty(),
        "the unstarted first act was withdrawn"
    );
    assert_eq!(w.of(&EventKind::Estop).len(), 1);
    assert_eq!(
        w.device.acts().len(),
        1,
        "the waiting second click never reached the device"
    );

    w.tick(4);
    assert_eq!(
        w.round_events(&EventKind::EffectRejected, round).len(),
        2,
        "post-estop steps do not duplicate a terminal"
    );
    assert_eq!(w.round_events(&EventKind::EffectDispatched, round).len(), 1);
    assert!(w.round_events(&EventKind::EffectApplied, round).is_empty());
    assert_eq!(w.round_events(&EventKind::RoundAborted, round).len(), 1);
    w.assert_no_drops();
}

#[test]
fn transport_failure_settles_waiting_effect_as_rejected_not_uncertain() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ManualTransport::default();
    let mut w = World::new(device.clone(), output, transport.clone());
    let f = blocked_fixture(
        &mut w,
        "CANCEL-LEDGER FAIL BLOCKER",
        "CANCEL-LEDGER FAIL TARGET",
    );
    assert!(w.transport.send(
        f.target_stream,
        call_event("cancel-ledger-fail-click", json!({"x": 27, "y": 28})),
    ));
    w.pump("target click queued before transport failure", |w| {
        w.round_events(&EventKind::EffectQueued, f.target_round)
            .len()
            == 1
            && w.round_events(&EventKind::EffectDispatched, f.target_round)
                .is_empty()
    });
    let failure = "upstream request timed out";
    assert!(w.transport.send(
        f.target_stream,
        TransportEvent::Failed {
            error: failure.to_owned()
        },
    ));
    w.pump("transport failure settles the target round", |w| {
        w.round_events(&EventKind::RoundAborted, f.target_round)
            .len()
            == 1
    });
    let aborted = w.round_events(&EventKind::RoundAborted, f.target_round);
    assert_eq!(
        aborted[0].data["reason"],
        json!(format!("transport failed: {failure}")),
        "the round keeps its original abort reason: {}",
        aborted[0].data
    );
    assert!(
        w.transport.cancelled(f.target_stream),
        "the transport token is cancelled on failure abort"
    );
    assert_waiting_effect_rejected_once(&w, &f);
    assert!(
        w.round_events(&EventKind::RoundAborted, f.blocker_round)
            .is_empty(),
        "the blocker round is unaffected by the target's transport failure"
    );
    finish_blocker(&mut w, &f);
    assert_waiting_effect_rejected_once(&w, &f);
    assert!(
        !w.device.acts().iter().any(|act| act.op == ActOp::Click
            && act.at.map(|point| (point.x, point.y)) == Some((27.0, 28.0))),
        "the failed target click never reached the device"
    );
    w.assert_no_drops();
}

#[test]
fn payload_overload_settles_waiting_effect_with_typed_abort_receipt() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ManualTransport::default();
    let mut w = World::new(device.clone(), output, transport.clone());
    w.host
        .set_accepted_payload_budget_for_test(HostAcceptedPayloadBudget::with_limits(
            4096, 4096, 4096,
        ));
    let f = blocked_fixture(
        &mut w,
        "CANCEL-LEDGER OVERLOAD BLOCKER",
        "CANCEL-LEDGER OVERLOAD TARGET",
    );
    assert!(w.transport.send(
        f.target_stream,
        call_event("cancel-ledger-overload-click", json!({"x": 41, "y": 24})),
    ));
    w.pump("target click queued before payload overload", |w| {
        w.round_events(&EventKind::EffectQueued, f.target_round)
            .len()
            == 1
            && w.round_events(&EventKind::EffectDispatched, f.target_round)
                .is_empty()
    });
    let too_large = "o".repeat(8192);
    assert!(
        w.transport
            .send(f.target_stream, TransportEvent::TextDelta(too_large),)
    );
    w.pump("payload-budget refusal settles the target round", |w| {
        w.round_events(&EventKind::RoundAborted, f.target_round)
            .len()
            == 1
    });
    let aborted = w.round_events(&EventKind::RoundAborted, f.target_round);
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("normal model accepted payload budget"),
        "the original budget abort reason is preserved: {}",
        aborted[0].data
    );
    assert_eq!(
        aborted[0].data["payload_budget"],
        json!({"scope": "normal_pool", "limit_bytes": 4096}),
        "the additive typed receipt names the effective refusing bound: {}",
        aborted[0].data
    );
    assert!(
        w.transport.cancelled(f.target_stream),
        "budget refusal cancels the target transport token"
    );
    assert_waiting_effect_rejected_once(&w, &f);
    finish_blocker(&mut w, &f);
    assert_waiting_effect_rejected_once(&w, &f);
    assert_eq!(
        w.host.accepted_payload_reserved(),
        0,
        "both rounds release their accepted-payload reservations"
    );
    w.assert_no_drops();
}

#[test]
fn denied_waiting_effect_is_counted_once_in_the_commit_ledger() {
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ManualTransport::default();
    let mut w = World::new(device.clone(), output, transport.clone());
    w.pump("scene observed", |w| w.host.scene().observed);
    let target = w
        .host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(click_model_config(
                "cancel-ledger-deny",
                "CANCEL-LEDGER DENY TARGET",
            )),
            w.clock.now(),
        )
        .unwrap();
    w.device.hold_acts(true);
    assert!(w.deliver("cancel-ledger-deny") >= 1);
    w.pump("deny target request", |w| {
        w.transport.find("CANCEL-LEDGER DENY TARGET").is_some()
    });
    let stream = w.transport.find("CANCEL-LEDGER DENY TARGET").unwrap();
    let round = w.latest_round(target).expect("deny target round id");
    assert!(w.transport.send(
        stream,
        call_event("deny-click-1", json!({"x": 11, "y": 12}))
    ));
    w.pump("first click dispatched and held", |w| {
        w.round_events(&EventKind::EffectDispatched, round).len() == 1
            && w.device.held_tickets().len() == 1
    });
    let held_ticket = w.device.held_tickets()[0];
    assert!(w.transport.send(
        stream,
        call_event("deny-click-2", json!({"x": 13, "y": 14}))
    ));
    w.pump("second click queued behind the running first", |w| {
        w.round_events(&EventKind::EffectQueued, round).len() == 2
            && w.round_events(&EventKind::EffectDispatched, round).len() == 1
    });
    assert!(
        w.host
            .kernel_mut()
            .revoke(None, target, Rights::HID, |_, _, _| true),
        "HID is revoked while the second click still waits"
    );
    w.pump(
        "waiting click denied before dispatch gets one rejection",
        |w| w.round_events(&EventKind::EffectRejected, round).len() == 1,
    );
    let rejected = w.round_events(&EventKind::EffectRejected, round);
    assert_eq!(rejected[0].data["effect_id"], json!(2));
    assert!(
        rejected[0].data["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("denied before dispatch"),
        "the rejection reason reflects permission withdrawal: {}",
        rejected[0].data
    );
    assert!(
        w.round_events(&EventKind::EffectDispatched, round)
            .iter()
            .all(|event| event.data["effect_id"] == json!(1)),
        "the denied second click never reached the bridge"
    );
    assert!(
        w.transport.send(stream, completed()),
        "the stream ends normally with one applied and one denied call"
    );
    assert!(w.device.answer_held(held_ticket, ActScript::applied()));
    w.pump(
        "round commits with its own applied and rejected counts",
        |w| w.host.llm_rounds().is_empty() && w.host.rounds().is_empty(),
    );
    let committed = w.round_events(&EventKind::RoundCommitted, round);
    assert_eq!(
        committed.len(),
        1,
        "the round still commits normally: {committed:?}"
    );
    assert_eq!(
        committed[0].data["effects"],
        json!(1),
        "effects stays the dispatched count"
    );
    assert_eq!(
        committed[0].data["effect_ledger"],
        json!({"queued": 2, "dispatched": 1, "applied": 1, "rejected": 1, "uncertain": 0}),
        "the committed ledger counts the helper-settled rejection once: {}",
        committed[0].data
    );
    let finished = w.round_events(&EventKind::RoundFinished, round);
    assert_eq!(finished.len(), 1);
    assert_eq!(
        finished[0].data["effect_ledger"], committed[0].data["effect_ledger"],
        "round.finished reports the same settled ledger as round.committed"
    );
    assert!(w.round_events(&EventKind::RoundAborted, round).is_empty());
    assert_eq!(w.round_events(&EventKind::EffectApplied, round).len(), 1);
    assert_eq!(w.round_events(&EventKind::EffectRejected, round).len(), 1);
    assert_eq!(
        w.device.acts().len(),
        1,
        "only the first click reached the device"
    );
    w.assert_no_drops();
}
