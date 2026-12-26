//! G-Runtime-7 first slice: bounded latest-wins pending offers for broadcast
//! Condition/Signal/External opportunities. Kernel-level, injected clock.
use hyperreactor_kernel::{
    Kernel, Rights, Ring,
    admission::Limits,
    checkpoint::{export_kernel, restore_kernel},
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ConditionSpec, Edge, ExternalSpec, Protocol, SignalSpec,
            SourceKind, TargetKind,
        },
    },
    triggers::{EVENT_PENDING_MAX_US, Event},
};
use serde_json::{Value, json};
use std::sync::Arc;

const NOW: u64 = 1_000_000;
const FAR: u64 = 9_000_000_000_000_000;

fn config(source: SourceKind) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = source;
    c.source.external = None;
    c.source.condition = None;
    c.source.signal = None;
    match source {
        SourceKind::External => {
            c.source.external = Some(ExternalSpec {
                channel: "go".into(),
            })
        }
        SourceKind::Condition => {
            c.source.condition = Some(ConditionSpec {
                r#ref: "go".into(),
                edge: Edge::Rising,
                cooldown_ms: 0,
            })
        }
        SourceKind::Signal => c.source.signal = Some(SignalSpec { name: "go".into() }),
        _ => unreachable!(),
    }
    c.target.kind = TargetKind::Llm;
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "look".into(),
        ..Default::default()
    }];
    c.limits.max_fires = Some(10);
    c.limits.expires_at_us = Some(FAR);
    c.schedule.max_inflight = Some(1);
    c
}

fn register(k: &mut Kernel, slot: usize, c: TriggerConfig) -> hyperreactor_kernel::Handle {
    k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(c), NOW)
        .unwrap_or_else(|e| panic!("trigger {slot} registers: {e}"))
}

fn ext(channel: &str) -> Event {
    Event::ExternalChannel {
        channel: channel.into(),
    }
}

fn signal(value: u64) -> (Event, Option<Value>) {
    (
        Event::Signal { name: "go".into() },
        Some(json!({"n": value})),
    )
}

fn condition(name: &str, value: bool) -> Event {
    Event::ConditionNamed {
        name: name.into(),
        value,
    }
}

#[test]
fn condition_capped_rising_offer_waits_and_starts_once_after_release() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::Condition));
    let t0 = NOW + 1_000;
    let first = k
        .deliver_with(condition("go", true), None, t0, |_| true)
        .unwrap();
    assert_eq!(first.len(), 1);
    let first = first.into_iter().next().unwrap();
    assert_eq!(first.opportunity_us(), t0);
    assert_eq!(k.event_ledger(h).unwrap().admitted, 1);
    // false is not a Rising edge and does not supersede the active round.
    assert!(
        k.deliver_with(condition("go", false), None, t0 + 100, |_| panic!(
            "no model admission on false"
        ))
        .unwrap()
        .is_empty()
    );
    // Rising again while max_inflight=1 is a real temporary block. The
    // opportunity is the original arrival, not a renewed timestamp.
    let blocked = t0 + 200;
    assert!(
        k.deliver_with(condition("go", true), None, blocked, |_| panic!(
            "capped must not call admission"
        ))
        .unwrap()
        .is_empty()
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 0, 1)
    );
    assert_eq!(ledger.pending_since_us, Some(blocked));
    assert_eq!(k.pending_event_opportunity_us(h), Some(blocked));
    assert!(
        k.take_tick_events().is_empty(),
        "event blocks never enter the Periodic tick ledger"
    );
    k.fail(first);
    let released = t0 + 5_000;
    let turns = k.ready(released, |_| true);
    assert_eq!(turns.len(), 1, "release starts the one pending offer");
    let retried = &turns[0];
    assert_eq!(retried.source(), h);
    assert_eq!(
        retried.opportunity_us(),
        blocked,
        "original opportunity is preserved"
    );
    assert_eq!(
        retried.fired_us(),
        released,
        "actual start time is the release"
    );
    assert_eq!(k.state(h).unwrap().fires(), 2);
    assert_eq!(k.event_ledger(h).unwrap().admitted, 2);
    assert!(
        k.ready(released + 1, |_| true).is_empty(),
        "never replayed twice"
    );
    assert!(k.take_tick_events().is_empty());
    k.fail(turns.into_iter().next().unwrap());
}

#[test]
fn signal_latest_wins_merges_to_one_pending_with_newest_payload() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::Signal));
    let t0 = NOW + 1_000;
    let (event, payload) = signal(1);
    let first = k.deliver_with(event, payload, t0, |_| true).unwrap();
    assert_eq!(first.len(), 1);
    let first = first.into_iter().next().unwrap();
    for (index, at) in [(2, t0 + 100), (3, t0 + 200)] {
        let (event, payload) = signal(index);
        assert!(
            k.deliver_with(event, payload, at, |_| panic!(
                "capped must not call admission"
            ))
            .unwrap()
            .is_empty()
        );
    }
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (3, 1, 1, 0, 1)
    );
    assert_eq!(ledger.pending_since_us, Some(t0 + 200));
    assert_eq!(ledger.pending_superseded, 1);
    let merged = k.take_event_notices();
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].outcome, "merged");
    assert_eq!(merged[0].opportunity_us, t0 + 100);
    assert_eq!(merged[0].merged_into, Some(t0 + 200));
    assert_eq!(merged[0].source, "signal");
    k.fail(first);
    let released = t0 + 5_000;
    let turns = k.ready(released, |_| true);
    assert_eq!(turns.len(), 1, "one coalesced round, not a queue of two");
    let retried = turns.into_iter().next().unwrap();
    assert_eq!(retried.opportunity_us(), t0 + 200);
    assert_eq!(retried.fired_us(), released);
    assert_eq!(retried.signal_payload(), Some(&json!({"n": 3})));
    assert_eq!(k.state(h).unwrap().fires(), 2);
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (3, 2, 1, 0, 0)
    );
    assert!(k.ready(released + 1, |_| true).is_empty());
    k.fail(retried);
}

#[test]
fn external_inflight_cap_is_bounded_and_starts_on_release() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::External));
    let t0 = NOW + 1_000;
    let first = k.deliver_with(ext("go"), None, t0, |_| true).unwrap();
    assert_eq!(first.len(), 1);
    let first = first.into_iter().next().unwrap();
    let blocked = t0 + 333;
    let second = k
        .deliver_with(ext("go"), None, blocked, |_| {
            panic!("capped must not call admission")
        })
        .unwrap();
    assert!(second.is_empty());
    assert!(
        k.ready(blocked + 1, |_| true).is_empty(),
        "no retry while the cap stays held"
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 0, 1)
    );
    assert!(k.take_event_notices().is_empty());
    k.fail(first);
    let released = t0 + 9_000;
    let turns = k.ready(released, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].opportunity_us(), blocked);
    assert_eq!(turns[0].fired_us(), released);
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 2, 0, 0, 0)
    );
    k.fail(turns.into_iter().next().unwrap());
}

#[test]
fn condition_reverting_before_release_drops_pending_without_fire() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::Condition));
    let t0 = NOW + 1_000;
    let first = k
        .deliver_with(condition("go", true), None, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    // Reset to false (no Rising edge), then rise again while the cap is held.
    assert!(
        k.deliver_with(condition("go", false), None, t0 + 50, |_| true)
            .unwrap()
            .is_empty()
    );
    let blocked = t0 + 100;
    assert!(
        k.deliver_with(condition("go", true), None, blocked, |_| true)
            .unwrap()
            .is_empty()
    );
    let reverted = t0 + 250;
    assert!(
        k.deliver_with(condition("go", false), None, reverted, |_| true)
            .unwrap()
            .is_empty()
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 1, 0)
    );
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (notices[0].outcome, notices[0].reason),
        ("dropped", Some("condition_reverted"))
    );
    assert_eq!(notices[0].opportunity_us, blocked);
    assert_eq!(notices[0].waited_us, reverted - blocked);
    k.fail(first);
    assert!(
        k.ready(reverted + 10, |_| true).is_empty(),
        "reverted edge never replays"
    );
    // A later fresh Rising edge is a new, admitted opportunity.
    let fresh = t0 + 1_000;
    let turns = k
        .deliver_with(condition("go", true), None, fresh, |_| true)
        .unwrap();
    assert_eq!(turns.len(), 1);
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (3, 2, 0, 1, 0)
    );
    k.fail(turns.into_iter().next().unwrap());
}

#[test]
fn pending_offer_drops_at_bounded_deadline_with_original_opportunity() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::External));
    let t0 = NOW + 1_000;
    let first = k
        .deliver_with(ext("go"), None, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let blocked = t0 + 100;
    assert!(
        k.deliver_with(ext("go"), None, blocked, |_| true)
            .unwrap()
            .is_empty()
    );
    k.fail(first);
    let deadline = blocked + EVENT_PENDING_MAX_US;
    assert_eq!(k.pending_event_deadline_us(h), Some(deadline));
    assert_eq!(k.next_pending_event_deadline_us(), Some(deadline));
    // The 60 s bound is inclusive: a refund at the same instant may still
    // admit. Only a step strictly after the deadline drops the offer.
    let turns = k.ready(deadline + 1, |_| true);
    assert!(
        turns.is_empty(),
        "expired pending must not start after its deadline"
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 1, 0)
    );
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (notices[0].outcome, notices[0].reason),
        ("dropped", Some("pending_expired"))
    );
    assert_eq!(notices[0].opportunity_us, blocked);
    assert_eq!(notices[0].waited_us, EVENT_PENDING_MAX_US + 1);
    assert!(k.ready(deadline + 2, |_| true).is_empty());
}

#[test]
fn pending_offer_drops_at_configured_expiry_before_the_60s_bound() {
    let mut k = Kernel::new(4);
    let mut c = config(SourceKind::External);
    let t0 = NOW + 1_000;
    let expires = t0 + 500;
    c.limits.expires_at_us = Some(expires);
    let h = register(&mut k, 0, c);
    let first = k
        .deliver_with(ext("go"), None, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    let blocked = t0 + 100;
    assert!(
        k.deliver_with(ext("go"), None, blocked, |_| true)
            .unwrap()
            .is_empty()
    );
    k.fail(first);
    assert_eq!(
        k.pending_event_deadline_us(h),
        Some(expires),
        "expires_at limits the pending lifetime"
    );
    k.settle_pending_events(expires);
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 1, 0)
    );
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].reason, Some("expired"));
    assert_eq!(notices[0].opportunity_us, blocked);
    assert_eq!(notices[0].waited_us, expires - blocked);
    assert!(
        k.ready(expires, |_| true).is_empty(),
        "expired trigger never starts the old offer"
    );
}

#[test]
fn config_replacement_drops_old_pending_and_new_version_can_fire() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::External));
    let t0 = NOW + 1_000;
    let first = k
        .deliver_with(ext("go"), None, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert!(
        k.deliver_with(ext("go"), None, t0 + 100, |_| true)
            .unwrap()
            .is_empty()
    );
    let mut next = k.config(h).unwrap().as_ref().clone();
    next.limits.max_fires = Some(20);
    k.replace_config(h, Arc::new(next), ConfigVersion::new(2).unwrap(), t0 + 200)
        .unwrap();
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 1, 0)
    );
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].reason, Some("config_changed"));
    k.fail(first);
    assert!(
        k.ready(t0 + 1_000, |_| true).is_empty(),
        "old pending never crosses the edit"
    );
    let fresh = t0 + 2_000;
    let turns = k.deliver_with(ext("go"), None, fresh, |_| true).unwrap();
    assert_eq!(
        turns.len(),
        1,
        "new-version event uses the new config normally"
    );
    assert_eq!(turns[0].opportunity_us(), fresh);
    assert_eq!(k.event_ledger(h).unwrap().admitted, 2);
    k.fail(turns.into_iter().next().unwrap());
}

#[test]
fn checkpoint_drops_pending_without_saving_payload_or_replaying() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::Signal));
    let t0 = NOW + 1_000;
    let (event, payload) = signal(1);
    let first = k
        .deliver_with(event, payload, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    // Block a newer opportunity with a distinctive payload that must never
    // appear in the checkpoint or run after restore.
    let (event, _) = signal(2);
    let secret = json!({"secret_pending_payload": "do-not-replay-42"});
    let payload = Some(secret.clone());
    assert!(
        k.deliver_with(event, payload, t0 + 100, |_| true)
            .unwrap()
            .is_empty()
    );
    let cp = export_kernel(&k).unwrap();
    let encoded = serde_json::to_string(&cp).unwrap();
    assert!(
        !encoded.contains("do-not-replay-42"),
        "pending payload is never checkpointed"
    );
    let mut restored = Kernel::new(4);
    restore_kernel(&mut restored, &cp).unwrap();
    // The checkpoint preserves kernel id and generation, so the original
    // Handle names the restored instance without a private constructor.
    assert!(
        !restored.has_pending_event(h),
        "restore clears the pending offer"
    );
    let ledger = restored.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 1, 0)
    );
    let notices = restored.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        (notices[0].outcome, notices[0].reason),
        ("dropped", Some("restarted"))
    );
    assert_eq!(notices[0].opportunity_us, t0 + 100);
    assert!(hyperreactor_kernel::checkpoint::resume_restored_trigger(
        &mut restored,
        h
    ));
    assert!(
        restored.ready(t0 + 10_000, |_| true).is_empty(),
        "old pending is not replayed after resume"
    );
    assert_eq!(restored.state(h).unwrap().fires(), 1);
    let _ = first;
}

#[test]
fn signal_rpm_refusal_waits_for_refund_and_charges_once() {
    let mut k = Kernel::with_limits(
        4,
        Limits {
            base_rpm: 1,
            hard_rpm: 1,
            voice_rpm: 0,
            concurrency: 2,
            voice_slots: 0,
        },
    )
    .unwrap();
    let h = register(&mut k, 0, config(SourceKind::Signal));
    let t0 = NOW + 1_000;
    let (event, payload) = signal(1);
    let first = k
        .deliver_with(event, payload, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    assert_eq!(k.admission_charges(), (1, 0));
    k.fail(first);
    let blocked = t0 + 1_000;
    let (event, payload) = signal(2);
    assert!(
        k.deliver_with(event, payload, blocked, |_| true)
            .unwrap()
            .is_empty()
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 1)
    );
    assert_eq!(ledger.pending_since_us, Some(blocked));
    assert_eq!(k.admission_charges(), (1, 1));
    let refusal = k.take_admission_refusals();
    assert_eq!(refusal.len(), 1);
    assert_eq!(refusal[0].handle, h);
    assert_eq!(refusal[0].reason.reason(), "per-minute quota spent");
    assert!(
        k.take_tick_events().is_empty(),
        "event RPM refusal is not a periodic tick admission_wait"
    );
    // Half a window: the real admission still refuses; the pending offer keeps
    // the original opportunity and spends nothing.
    let half = t0 + 30_000_001;
    assert!(k.ready(half, |_| true).is_empty());
    assert_eq!(k.event_ledger(h).unwrap().pending, 1);
    assert_eq!(k.admission_charges(), (1, 2));
    assert!(k.take_tick_events().is_empty());
    let _ = k.take_admission_refusals();
    let refund = t0 + 60_000_000;
    let turns = k.ready(refund, |_| true);
    assert_eq!(
        turns.len(),
        1,
        "the real refund admits the one pending offer"
    );
    let retried = turns.into_iter().next().unwrap();
    assert_eq!(retried.opportunity_us(), blocked);
    assert_eq!(retried.fired_us(), refund);
    assert_eq!(retried.signal_payload(), Some(&json!({"n": 2})));
    assert_eq!(
        k.admission_charges(),
        (2, 2),
        "one new charge for the one started round"
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.dropped,
            ledger.pending
        ),
        (2, 2, 0, 0)
    );
    assert!(k.ready(refund + 1, |_| true).is_empty());
    k.fail(retried);
}

#[test]
fn sender_signal_report_distinguishes_no_subscriber_all_admitted_all_refused_and_partial() {
    let mut k = Kernel::new(4);
    let mut sender_cfg = config(SourceKind::External);
    sender_cfg.source.external = Some(ExternalSpec { channel: "submit".into() });
    let sender = register(&mut k, 0, sender_cfg);
    let a = register(&mut k, 1, config(SourceKind::Signal));
    let b = register(&mut k, 2, config(SourceKind::Signal));
    let t0 = NOW + 1_000;
    let caller = k
        .deliver_with(Event::ExternalChannel { channel: "submit".into() }, None, t0, |_| true)
        .unwrap()
        .into_iter()
        .next()
        .expect("sender round");
    // Genuinely no subscriber: empty attempts and explicit no_subscribers true.
    let none = k
        .signal_named_with_report(&caller, "nobody", Some(json!({})), t0 + 1, |_, _| true, || true)
        .unwrap();
    assert!(none.no_subscribers());
    assert!(none.turns.is_empty());
    assert_eq!((none.admitted(), none.refused(), none.pending(), none.unknown()), (0, 0, 0, 0));
    assert_eq!(none.receipt("nobody")["delivered"], json!(false));
    // All subscribers admitted: two turns, no refusal, delivered:true, not partial.
    let all = k
        .signal_named_with_report(&caller, "go", Some(json!({"n": 1})), t0 + 2, |_, _| true, || true)
        .unwrap();
    assert_eq!((all.admitted(), all.refused(), all.pending(), all.unknown()), (2, 0, 0, 0));
    assert_eq!(all.turns.len(), 2);
    assert!(!all.no_subscribers());
    let receipt = all.receipt("go");
    assert_eq!(receipt["delivered"], json!(true));
    assert_eq!(receipt["partial"], json!(false));
    assert_eq!(receipt["admitted"], json!(2));
    let mut first_turns = all.turns;
    // Both subscribers now hold their one max_inflight=1 slot. All-refused must
    // stay non-empty (never be confused with no subscriber) with explicit reasons.
    let refused = k
        .signal_named_with_report(&caller, "go", Some(json!({"n": 2})), t0 + 3, |_, _| true, || true)
        .unwrap();
    assert!(!refused.no_subscribers());
    assert_eq!((refused.admitted(), refused.refused(), refused.pending(), refused.unknown()), (0, 2, 0, 0));
    assert_eq!(refused.attempts.len(), 2);
    assert!(refused.attempts.iter().all(|attempt| {
        !attempt.admitted && !attempt.pending && !attempt.unknown && attempt.reason.as_deref() == Some("inflight_cap")
    }));
    assert!(refused.attempts.iter().any(|attempt| attempt.handle == a));
    assert!(refused.attempts.iter().any(|attempt| attempt.handle == b));
    let receipt = refused.receipt("go");
    assert_eq!(receipt["delivered"], json!(false));
    assert_eq!(receipt["partial"], json!(false));
    assert_eq!(receipt["admitted"], json!(0));
    assert_eq!(receipt["refused"], json!(2));
    assert_eq!(receipt["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(receipt["attempts"][0]["reason"], json!("inflight_cap"));
    // Release exactly one subscriber's slot: partial must expose one admitted and
    // one refused with its reason, while keeping delivered:true for compatibility.
    let released = first_turns.pop().expect("one admitted turn to release");
    k.fail(released);
    let partial = k
        .signal_named_with_report(&caller, "go", Some(json!({"n": 3})), t0 + 4, |_, _| true, || true)
        .unwrap();
    assert_eq!((partial.admitted(), partial.refused(), partial.pending(), partial.unknown()), (1, 1, 0, 0));
    assert_eq!(partial.turns.len(), 1);
    assert_eq!(partial.attempts.len(), 2);
    assert_eq!(partial.attempts.iter().filter(|attempt| attempt.admitted).count(), 1);
    assert_eq!(partial.attempts.iter().filter(|attempt| attempt.reason.as_deref() == Some("inflight_cap")).count(), 1);
    let receipt = partial.receipt("go");
    assert_eq!(receipt["delivered"], json!(true));
    assert_eq!(receipt["partial"], json!(true));
    assert_eq!(receipt["admitted"], json!(1));
    assert_eq!(receipt["refused"], json!(1));
    assert_eq!(receipt["pending"], json!(0));
    assert_eq!(receipt["unknown"], json!(0));
    for turn in first_turns.into_iter().chain(partial.turns.into_iter()) {
        k.fail(turn);
    }
    k.fail(caller);
    let _ = sender;
}

#[test]
fn fresh_broadcast_on_halted_trigger_has_balanced_offered_and_dropped_receipt() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::External));
    let mut paused = k.config(h).unwrap().as_ref().clone();
    paused.lifecycle.enabled = false;
    k.replace_config(h, Arc::new(paused), ConfigVersion::new(2).unwrap(), NOW + 100)
        .expect("pause is an effective hot edit");
    let at = NOW + 1_000;
    assert!(k.deliver_with(ext("go"), None, at, |_| true).unwrap().is_empty());
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!((ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending), (1, 0, 0, 1, 0));
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!((notices[0].outcome, notices[0].reason), ("dropped", Some("stopped")));
    assert_eq!(notices[0].opportunity_us, at);
    assert_eq!(notices[0].source, "external");
}

#[test]
fn fresh_broadcast_on_expired_trigger_emits_dropped_expired_before_end() {
    let mut k = Kernel::new(4);
    let mut c = config(SourceKind::External);
    let expires = NOW + 500;
    c.limits.expires_at_us = Some(expires);
    let h = register(&mut k, 0, c);
    assert!(k.deliver_with(ext("go"), None, expires, |_| true).unwrap().is_empty());
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1, "expired fresh event has one visible drop receipt");
    assert_eq!((notices[0].outcome, notices[0].reason), ("dropped", Some("expired")));
    assert_eq!(notices[0].opportunity_us, expires);
    assert_eq!(notices[0].source, "external");
    assert!(k.state(h).map_or(true, |state| state.status() == hyperreactor_kernel::contract::state::Status::Expired));
}

#[test]
fn fresh_broadcast_start_none_records_one_dropped_offer_without_admitted_leak() {
    let mut k = Kernel::new(4);
    let h = register(&mut k, 0, config(SourceKind::External));
    let mut cp = export_kernel(&k).unwrap();
    // Force only the final sequence allocation in start() to refuse.
    cp.sequence = u64::MAX;
    let mut restored = Kernel::new(4);
    restore_kernel(&mut restored, &cp).unwrap();
    assert!(hyperreactor_kernel::checkpoint::resume_restored_trigger(&mut restored, h));
    let at = NOW + 1_000;
    assert!(restored.deliver_with(ext("go"), None, at, |_| true).unwrap().is_empty());
    let ledger = restored.event_ledger(h).unwrap();
    assert_eq!((ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending), (1, 0, 0, 1, 0));
    let notices = restored.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!((notices[0].outcome, notices[0].reason), ("dropped", Some("start_failed")));
    assert_eq!(notices[0].opportunity_us, at);
    assert_eq!(notices[0].source, "external");
    assert_eq!(restored.state(h).unwrap().fires(), 0, "a failed start never counts as admitted/fired");
}
