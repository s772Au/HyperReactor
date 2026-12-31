//! Batch ownership, interruptible dispatch and bounded work on open transports.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind,
            TargetKind,
        },
    },
    host::{
        Host, HostDeps, ManualClock,
        config::{AdmissionConfig, HostConfig},
        testing::RecordingDevice,
    },
    obs::{EventKind, bus::EventObserver},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
const BASE: u64 = 1_000_000;
const DUE: u64 = 2_000_000;
#[derive(Default)]
struct Held(Mutex<Vec<(CancelToken, EventSink)>>);
impl ModelTransport for Held {
    fn stream_into(&self, _: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.0.lock().unwrap().push((cancel, sink));
    }
}
fn make(n: usize, timer: bool, voice: bool) -> (Host, Arc<ManualClock>, Arc<Held>, Vec<Handle>) {
    let clock = Arc::new(ManualClock::new(BASE));
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    let held = Arc::new(Held::default());
    deps.clock = clock.clone();
    deps.model = Some(held.clone());
    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    cfg.voice.enabled = voice;
    cfg.concurrency.slots = n + 1;
    cfg.concurrency.admission = Some(AdmissionConfig {
        base_rpm: 4096,
        hard_rpm: 4096,
        voice_rpm: 64,
        voice_slots: 1,
        concurrency: n + 1,
    });
    let mut h = Host::new(cfg, deps);
    let mut handles = vec![];
    for i in 0..=n {
        let mut t = TriggerConfig::default();
        t.target.kind = TargetKind::Llm;
        t.inference.protocol = Protocol::Functions;
        t.limits.expires_at_us = Some(99_000_000);
        t.lifecycle.renew_mode = RenewMode::Auto;
        t.context.follow = false;
        t.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: format!("job {i}"),
            ..Default::default()
        }];
        if i == n || !timer {
            t.source.kind = SourceKind::External;
            t.source.external = Some(ExternalSpec {
                channel: if i == n { "voice" } else { "jobs" }.into(),
            });
            t.limits.budget.rpm_class = if i == n {
                RpmClass::Voice
            } else {
                RpmClass::Shared
            };
        } else {
            t.source.kind = SourceKind::Once;
            t.source.at_ms = Some(DUE / 1000);
            t.limits.budget.rpm_class = RpmClass::Shared;
            t.limits.max_fires = Some(1);
        }
        let handle = h
            .register(
                i,
                Ring::Supervisor,
                Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::INFERENCE,
                Arc::new(t),
                BASE,
            )
            .unwrap();
        if i < n {
            handles.push(handle);
        }
    }
    assert_eq!(h.step(BASE), 0);
    assert_eq!(h.kernel().admission_inflight(), 0);
    (h, clock, held, handles)
}
fn total_inflight(h: &Host, handles: &[Handle]) -> u32 {
    handles
        .iter()
        .filter_map(|k| h.kernel().state(*k))
        .map(|t| t.inflight())
        .sum()
}

fn jobs() -> Event {
    Event::ExternalChannel {
        channel: "jobs".into(),
    }
}

#[derive(Debug, Clone, Copy)]
enum Entry {
    Timer,
    Deliver,
    WithReceipts,
}

fn stop_in_batch(entry: Entry, n: usize, at: usize, voice: bool) {
    let (mut h, clock, held, handles) = make(n, matches!(entry, Entry::Timer), voice);
    let control = h.voice_control_handle();
    let stop = h.stop_handle();
    let fired = Arc::new(AtomicUsize::new(0));
    let seen = fired.clone();
    h.bus().add_observer(EventObserver::new(move |e| {
        if e.kind == EventKind::TriggerFired && seen.fetch_add(1, Ordering::SeqCst) + 1 == at {
            if voice {
                control.request_stop();
            } else {
                stop.stop();
            }
        }
    }));
    clock.set(DUE);
    let started = match entry {
        Entry::Timer => h.step(DUE),
        Entry::Deliver => h.deliver(jobs(), DUE),
        Entry::WithReceipts => {
            let (started, replies) = h.deliver_with_model_text(jobs(), DUE);
            assert_eq!(replies.len(), at, "no receipts for undispatched turns");
            for (i, reply) in replies.into_iter().enumerate() {
                assert_eq!(reply.source, handles[i]);
                assert!(matches!(
                    reply.result.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Disconnected)
                ));
            }
            started
        }
    };
    assert!(h.is_estopped(), "{entry:?}, stop at {at}");
    assert_eq!(
        h.estop_reason(),
        Some(if voice { "voice_stop" } else { "stop handle" })
    );
    assert_eq!(started, at);
    assert_eq!(fired.load(Ordering::SeqCst), at);
    assert_eq!(h.kernel().admission_inflight(), 0);
    assert_eq!(total_inflight(&h, &handles), 0);
    // Admission (including RPM accounting) preceded the stop. No refund or re-fire.
    assert_eq!(h.kernel().admission_charges().0 as usize, n);
    assert_eq!(h.deliver(jobs(), DUE), 0);
    assert_eq!(h.step(DUE), 0);
    assert!(h.rounds().is_empty() && h.llm_rounds().is_empty());
    let events = h.bus().snapshot(0);
    let count = |kind: EventKind| events.iter().filter(|e| e.kind == kind).count();
    assert_eq!(count(EventKind::Estop), 1);
    assert_eq!(count(EventKind::RoundStarted), at);
    assert_eq!(count(EventKind::RoundAborted), at);
    assert_eq!(count(EventKind::RoundCommitted), 0);
    assert_eq!(
        count(EventKind::Other("trigger.dispatch_cancelled".into())),
        n - at
    );
    let transport = held.0.lock().unwrap();
    assert_eq!(transport.len(), at - 1);
    assert!(transport.iter().all(|(cancel, _)| cancel.is_cancelled()));
}

#[test]
fn stop_reclaims_admitted_timers_before_the_next_step() {
    stop_in_batch(Entry::Timer, 128, 1, true);
    for at in [1, 4, 8] {
        stop_in_batch(Entry::Timer, 8, at, false);
    }
}

#[test]
fn stop_interrupts_both_broadcast_paths_and_disconnects_only_started_receipts() {
    for entry in [Entry::Deliver, Entry::WithReceipts] {
        for voice in [true, false] {
            for at in [1, 4, 8] {
                stop_in_batch(entry, 8, at, voice);
            }
        }
    }
}

#[test]
fn turn_held_by_external_caller_cannot_restart_a_stopped_host() {
    let (mut host, _, held, _) = make(1, false, false);
    let mut turns = host.kernel_mut().deliver(jobs(), DUE, |_| true);
    assert_eq!(turns.len(), 1);
    host.estop("before dispatch");
    let id = host.dispatch(turns.pop().unwrap(), DUE);
    assert!(host.round(id).is_none());
    assert!(held.0.lock().unwrap().is_empty());
    assert_eq!(host.kernel().admission_inflight(), 0);
    assert!(
        !host
            .bus()
            .snapshot(0)
            .iter()
            .any(|e| e.kind == EventKind::TriggerFired)
    );
}

#[test]
fn stop_during_parsing_reports_the_unexecuted_intent_once() {
    let (mut host, clock, held, _) = make(1, false, false);
    clock.set(DUE);
    assert_eq!(host.deliver(jobs(), DUE), 1);
    let stop = host.stop_handle();
    host.bus().add_observer(EventObserver::new(move |e| {
        if e.kind == EventKind::RoundFirstToken {
            stop.stop_with_reason("interrupted while parsing");
        }
    }));
    let (cancel, sink) = held.0.lock().unwrap().pop().unwrap();
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: "c1".into(),
        name: "click".into(),
        arguments: r#"{"x":10,"y":20}"#.into(),
    }));
    clock.set(DUE + 1);
    host.step(DUE + 1);
    assert_eq!(host.estop_reason(), Some("interrupted while parsing"));
    assert!(cancel.is_cancelled());
    assert_eq!(host.kernel().admission_inflight(), 0);
    assert_eq!(host.normal_model_payload_reserved(), 0);
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty());
    let log = host.bus().snapshot(0);
    let refused: Vec<_> = log
        .iter()
        .filter(|e| e.kind.as_str() == "intent.refused")
        .collect();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].data["op"], "click");
    assert_eq!(refused[0].data["reason"], "estopped before intent dispatch");
    assert!(!log.iter().any(|e| matches!(
        e.kind,
        EventKind::EffectDispatched | EventKind::RoundCommitted
    )));
}

#[test]
fn capped_pumps_rotate_busy_streams_without_delaying_voice_or_revoke() {
    let (mut h, clock, held, handles) = make(7, false, true);
    h.set_model_batch_limit(std::num::NonZeroUsize::new(2));
    clock.set(DUE);
    assert_eq!(h.deliver(jobs(), DUE), 7);
    assert_eq!(
        h.deliver(
            Event::ExternalChannel {
                channel: "voice".into()
            },
            DUE
        ),
        1
    );
    let tokens = held.0.lock().unwrap().clone();
    assert_eq!(tokens.len(), 8);
    // A revoked quiet stream must not need a token or a share of the limit.
    assert!(
        h.kernel_mut()
            .revoke(None, handles[6], Rights::ALL, |_, _, _| true)
    );
    for pass in 1..=3 {
        for (i, (_, sink)) in tokens.iter().enumerate() {
            if i != 6 {
                assert!(sink.send(TransportEvent::TextDelta("x".into())));
            }
        }
        let now = DUE + pass;
        clock.set(now);
        assert_eq!(h.step(now), 0);
        assert!(tokens[6].0.is_cancelled());
        assert_eq!(h.llm_rounds().len(), 7);
        assert!(!h.llm_rounds().iter().any(|r| r.source == handles[6]));
        let ordinary = h
            .llm_rounds()
            .iter()
            .filter(|r| handles.contains(&r.source) && r.seq > 0)
            .count();
        assert_eq!(
            ordinary,
            2 * pass as usize,
            "old work must not starve behind new input"
        );
        let voice = h
            .llm_rounds()
            .iter()
            .find(|r| !handles.contains(&r.source))
            .unwrap();
        assert_eq!(voice.seq, pass);
        assert_eq!(h.next_wake_us(), Some(now + 1));
    }
    h.set_model_batch_limit(None);
    clock.set(DUE + 4);
    h.step(DUE + 4);
    assert!(h.llm_rounds().iter().all(|r| r.seq == 3));
    h.stop_handle().stop();
    clock.set(DUE + 5);
    h.step(DUE + 5);
    assert_eq!(h.kernel().admission_inflight(), 0);
    assert!(h.llm_rounds().is_empty());
}

#[test]
fn parked_and_budget_deferred_streams_observe_actions_without_spending_a_turn() {
    let (mut h, clock, held, _) = make(4, false, false);
    h.set_model_batch_limit(std::num::NonZeroUsize::new(1));
    clock.set(DUE);
    assert_eq!(h.deliver(jobs(), DUE), 4);
    let mut last = 0;
    for round in h.llm_rounds() {
        let id = round.id.get();
        for kind in [EventKind::EffectDispatched, EventKind::EffectApplied] {
            last = h.bus().emit(
                DUE,
                kind,
                Some(round.source),
                Some(id),
                serde_json::json!({"effect_id": id}),
            );
        }
    }
    let senders = held.0.lock().unwrap().clone();
    for (_, sender) in &senders[..3] {
        assert!(sender.send(TransportEvent::TextDelta("ready".into())));
    }
    clock.set(DUE + 1);
    h.step(DUE + 1);
    assert_eq!(h.llm_rounds().len(), 4);
    assert_eq!(h.llm_rounds().iter().map(|r| r.seq).sum::<u64>(), 1);
    for round in h.llm_rounds() {
        let id = round.id.get();
        assert!(round.bus_cursor >= last);
        assert_eq!(
            round.dispatched_effects.iter().copied().collect::<Vec<_>>(),
            [id]
        );
        assert_eq!(
            round.settled_effects.iter().copied().collect::<Vec<_>>(),
            [id]
        );
        assert_eq!(round.timeline.first_action_us, Some(DUE));
        assert_eq!(round.timeline.receipt_us, None);
    }
    clock.set(DUE + 2);
    h.step(DUE + 2);
    let events = h.bus().snapshot(0);
    for round in h.llm_rounds() {
        assert_eq!(
            events.iter().filter(|e| e.kind == EventKind::RoundFirstAction && e.round == Some(round.id.get())).count(),
            1
        );
    }
    h.estop("end");
    assert_eq!(h.kernel().admission_inflight(), 0);
}

#[test]
fn idle_rounds_wake_individually_and_sender_drop_is_a_terminal_event() {
    let (mut h, clock, held, handles) = make(4, false, false);
    clock.set(DUE);
    assert_eq!(h.deliver(jobs(), DUE), 4);
    let wake = h.stop_handle();
    let seen = wake.generation();
    let mut senders = std::mem::take(&mut *held.0.lock().unwrap());
    assert!(senders[2].1.send(TransportEvent::TextDelta("one".into())));
    drop(senders.remove(1));
    assert!(wake.generation() > seen);
    clock.set(DUE + 1);
    h.step(DUE + 1);
    assert!(
        h.llm_rounds()
            .iter()
            .any(|r| r.source == handles[2] && r.seq == 1)
    );
    assert!(
        h.llm_rounds()
            .iter()
            .filter(|r| r.source != handles[2])
            .all(|r| r.seq == 0)
    );
    clock.set(DUE + 2);
    h.step(DUE + 2);
    assert_eq!(h.llm_rounds().len(), 3);
    assert!(!h.llm_rounds().iter().any(|r| r.source == handles[1]));
    assert_eq!(h.kernel().admission_inflight(), 3);
    assert!(
        h.next_wake_us().is_none_or(|at| at > DUE + 3),
        "idle streams do not force polling"
    );
    h.estop("end");
    assert_eq!(h.kernel().admission_inflight(), 0);
}
