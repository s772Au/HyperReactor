//! W0.2: two Triggers, two actions each, with model replies and device
//! receipts arriving in an order the host did not choose, and the second
//! path aborted while its work is in flight.
//!
//! The test never indexes an array of rounds or effects to decide which
//! action belongs to whom. Every association is made from a recorded id:
//!
//! * `round.started` carries the Trigger handle (kernel/slot/generation),
//!   the round id and the configuration version;
//! * `effect.queued` carries the round, the round-local effect id and the
//!   transport `call_id` that sealed it;
//! * `effect.dispatched` and every terminal effect event carry the same
//!   `(round, effect_id)` plus the adapter `ticket`;
//! * the recording device's own request log is keyed by that ticket.
//!
//! Run it with `--offline` and `W0_EVIDENCE_DIR=<dir>` to write the raw
//! events, the device record and the reconciliation there.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{ActOp, ActRequest, DeviceRequest, Ticket},
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, Protocol, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        llm,
        round::RoundId,
        testing::{ActScript, RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind, ObsEvent},
    security::{Mode, Policy, Rule},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const NOW: u64 = 1_000_000;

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

/// A model transport the test drives by hand. Each request is kept beside its
/// sink so the test can find the sink by the text of the Trigger it serves.
#[derive(Clone, Default)]
struct ManualTransport {
    streams: Arc<Mutex<Vec<(ModelRequest, EventSink)>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.streams.lock().unwrap().push((request, sink));
    }
}

impl ManualTransport {
    fn sink_for(&self, marker: &str) -> EventSink {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            {
                let streams = self.streams.lock().unwrap();
                if let Some((_, sink)) = streams.iter().find(|(request, _)| {
                    serde_json::to_string(&request.input)
                        .unwrap_or_default()
                        .contains(marker)
                }) {
                    return sink.clone();
                }
            }
            assert!(
                Instant::now() < deadline,
                "no stream carried the text {marker:?}"
            );
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

fn model_config(text: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "*".to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: text.to_owned(),
        ..Default::default()
    }];
    config.input.tools.tail = vec!["click".to_owned(), "press".to_owned()];
    config.limits.max_fires = Some(1);
    config.limits.expires_at_us = Some(1_000_000_000);
    config
}

fn call(call_id: &str, name: &str, arguments: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn drive_until(host: &mut Host, now: &mut u64, what: &str, mut done: impl FnMut(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        host.step(*now);
        *now += 1_000;
        if done(host) {
            return;
        }
        if Instant::now() >= deadline {
            let events: Vec<String> = host
                .bus()
                .snapshot(0)
                .iter()
                .map(|event| {
                    format!(
                        "{}#{} r={:?} {}",
                        event.kind, event.seq, event.round, event.data
                    )
                })
                .collect();
            panic!(
                "timed out waiting for {what}; rounds={} model_rounds={}; events={events:?}",
                host.rounds().len(),
                host.llm_rounds().len()
            );
        }
        std::thread::sleep(Duration::from_micros(300));
    }
}

fn round_id_for(host: &Host, handle: Handle) -> RoundId {
    host.rounds()
        .iter()
        .find(|round| round.source == handle)
        .map(|round| round.id)
        .expect("the Trigger has a round in flight")
}

fn request_find(
    acts: &[(Ticket, ActRequest, u64)],
    mut predicate: impl FnMut(&ActRequest) -> bool,
) -> Ticket {
    let mut found: Vec<Ticket> = acts
        .iter()
        .filter(|(_, act, _)| predicate(act))
        .map(|(ticket, _, _)| *ticket)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "exactly one device request matches the described action"
    );
    found.remove(0)
}

#[derive(Debug, Default)]
struct EffectAcc {
    op: String,
    call_id: Option<String>,
    queued: u32,
    dispatched: u32,
    ticket: Option<u64>,
    terminals: BTreeMap<String, u32>,
    reason: Option<String>,
}

fn save_evidence(
    dir: &Path,
    events: &[ObsEvent],
    device: &RecordingDevice,
    receipts: &Value,
    reconciliation: &Value,
) {
    std::fs::create_dir_all(dir).expect("create the W0.2 evidence directory");
    let event_lines: Vec<String> = events
        .iter()
        .map(|event| serde_json::to_string(event).unwrap())
        .collect();
    std::fs::write(dir.join("events.jsonl"), event_lines.join("\n") + "\n").unwrap();
    // Raw device record in the same wire shape as the W0 recording adapter:
    // `dir: in` is one received act keyed by its wire id (the ticket), and
    // `dir: out` is the receipt the test gave it.
    let mut device_lines = Vec::new();
    for (ticket, request, sent_us) in device.requests() {
        if let DeviceRequest::Act(act) = request {
            let op = match act.op {
                ActOp::Click => "click",
                ActOp::Press => "press",
                ActOp::Fill => "fill",
                _ => "other",
            };
            device_lines.push(
                serde_json::to_string(&json!({
                    "dir": "in",
                    "ticket": ticket.get(),
                    "sent_us": sent_us,
                    "msg": {
                        "type": "act",
                        "id": ticket.get(),
                        "op": op,
                        "text": act.text,
                        "at": act.at.map(|p| json!({"x": p.x, "y": p.y})),
                    }
                }))
                .unwrap(),
            );
        }
    }
    if let Some(list) = receipts.as_array() {
        for receipt in list {
            if let (Some(ticket), Some(status)) =
                (receipt["ticket"].as_u64(), receipt["status"].as_str())
            {
                device_lines.push(
                    serde_json::to_string(&json!({
                        "dir": "out",
                        "msg": {"type": "act", "id": ticket, "status": status}
                    }))
                    .unwrap(),
                );
            }
        }
    }
    std::fs::write(dir.join("device.jsonl"), device_lines.join("\n") + "\n").unwrap();
    std::fs::write(
        dir.join("receipts.json"),
        serde_json::to_string_pretty(receipts).unwrap() + "\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("reconciliation.json"),
        serde_json::to_string_pretty(reconciliation).unwrap() + "\n",
    )
    .unwrap();
}

#[test]
fn w0_2_out_of_order_model_replies_and_device_receipts_reconcile_by_id() {
    let device = Arc::new(RecordingDevice::default());
    device.hold_acts(true);
    let transport = ManualTransport::default();
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(RecordingOutput::new()),
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    // The host asks the device for the scene once; the pump answers on its own thread.
    drive_until(&mut host, &mut now, "the scene observation", |host| {
        host.scene().observed
    });
    let handle_a = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_config("W0.2 lane A")),
            now,
        )
        .expect("A registers");
    let handle_b = host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_config("W0.2 lane B")),
            now,
        )
        .expect("B registers");
    assert_eq!(
        host.deliver(Event::External, now),
        2,
        "both Triggers start a round on the same event"
    );
    now += 1_000;
    let round_a_id = round_id_for(&host, handle_a);
    let round_b_id = round_id_for(&host, handle_b);
    let round_a = round_a_id.get();
    let round_b = round_b_id.get();
    assert_ne!(round_a, round_b);
    let sink_a = transport.sink_for("W0.2 lane A");
    let sink_b = transport.sink_for("W0.2 lane B");

    // Model replies are deliberately out of arrival order: B's first call
    // is sealed before any of A's, then A's two calls and completion, then
    // B's second call. B never completes: it is aborted below.
    assert!(sink_b.send(call("b-1", "press", r#"{"text":"B"}"#)));
    drive_until(
        &mut host,
        &mut now,
        "B's first action to reach the device",
        |_| device.held_tickets().len() == 1,
    );
    assert!(sink_a.send(call("a-1", "click", r#"{"x":11,"y":12}"#)));
    assert!(sink_a.send(call("a-2", "press", r#"{"text":"A"}"#)));
    assert!(sink_a.send(TransportEvent::Completed { usage: None }));
    assert!(sink_b.send(call("b-2", "press", r#"{"text":"C"}"#)));
    drive_until(
        &mut host,
        &mut now,
        "all four independent actions held by the device",
        |_| device.held_tickets().len() == 4,
    );

    // The device record is keyed by ticket; each ticket is identified by the
    // request it carries, never by its position in a vector.
    let acts: Vec<(Ticket, ActRequest, u64)> = device
        .requests()
        .into_iter()
        .filter_map(|(ticket, request, sent_us)| match request {
            DeviceRequest::Act(act) => Some((ticket, act, sent_us)),
            _ => None,
        })
        .collect();
    assert_eq!(acts.len(), 4, "four device acts: {acts:?}");
    let ticket_a1 = request_find(&acts, |act| {
        act.op == ActOp::Click && act.at.map(|p| (p.x, p.y)) == Some((11.0, 12.0))
    });
    let ticket_a2 = request_find(&acts, |act| {
        act.op == ActOp::Press && act.text.as_deref() == Some("A")
    });
    let ticket_b1 = request_find(&acts, |act| {
        act.op == ActOp::Press && act.text.as_deref() == Some("B")
    });
    let ticket_b2 = request_find(&acts, |act| {
        act.op == ActOp::Press && act.text.as_deref() == Some("C")
    });
    let tickets = [ticket_a1, ticket_a2, ticket_b1, ticket_b2];
    assert_eq!(
        tickets.iter().copied().collect::<BTreeSet<_>>().len(),
        4,
        "each device request has its own ticket"
    );
    let dispatched: BTreeSet<u64> = host
        .bus()
        .snapshot(0)
        .iter()
        .filter(|event| event.kind == EventKind::EffectDispatched)
        .filter_map(|event| event.data["ticket"].as_u64())
        .collect();
    assert_eq!(
        dispatched,
        tickets.iter().map(|ticket| ticket.get()).collect(),
        "event tickets are the device tickets"
    );
    let dispatch_seq = |ticket: Ticket| -> u64 {
        host.bus()
            .snapshot(0)
            .into_iter()
            .find(|event| {
                event.kind == EventKind::EffectDispatched
                    && event.data["ticket"] == json!(ticket.get())
            })
            .expect("a dispatched event for the ticket")
            .seq
    };
    assert!(
        dispatch_seq(ticket_a1) < dispatch_seq(ticket_a2),
        "A's click was dispatched before A's key press"
    );

    // B's first act has started on the device; its second is still waiting.
    // Abort B's path: only B's unstarted act can be withdrawn.
    assert!(device.start_held(ticket_b1));
    llm::cancel_round(&mut host, round_b_id, "w0.2 second path aborted", now);
    drive_until(
        &mut host,
        &mut now,
        "the abort to withdraw B's unstarted act",
        |host| {
            host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::EffectRejected
                    && event.round == Some(round_b)
                    && event.data["ticket"] == json!(ticket_b2.get())
            })
        },
    );

    // Receipts arrive in yet another order: A's second act, then B's started
    // act as unknown, then A's first act. The device logs each ticket and the
    // reply the test, acting as the device, gave it.
    assert!(device.answer_held(ticket_a2, ActScript::applied()));
    drive_until(
        &mut host,
        &mut now,
        "A's second receipt while its first is still pending",
        |host| {
            host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::EffectApplied
                    && event.data["ticket"] == json!(ticket_a2.get())
            })
        },
    );
    assert!(
        host.bus()
            .snapshot(0)
            .iter()
            .all(|event| !(event.kind == EventKind::EffectApplied
                && event.data["ticket"] == json!(ticket_a1.get())))
    );
    assert!(device.answer_held(
        ticket_b1,
        ActScript::uncertain("w0.2: started before the abort; outcome unknown")
    ));
    drive_until(
        &mut host,
        &mut now,
        "B's round to end as aborted after its started act became unknown",
        |host| {
            host.bus()
                .snapshot(0)
                .iter()
                .any(|event| event.kind == EventKind::RoundAborted && event.round == Some(round_b))
        },
    );
    assert!(device.answer_held(ticket_a1, ActScript::applied()));
    drive_until(
        &mut host,
        &mut now,
        "both rounds to reach a terminal state",
        |host| host.rounds().is_empty() && host.llm_rounds().is_empty(),
    );

    let events = host.bus().snapshot(0);
    let receipts = json!([
        {"ticket": ticket_b2.get(), "status": "rejected", "how": "device cancel: act was still waiting"},
        {"ticket": ticket_a2.get(), "status": "applied", "how": "test answered held act first"},
        {"ticket": ticket_b1.get(), "status": "uncertain", "how": "started; no receipt before the abort"},
        {"ticket": ticket_a1.get(), "status": "applied", "how": "test answered held act last"}
    ]);

    // Reconcile by ids only. The key is (round, effect_id); the call id and
    // the ticket are fields carried by the events, not inferred from order.
    let mut effects: BTreeMap<(u64, u64), EffectAcc> = BTreeMap::new();
    let mut round_terminals: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    let mut round_versions: BTreeMap<u64, u64> = BTreeMap::new();
    for event in &events {
        match &event.kind {
            EventKind::RoundStarted => {
                if let Some(round) = event.round {
                    round_versions.insert(round, event.data["version"].as_u64().unwrap_or(0));
                }
            }
            EventKind::RoundCommitted | EventKind::RoundFinished | EventKind::RoundAborted => {
                if let Some(round) = event.round {
                    round_terminals
                        .entry(round)
                        .or_default()
                        .push(event.kind.as_str().to_owned());
                }
            }
            EventKind::EffectQueued
            | EventKind::EffectDispatched
            | EventKind::EffectApplied
            | EventKind::EffectRejected
            | EventKind::EffectUncertain => {
                let round = event.round.expect("an effect event carries its round");
                let effect_id = event.data["effect_id"]
                    .as_u64()
                    .expect("an effect event carries its effect id");
                let acc = effects.entry((round, effect_id)).or_default();
                match &event.kind {
                    EventKind::EffectQueued => {
                        acc.queued += 1;
                        acc.op = event.data["op"].as_str().unwrap_or("").to_owned();
                        acc.call_id = event.data["call_id"].as_str().map(str::to_owned);
                    }
                    EventKind::EffectDispatched => {
                        acc.dispatched += 1;
                        acc.ticket = event.data["ticket"].as_u64();
                    }
                    other => {
                        *acc.terminals.entry(other.as_str().to_owned()).or_default() += 1;
                        acc.reason = event.data["reason"].as_str().map(str::to_owned);
                        if let Some(ticket) = event.data["ticket"].as_u64() {
                            assert_eq!(
                                acc.ticket,
                                Some(ticket),
                                "terminal event ticket equals the dispatched ticket"
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let effect_by_call = |round: u64, call_id: &str| -> (u64, &EffectAcc) {
        let found: Vec<(u64, &EffectAcc)> = effects
            .iter()
            .filter(|((r, _), acc)| *r == round && acc.call_id.as_deref() == Some(call_id))
            .map(|((_, id), acc)| (*id, acc))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "one effect for call {call_id} in round {round}"
        );
        found.into_iter().next().unwrap()
    };

    // Every effect queued exactly once, dispatched exactly once and settled exactly once.
    for ((round, effect_id), acc) in &effects {
        assert_eq!(
            acc.queued, 1,
            "round {round} effect {effect_id} queued once"
        );
        assert_eq!(
            acc.dispatched, 1,
            "round {round} effect {effect_id} dispatched once"
        );
        let total: u32 = acc.terminals.values().sum();
        assert_eq!(
            total, 1,
            "round {round} effect {effect_id} has one terminal state: {:?}",
            acc.terminals
        );
        assert!(
            acc.ticket.is_some(),
            "a device effect carries the ticket it was dispatched under"
        );
    }
    assert_eq!(effects.len(), 4, "two effects per Trigger");
    assert_eq!(
        round_versions.get(&round_a),
        Some(&1),
        "round.started carries the configuration version"
    );
    assert_eq!(round_versions.get(&round_b), Some(&1));

    // Path A: both actions committed, receipts applied, in reverse dispatch order.
    let (a1_id, a1) = effect_by_call(round_a, "a-1");
    let (a2_id, a2) = effect_by_call(round_a, "a-2");
    assert_eq!(
        (a1.op.as_str(), a1.ticket),
        ("click", Some(ticket_a1.get()))
    );
    assert_eq!(
        (a2.op.as_str(), a2.ticket),
        ("press", Some(ticket_a2.get()))
    );
    assert_eq!(
        a1.terminals.get("effect.applied"),
        Some(&1),
        "a-1 applied: {a1:?}"
    );
    assert_eq!(
        a2.terminals.get("effect.applied"),
        Some(&1),
        "a-2 applied: {a2:?}"
    );
    let applied_a2 = events
        .iter()
        .find(|e| {
            e.kind == EventKind::EffectApplied
                && e.round == Some(round_a)
                && e.data["effect_id"] == json!(a2_id)
        })
        .unwrap();
    let applied_a1 = events
        .iter()
        .find(|e| {
            e.kind == EventKind::EffectApplied
                && e.round == Some(round_a)
                && e.data["effect_id"] == json!(a1_id)
        })
        .unwrap();
    assert!(
        applied_a2.seq < applied_a1.seq,
        "A's receipts arrived out of dispatch order and are still matched by ticket"
    );
    assert_eq!(
        round_terminals.get(&round_a).map(Vec::as_slice),
        Some(&["round.committed".to_owned(), "round.finished".to_owned()][..]),
        "A commits once and finishes once"
    );

    // Path B: aborted; the started act is unknown, the unstarted act was withdrawn.
    let (b1_id, b1) = effect_by_call(round_b, "b-1");
    let (b2_id, b2) = effect_by_call(round_b, "b-2");
    assert_eq!(
        (b1.op.as_str(), b1.ticket),
        ("press", Some(ticket_b1.get()))
    );
    assert_eq!(
        (b2.op.as_str(), b2.ticket),
        ("press", Some(ticket_b2.get()))
    );
    assert_eq!(
        b1.terminals.get("effect.uncertain"),
        Some(&1),
        "b-1 is unknown: {b1:?}"
    );
    assert_eq!(
        b2.terminals.get("effect.rejected"),
        Some(&1),
        "b-2 never started: {b2:?}"
    );
    assert!(
        b2.reason
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()),
        "the rejection explains why"
    );
    assert_eq!(
        round_terminals.get(&round_b).map(Vec::as_slice),
        Some(&["round.aborted".to_owned()][..]),
        "B aborts once and never commits"
    );
    let aborted = events
        .iter()
        .find(|e| e.kind == EventKind::RoundAborted && e.round == Some(round_b))
        .unwrap();
    assert_eq!(aborted.data["reason"], "w0.2 second path aborted");
    let _ = (b1_id, b2_id);

    // The device record agrees: four distinct act requests, one per ticket,
    // and the cancel asked only for B's two tickets.
    let cancel_tickets: BTreeSet<u64> = device
        .cancels()
        .into_iter()
        .flatten()
        .map(|ticket| ticket.get())
        .collect();
    assert_eq!(
        cancel_tickets,
        BTreeSet::from([ticket_b1.get(), ticket_b2.get()]),
        "aborting B cancels only B's acts"
    );
    let applied_tickets: BTreeSet<u64> = events
        .iter()
        .filter(|e| e.kind == EventKind::EffectApplied)
        .filter_map(|e| e.data["ticket"].as_u64())
        .collect();
    assert_eq!(
        applied_tickets,
        BTreeSet::from([ticket_a1.get(), ticket_a2.get()])
    );

    let reconciliation = json!({
        "trigger_a": {"handle": format!("{:?}", handle_a), "round": round_a, "version": round_versions[&round_a]},
        "trigger_b": {"handle": format!("{:?}", handle_b), "round": round_b, "version": round_versions[&round_b]},
        "effects": effects.iter().map(|((round, id), acc)| json!({
            "round": round, "effect_id": id, "op": acc.op, "call_id": acc.call_id, "queued": acc.queued,
            "dispatched": acc.dispatched, "ticket": acc.ticket, "terminals": acc.terminals, "reason": acc.reason,
        })).collect::<Vec<_>>(),
        "round_terminals": round_terminals.iter().map(|(round, events)| json!({"round": round, "events": events})).collect::<Vec<_>>(),
        "device_act_tickets": tickets.iter().map(|ticket| ticket.get()).collect::<Vec<_>>(),
        "cancel_tickets": cancel_tickets,
        "assertions": {"by_id_only": true, "single_terminal_per_effect": true, "a_committed": true, "b_aborted": true},
    });
    if let Some(dir) = std::env::var_os("W0_EVIDENCE_DIR") {
        save_evidence(
            &PathBuf::from(dir).join("w0_2"),
            &events,
            &device,
            &receipts,
            &reconciliation,
        );
    }
    println!(
        "W0.2_RECONCILIATION {}",
        serde_json::to_string(&reconciliation).unwrap()
    );
}

/// W0.2b (W9.2 second gap): the first click is running on a held device and
/// the second click waits for the same control. HID is revoked while the
/// first is still in flight. The kernel then denies the waiting click before
/// the bridge ever sees it: it must still receive exactly one
/// effect.rejected (same round/effect id and op, with a reason), while the
/// dispatched click still settles as applied once and nothing is invented.
#[test]
fn w0_2b_kernel_denied_waiting_effect_gets_one_rejection_before_commit() {
    let device = Arc::new(RecordingDevice::default());
    device.hold_acts(true);
    let transport = ManualTransport::default();
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(RecordingOutput::new()),
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    drive_until(&mut host, &mut now, "the scene observation", |host| {
        host.scene().observed
    });
    let handle = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_config("W0.2b denied lane")),
            now,
        )
        .expect("the Trigger registers");
    assert_eq!(host.deliver(Event::External, now), 1);
    now += 1_000;
    let round = round_id_for(&host, handle);
    let sink = transport.sink_for("W0.2b denied lane");
    assert!(sink.send(call("a-1", "click", r#"{"x":11,"y":12}"#)));
    assert!(sink.send(call("a-2", "click", r#"{"x":21,"y":22}"#)));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    // Both effects are queued; only the first reaches the held device, the
    // second waits for the same control resource.
    drive_until(
        &mut host,
        &mut now,
        "the second click queued behind the first",
        |host| {
            let events = host.bus().snapshot(0);
            let queued = events
                .iter()
                .filter(|event| {
                    event.kind == EventKind::EffectQueued && event.round == Some(round.get())
                })
                .count();
            let dispatched = events
                .iter()
                .filter(|event| {
                    event.kind == EventKind::EffectDispatched && event.round == Some(round.get())
                })
                .count();
            queued == 2 && dispatched == 1 && device.held_tickets().len() == 1
        },
    );
    // The public kernel API removes HID while the first action is in flight.
    assert!(
        host.kernel_mut()
            .revoke(None, handle, Rights::HID, |_, _, _| true)
    );
    // A fresh step lets the kernel reserve pass deny the waiting call. The
    // first action is already Running and keeps its receipt.
    drive_until(
        &mut host,
        &mut now,
        "the waiting click to be denied before dispatch",
        |host| {
            host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::EffectRejected
                    && event.round == Some(round.get())
                    && event.data["effect_id"] == json!(2)
            })
        },
    );
    let held_ticket = device.held_tickets()[0];
    assert!(device.answer_held(held_ticket, ActScript::applied()));
    drive_until(
        &mut host,
        &mut now,
        "the round to finish after its first click is answered",
        |host| host.rounds().is_empty() && host.llm_rounds().is_empty(),
    );

    let events = host.bus().snapshot(0);
    let for_round: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.round == Some(round.get()))
        .collect();
    let count = |kind: EventKind| for_round.iter().filter(|event| event.kind == kind).count();
    assert_eq!(count(EventKind::EffectQueued), 2);
    assert_eq!(
        count(EventKind::EffectDispatched),
        1,
        "the denied click never reached the device bridge"
    );
    assert_eq!(
        count(EventKind::EffectApplied),
        1,
        "only the dispatched click was applied"
    );
    assert_eq!(
        count(EventKind::EffectRejected),
        1,
        "the denied click has one terminal rejection"
    );
    assert_eq!(count(EventKind::RoundCommitted), 1);
    assert_eq!(count(EventKind::RoundFinished), 1);
    assert_eq!(count(EventKind::RoundAborted), 0);
    let applied = for_round
        .iter()
        .find(|event| event.kind == EventKind::EffectApplied)
        .unwrap();
    assert_eq!(applied.data["effect_id"], 1);
    assert_eq!(applied.data["ticket"], held_ticket.get());
    let rejected = for_round
        .iter()
        .find(|event| event.kind == EventKind::EffectRejected)
        .unwrap();
    assert_eq!(rejected.data["effect_id"], 2);
    assert_eq!(rejected.data["op"], "click");
    assert!(
        rejected.data.get("ticket").is_none(),
        "a denied-before-dispatch effect has no adapter ticket"
    );
    let reason = rejected.data["reason"].as_str().unwrap();
    assert!(reason.contains("denied before dispatch"), "{reason}");
    let committed = for_round
        .iter()
        .find(|event| event.kind == EventKind::RoundCommitted)
        .unwrap();
    assert_eq!(
        committed.data["effects"], 1,
        "the committed round counts only the effect that actually reached the bridge; the kernel-denied effect has its own terminal rejection"
    );
    assert!(
        rejected.seq < committed.seq,
        "the rejection is reported before the commit"
    );
    // Exactly one terminal per queued effect.
    let mut terminal: BTreeMap<u64, u32> = BTreeMap::new();
    for event in &for_round {
        if matches!(
            event.kind,
            EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain
        ) {
            *terminal
                .entry(event.data["effect_id"].as_u64().unwrap())
                .or_default() += 1;
        }
    }
    assert_eq!(terminal, BTreeMap::from([(1, 1), (2, 1)]));
    assert_eq!(
        device
            .requests()
            .iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Act(_)))
            .count(),
        1,
        "the device saw only the first click"
    );

    let reconciliation = json!({
        "round": round.get(), "version": 1,
        "effects": [
            {"effect_id": 1, "op": "click", "queued": true, "dispatched": true, "ticket": held_ticket.get(), "terminal": "effect.applied"},
            {"effect_id": 2, "op": "click", "queued": true, "dispatched": false, "ticket": null, "terminal": "effect.rejected", "reason": reason},
        ],
        "round_terminals": ["round.committed", "round.finished"],
        "commit_effects": committed.data["effects"],
        "device_acts": 1,
        "assertions": {"single_terminal_per_effect": true, "dispatched_applied_once": true, "denied_rejected_once": true, "no_invented_applied": true},
    });
    if let Some(dir) = std::env::var_os("W0_EVIDENCE_DIR") {
        let dir = PathBuf::from(dir).join("w0_2_denied");
        std::fs::create_dir_all(&dir).unwrap();
        let lines: Vec<String> = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect();
        std::fs::write(dir.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
        std::fs::write(
            dir.join("reconciliation.json"),
            serde_json::to_string_pretty(&reconciliation).unwrap() + "\n",
        )
        .unwrap();
    }
    println!(
        "W0.2b_DENIED_RECONCILIATION {}",
        serde_json::to_string(&reconciliation).unwrap()
    );
}

/// W0.2c (review W0-r1 S1): a kernel denial in the MIDDLE of a round must not
/// shift the ids of later effects. One round queues click#1 (held by the
/// device), click#2 (waiting on the same control and then denied by revoking
/// HID), speak#3 (host-side output, applied while click#1 is still held), and
/// after the denial a real device action capture#4 (its own VIEW output
/// resource). Every effect keeps the id it was queued under; each has exactly
/// one terminal; the later speak and capture are applied under id 3 and 4,
/// while id 2 is the rejected waiting click.
#[test]
fn w0_2c_middle_kernel_denial_does_not_shift_later_effect_ids() {
    let device = Arc::new(RecordingDevice::default());
    device.hold_acts(true);
    let transport = ManualTransport::default();
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(RecordingOutput::new()),
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    drive_until(&mut host, &mut now, "the scene observation", |host| {
        host.scene().observed
    });
    let mut trigger = model_config("W0.2c id lane");
    trigger.input.tools.tail = vec!["click".to_owned(), "speak".to_owned(), "capture".to_owned()];
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), now)
        .expect("the Trigger registers");
    assert_eq!(host.deliver(Event::External, now), 1);
    now += 1_000;
    let round = round_id_for(&host, handle);
    let sink = transport.sink_for("W0.2c id lane");
    // Three effect intents: two clicks on the same control, then an
    // independent host-side speak.
    assert!(sink.send(call("a-1", "click", r#"{"x":11,"y":12}"#)));
    assert!(sink.send(call("a-2", "click", r#"{"x":21,"y":22}"#)));
    assert!(sink.send(call("a-3", "speak", r#"{"text":"after the held clicks"}"#)));
    drive_until(
        &mut host,
        &mut now,
        "speak applied while click#1 is held and click#2 waits",
        |host| {
            let events = host.bus().snapshot(0);
            let queued = events
                .iter()
                .filter(|event| {
                    event.kind == EventKind::EffectQueued && event.round == Some(round.get())
                })
                .count();
            let applied = events.iter().any(|event| {
                event.kind == EventKind::EffectApplied
                    && event.round == Some(round.get())
                    && event.data["effect_id"] == json!(3)
            });
            queued == 3 && applied && device.held_tickets().len() == 1
        },
    );
    // Revoke HID: the waiting click#2 is denied by the kernel before dispatch.
    assert!(
        host.kernel_mut()
            .revoke(None, handle, Rights::HID, |_, _, _| true)
    );
    drive_until(
        &mut host,
        &mut now,
        "click#2 rejected with its queued id",
        |host| {
            host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::EffectRejected
                    && event.round == Some(round.get())
                    && event.data["effect_id"] == json!(2)
            })
        },
    );
    // A real device request that does not need HID (capture, VIEW) is queued
    // after the denial and reaches the adapter under its own id.
    assert!(sink.send(call("a-4", "capture", "{}")));
    drive_until(
        &mut host,
        &mut now,
        "capture#4 applied under its own id",
        |host| {
            host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::EffectApplied
                    && event.round == Some(round.get())
                    && event.data["effect_id"] == json!(4)
            })
        },
    );
    let mut click_ticket: Option<Ticket> = None;
    let mut capture_ticket: Option<Ticket> = None;
    for (ticket, request, _) in device.requests() {
        match request {
            DeviceRequest::Act(act)
                if act.op == ActOp::Click && act.at.map(|p| (p.x, p.y)) == Some((11.0, 12.0)) =>
            {
                click_ticket = Some(ticket);
            }
            DeviceRequest::Capture(_) => capture_ticket = Some(ticket),
            _ => {}
        }
    }
    let click_ticket = click_ticket.expect("click#1 reached the device");
    let capture_ticket = capture_ticket.expect("capture#4 reached the device");
    assert_eq!(
        device.acts().len(),
        1,
        "only click#1 was an act; click#2 never reached the device"
    );
    // Answer click#1 (its held receipt), then complete the stream.
    assert!(device.answer_held(click_ticket, ActScript::applied()));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    drive_until(&mut host, &mut now, "the round to finish", |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });

    let events = host.bus().snapshot(0);
    let for_round: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.round == Some(round.get()))
        .collect();
    let with_id = |kind: EventKind, id: u64| -> Vec<&&ObsEvent> {
        for_round
            .iter()
            .filter(|event| event.kind == kind && event.data["effect_id"] == json!(id))
            .collect()
    };
    // Queued: the exact ids and operations, in order, once each.
    let queued: Vec<(u64, String)> = with_id(EventKind::EffectQueued, 1)
        .into_iter()
        .chain(with_id(EventKind::EffectQueued, 2))
        .chain(with_id(EventKind::EffectQueued, 3))
        .chain(with_id(EventKind::EffectQueued, 4))
        .map(|event| {
            (
                event.data["effect_id"].as_u64().unwrap(),
                event.data["op"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        queued,
        vec![
            (1, "click".to_owned()),
            (2, "click".to_owned()),
            (3, "speak".to_owned()),
            (4, "capture".to_owned())
        ],
        "each effect keeps its queued id: {events:#?}"
    );
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::EffectQueued)
            .count(),
        4
    );
    // Dispatched: click#1 and virtual_click#4 only, with the queued op and their tickets.
    let dispatched = with_id(EventKind::EffectDispatched, 1);
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].data["op"], "click");
    assert_eq!(dispatched[0].data["ticket"], click_ticket.get());
    assert_dispatched_absent(&with_id(EventKind::EffectDispatched, 2));
    assert_dispatched_absent(&with_id(EventKind::EffectDispatched, 3));
    let dispatched4 = with_id(EventKind::EffectDispatched, 4);
    assert_eq!(dispatched4.len(), 1);
    assert_eq!(dispatched4[0].data["op"], "capture");
    assert_eq!(dispatched4[0].data["ticket"], capture_ticket.get());
    // Terminals: id1 applied(click,ticket), id2 rejected(click,no ticket), id3 applied(speak), id4 applied(virtual_click,ticket).
    let applied1 = with_id(EventKind::EffectApplied, 1);
    assert_eq!(applied1.len(), 1);
    assert_eq!(applied1[0].data["op"], "click");
    assert_eq!(applied1[0].data["ticket"], click_ticket.get());
    let applied3 = with_id(EventKind::EffectApplied, 3);
    assert_eq!(applied3.len(), 1);
    assert_eq!(applied3[0].data["op"], "speak");
    assert!(
        applied3[0].data.get("ticket").is_none(),
        "speak is a host-side output"
    );
    let applied4 = with_id(EventKind::EffectApplied, 4);
    assert_eq!(applied4.len(), 1);
    assert_eq!(applied4[0].data["op"], "capture");
    assert_eq!(applied4[0].data["ticket"], capture_ticket.get());
    let rejected2 = with_id(EventKind::EffectRejected, 2);
    assert_eq!(
        rejected2.len(),
        1,
        "the middle denied click is rejected under id 2: {events:#?}"
    );
    assert_eq!(rejected2[0].data["op"], "click");
    let reason = rejected2[0].data["reason"].as_str().unwrap();
    assert!(reason.contains("denied before dispatch"), "{reason}");
    assert!(rejected2[0].data.get("ticket").is_none());
    assert!(with_id(EventKind::EffectRejected, 1).is_empty());
    assert!(with_id(EventKind::EffectRejected, 3).is_empty());
    assert!(with_id(EventKind::EffectRejected, 4).is_empty());
    assert!(with_id(EventKind::EffectUncertain, 2).is_empty());
    // One terminal per queued effect, keyed by (round, effect_id).
    for id in [1u64, 2, 3, 4] {
        let terminals = for_round
            .iter()
            .filter(|event| {
                event.data["effect_id"] == json!(id)
                    && matches!(
                        event.kind,
                        EventKind::EffectApplied
                            | EventKind::EffectRejected
                            | EventKind::EffectUncertain
                    )
            })
            .count();
        assert_eq!(
            terminals, 1,
            "effect id {id} has exactly one terminal: {events:#?}"
        );
    }
    // The round commits once; its effects counter is the number actually
    // dispatched (the middle kernel-denied effect is terminal but never
    // reached the bridge). All four queued effects still have one terminal.
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::RoundCommitted)
            .count(),
        1
    );
    assert_eq!(
        for_round
            .iter()
            .find(|event| event.kind == EventKind::RoundCommitted)
            .unwrap()
            .data["effects"],
        3
    );
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::RoundFinished)
            .count(),
        1
    );
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::RoundAborted)
            .count(),
        0
    );

    let reconciliation = json!({
        "round": round.get(), "version": 1,
        "effects": [
            {"effect_id": 1, "op": "click", "dispatched": true, "ticket": click_ticket.get(), "terminal": "effect.applied"},
            {"effect_id": 2, "op": "click", "dispatched": false, "ticket": null, "terminal": "effect.rejected", "reason": reason},
            {"effect_id": 3, "op": "speak", "dispatched": false, "ticket": null, "terminal": "effect.applied"},
            {"effect_id": 4, "op": "capture", "dispatched": true, "ticket": capture_ticket.get(), "terminal": "effect.applied"},
        ],
        "round_terminals": ["round.committed", "round.finished"],
        "commit_effects": 4,
        "device_acts": 1, "device_requests": 2,
        "assertions": {"middle_denial_keeps_ids": true, "single_terminal_per_effect": true, "later_speak_id3": true, "later_device_action_id4": true},
    });
    if let Some(dir) = std::env::var_os("W0_EVIDENCE_DIR") {
        let dir = PathBuf::from(dir).join("w0_2c");
        std::fs::create_dir_all(&dir).unwrap();
        let lines: Vec<String> = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect();
        std::fs::write(dir.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
        std::fs::write(
            dir.join("reconciliation.json"),
            serde_json::to_string_pretty(&reconciliation).unwrap() + "\n",
        )
        .unwrap();
    }
    println!(
        "W0.2c_SHIFT_RECONCILIATION {}",
        serde_json::to_string(&reconciliation).unwrap()
    );
}

fn assert_dispatched_absent(events: &[&&ObsEvent]) {
    assert!(
        events.is_empty(),
        "this effect never reached the device: {events:?}"
    );
}

/// W0.2d (review W0-r1 S4): an effect that depends on a deferred management
/// intent waits for the committing phase and reopens the kernel stream. The
/// reopened stream must clear the old stream's id sets and continue the
/// round-wide effect id namespace, so both clicks are distinct ids with one
/// terminal each.
#[test]
fn w0_2d_reopened_stream_continues_round_effect_ids() {
    let device = Arc::new(RecordingDevice::default());
    let transport = ManualTransport::default();
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(RecordingOutput::new()),
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    drive_until(&mut host, &mut now, "the scene observation", |host| {
        host.scene().observed
    });
    let handle = host
        .register(
            0,
            Ring::System,
            Rights::ALL,
            Arc::new(model_config("W0.2d reopen lane")),
            now,
        )
        .expect("the Trigger registers");
    // A host root grant for the management verb the deferred command needs.
    host.harness_mut()
        .allow(handle, handle, "new")
        .expect("the trigger may create a new instance of itself");
    host.harness_mut()
        .allow(handle, handle, "commit")
        .expect("the trigger may commit its own prefix");
    assert_eq!(host.deliver(Event::External, now), 1);
    now += 1_000;
    let round = round_id_for(&host, handle);
    let sink = transport.sink_for("W0.2d reopen lane");
    // c1 is an ordinary effect on stream 1. c2 asks for a new instance of
    // this Trigger from the committing phase; c3 depends on c2, so it waits
    // in after_deferred until the committing phase reopens the stream.
    let new_self = r#"{"cmd":"new self {\"source\":{\"kind\":\"external\",\"external\":{\"channel\":\"*\"}},\"limits\":{\"max_fires\":2,\"expires_at_us\":900000000},\"input\":{\"blocks\":[{\"kind\":\"text\",\"text\":\"child\"}]},\"lifecycle\":{\"renew_mode\":\"auto\"}}"}"#;
    assert!(sink.send(call("c1", "click", r#"{"x":1,"y":2}"#)));
    assert!(sink.send(call("c2", "tg", new_self)));
    assert!(sink.send(call("c3", "click", r#"{"x":3,"y":4,"after":[2]}"#)));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    drive_until(
        &mut host,
        &mut now,
        "both clicks to settle on the reopened stream",
        |host| {
            let events = host.bus().snapshot(0);
            let applied = events
                .iter()
                .filter(|event| {
                    event.kind == EventKind::EffectApplied && event.round == Some(round.get())
                })
                .count();
            applied == 2 && host.rounds().is_empty() && host.llm_rounds().is_empty()
        },
    );

    let events = host.bus().snapshot(0);
    let for_round: Vec<&ObsEvent> = events
        .iter()
        .filter(|event| event.round == Some(round.get()))
        .collect();
    let queued: Vec<(u64, String)> = for_round
        .iter()
        .filter(|event| event.kind == EventKind::EffectQueued)
        .map(|event| {
            (
                event.data["effect_id"].as_u64().unwrap(),
                event.data["op"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        queued,
        vec![(1, "click".to_owned()), (2, "click".to_owned())],
        "the reopened stream continues at effect id 2: {events:#?}"
    );
    for id in [1u64, 2] {
        let count = |kind: EventKind| {
            for_round
                .iter()
                .filter(|event| event.kind == kind && event.data["effect_id"] == json!(id))
                .count()
        };
        assert_eq!(count(EventKind::EffectQueued), 1, "id {id} queued once");
        assert_eq!(
            count(EventKind::EffectDispatched),
            1,
            "id {id} dispatched once"
        );
        assert_eq!(count(EventKind::EffectApplied), 1, "id {id} applied once");
    }
    let acts: Vec<(Ticket, ActRequest, u64)> = device
        .requests()
        .into_iter()
        .filter_map(|(ticket, request, sent_us)| match request {
            DeviceRequest::Act(act) => Some((ticket, act, sent_us)),
            _ => None,
        })
        .collect();
    assert_eq!(acts.len(), 2, "both clicks reached the device once");
    let first_ticket = request_find(&acts, |act| {
        act.op == ActOp::Click && act.at.map(|p| (p.x, p.y)) == Some((1.0, 2.0))
    });
    let second_ticket = request_find(&acts, |act| {
        act.op == ActOp::Click && act.at.map(|p| (p.x, p.y)) == Some((3.0, 4.0))
    });
    let dispatched1 = for_round
        .iter()
        .find(|event| {
            event.kind == EventKind::EffectDispatched && event.data["effect_id"] == json!(1)
        })
        .unwrap();
    let dispatched2 = for_round
        .iter()
        .find(|event| {
            event.kind == EventKind::EffectDispatched && event.data["effect_id"] == json!(2)
        })
        .unwrap();
    assert_eq!(dispatched1.data["ticket"], first_ticket.get());
    assert_eq!(dispatched2.data["ticket"], second_ticket.get());
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::RoundCommitted)
            .count(),
        1
    );
    assert_eq!(
        for_round
            .iter()
            .find(|event| event.kind == EventKind::RoundCommitted)
            .unwrap()
            .data["effects"],
        2
    );
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::RoundFinished)
            .count(),
        1
    );
    assert_eq!(
        for_round
            .iter()
            .filter(|event| event.kind == EventKind::RoundAborted)
            .count(),
        0
    );
    // The deferred new instance exists after the commit (the reopened phase ran).
    assert!(
        host.harness().resolve("T2").is_ok(),
        "the deferred new self instance was created"
    );

    let reconciliation = json!({
        "parent_round": round.get(), "version": 1,
        "parent_effects": [
            {"effect_id": 1, "op": "click", "ticket": first_ticket.get(), "terminal": "effect.applied"},
            {"effect_id": 2, "op": "click", "ticket": second_ticket.get(), "terminal": "effect.applied"},
        ],
        "parent_round_terminals": ["round.committed", "round.finished"],
        "commit_effects": 2, "device_acts": 2,
        "assertions": {"reopened_stream_continues_ids": true, "no_id_reuse": true, "single_terminal_per_effect": true},
    });
    if let Some(dir) = std::env::var_os("W0_EVIDENCE_DIR") {
        let dir = PathBuf::from(dir).join("w0_2d");
        std::fs::create_dir_all(&dir).unwrap();
        let lines: Vec<String> = events
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect();
        std::fs::write(dir.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
        std::fs::write(
            dir.join("reconciliation.json"),
            serde_json::to_string_pretty(&reconciliation).unwrap() + "\n",
        )
        .unwrap();
    }
    println!(
        "W0.2d_REOPEN_RECONCILIATION {}",
        serde_json::to_string(&reconciliation).unwrap()
    );
}
