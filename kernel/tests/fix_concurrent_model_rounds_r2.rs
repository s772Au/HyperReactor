//! Strict archive head-selection and true-prefix commit precedence regressions.
//! A host-selected descendant/edited head must not be overwritten by a
//! pre-barrier ordinary round; overlapping follow=true rounds whose base
//! was moved by another commit fail closed stale without fusion or replay.
//! Run with the public kernel tests (sqlite feature enabled via default).
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    archive_host::{EditOp as ArchiveEditOp, RoundRef},
    contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind, TargetKind}},
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::{RecordingDevice, RecordingOutput}},
    obs::{EventBus, EventKind},
    security::{Mode, Policy, Rule},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use std::{sync::{Arc, Mutex}, time::{Duration, Instant}};

const NOW: u64 = 1_000_000;
fn open_policy() -> Policy {
    let mut p = Policy::default();
    for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); }
    p
}
#[derive(Clone, Default)] struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
    requests: Arc<Mutex<Vec<Vec<serde_json::Value>>>>,
}
impl ModelTransport for ManualTransport {
    fn stream_into(&self, req: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(req.input);
        self.sinks.lock().unwrap().push(sink);
    }
}
impl ManualTransport {
    fn sink(&self, i: usize) -> EventSink {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop { if let Some(s) = self.sinks.lock().unwrap().get(i) { return s.clone(); } assert!(Instant::now() < deadline, "stream {i} did not start"); std::thread::sleep(Duration::from_micros(200)); }
    }
    fn complete(&self, i: usize, text: &str) {
        let s = self.sink(i);
        let _ = s.send(TransportEvent::TextDelta(text.to_owned()));
        let _ = s.send(TransportEvent::Completed { usage: None });
    }
    fn streams(&self) -> usize { self.sinks.lock().unwrap().len() }
    fn request_text(&self, i: usize) -> String {
        serde_json::to_string(&self.requests.lock().unwrap()[i]).unwrap()
    }
}
fn base_config() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.target.kind = TargetKind::Llm;
    c.inference.protocol = Protocol::Functions;
    c.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "look at the screen".to_owned(), ..Default::default() }];
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c.limits.budget.rpm_class = RpmClass::Reserved;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}
fn periodic_config(first_ms: u64, period_ms: u64) -> TriggerConfig {
    let mut c = base_config();
    c.source.kind = SourceKind::Periodic;
    c.source.first_ms = Some(first_ms);
    c.source.period_ms = Some(period_ms);
    c.limits.max_fires = Some(4);
    c
}
fn external_config() -> TriggerConfig {
    let mut c = base_config();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "m".to_owned() });
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.limits.max_fires = Some(100);
    c.schedule.max_inflight = Some(4);
    c
}
fn host() -> (Host, ManualTransport, EventBus) {
    let mut cfg = HostConfig::default(); cfg.security.policy = open_policy();
    let transport = ManualTransport::default();
    let bus = EventBus::new(1 << 16);
    let host = Host::new(cfg, HostDeps {
        device: Arc::new(RecordingDevice::default()),
        output: Arc::new(RecordingOutput::new()),
        model: Some(Arc::new(transport.clone())),
        bus: bus.clone(),
        programs: Default::default(),
        runners: Vec::new(),
        clock: Arc::new(ManualClock::new(NOW)),
    });
    (host, transport, bus)
}
fn count(bus: &EventBus, kind: EventKind) -> usize { bus.snapshot(0).into_iter().filter(|e| e.kind == kind).count() }
fn wait_for<F: Fn() -> bool>(h: &mut Host, now: u64, bus: &EventBus, what: &str, f: F) {
    for _ in 0..200 { if f() { return; } h.step(now); }
    let evs = bus.snapshot(0);
    let tail: Vec<String> = evs.iter().filter(|e| matches!(e.kind, EventKind::RoundStarted | EventKind::RoundCommitted | EventKind::RoundAborted | EventKind::TriggerFired)).map(|e| format!("{:?} r={:?} at={} {}", e.kind, e.round, e.at_us, e.data)).collect();
    panic!("timeout waiting for {what}; llm_rounds={} tail={:?}", h.llm_rounds().len(), tail);
}

#[test]
fn set_head_to_descendant_is_a_strict_edit_barrier_and_late_plain_round_aborts() {
    let (mut h, t, bus) = host();
    let hnd: Handle = h.register(0, Ring::Reactor, Rights::ALL, Arc::new(external_config()), NOW).unwrap();
    let deliver = |h: &mut Host, now: u64| { let _ = h.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now); };
    deliver(&mut h, NOW + 1);
    wait_for(&mut h, NOW + 10, &bus, "prime stream", || t.streams() == 1);
    t.complete(0, "prime");
    wait_for(&mut h, NOW + 10, &bus, "prime committed", || count(&bus, EventKind::RoundCommitted) == 1);
    assert!(h.archive_mut().await_writes(Duration::from_secs(10)));
    let base_id = h.archive().head(Some(hnd)).expect("base visible");
    // Two rounds start from the same base via the external delivery path.
    deliver(&mut h, NOW + 20); deliver(&mut h, NOW + 21);
    wait_for(&mut h, NOW + 30, &bus, "two overlapping streams", || t.streams() == 3);
    t.complete(2, "ordinary-B-winner");
    wait_for(&mut h, NOW + 30, &bus, "winner committed", || count(&bus, EventKind::RoundCommitted) == 2);
    assert!(h.archive_mut().await_writes(Duration::from_secs(10)));
    let winner_id = h.archive().head(Some(hnd)).expect("winner visible");
    assert!(h.archive().chain(winner_id).unwrap().contains(&base_id));
    // Host selects the already-current descendant winner. This must bump both
    // head_version and edit_epoch; the old round whose base is base_id must not
    // pass on ancestry alone.
    h.archive_mut().set_head(Some(hnd), winner_id).expect("set_head to descendant");
    t.complete(1, "late-A-output");
    wait_for(&mut h, NOW + 30, &bus, "late round abort", || count(&bus, EventKind::RoundAborted) == 1);
    assert_eq!(count(&bus, EventKind::RoundCommitted), 2, "late plain round must not commit");
    let events = bus.snapshot(0);
    let aborted = events.iter().find(|e| e.kind == EventKind::RoundAborted).unwrap();
    let reason = aborted.data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("archive commit conflict") && reason.contains("exact current edited head"), "reason={reason}");
    let _ = h.archive_mut().await_writes(Duration::from_secs(10));
    let final_head = h.archive().head(Some(hnd)).expect("final head");
    let final_chain = h.archive().chain(final_head).unwrap();
    assert_eq!(final_head, winner_id, "selected descendant winner stays mapped");
    assert!(final_chain.contains(&winner_id));
    let text = serde_json::to_string(&h.archive().prefix(final_head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(text.contains("ordinary-B-winner"));
    assert!(!text.contains("late-A-output"));
}
#[test]
fn default_periodic_follow_true_serializes_leaders_and_skips_blocked_ticks() {
    let (mut h, t, bus) = host();
    let first_ms = NOW / 1000 + 10;
    let hnd: Handle = h.register(0, Ring::Reactor, Rights::ALL, Arc::new(periodic_config(first_ms, 100)), NOW).unwrap();
    let base = first_ms * 1000;
    let _ = h.step(base);
    assert_eq!(t.streams(), 1, "the first 10Hz tick starts the one follow leader");
    let _ = h.step(base + 100_000);
    assert_eq!(t.streams(), 1, "follow=true does not start a same-base sibling while the leader is in flight");
    let _ = h.step(base + 200_000);
    assert_eq!(t.streams(), 1, "blocked ticks are accounted by schedule.missed=skip, not overlapped");
    // The leader commits: the next scheduled tick (base+300ms) starts from its prefix.
    t.complete(0, "first-output");
    wait_for(&mut h, base + 205_000, &bus, "leader commit", || count(&bus, EventKind::RoundCommitted) == 1);
    assert_eq!(count(&bus, EventKind::RoundAborted), 0, "no follow-conflict stale abort");
    assert!(h.archive_mut().await_writes(Duration::from_secs(10)));
    let first_head = h.archive().head(Some(hnd)).expect("leader head visible");
    let first_prefix = serde_json::to_string(&h.archive().prefix(first_head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(first_prefix.contains("first-output"), "leader output committed: {first_prefix}");
    let _ = h.step(base + 305_000);
    assert_eq!(t.streams(), 2, "next tick after the leader commits starts the next leader");
    let second_req = t.request_text(1);
    assert!(second_req.contains("first-output"), "the next leader really follows the committed prefix: {second_req}");
    let ledger = h.kernel().tick_ledger(hnd).expect("periodic ledger");
    assert_eq!((ledger.opportunities, ledger.fires, ledger.ticks_skipped), (4, 2, 2), "ticks 0..300: fired at 0 and 300, skipped at 100 and 200: {ledger:?}");
    assert_eq!(ledger.opportunities, ledger.fires + ledger.ticks_skipped + ledger.ticks_coalesced + u64::from(ledger.owed_pending) + u64::from(ledger.trailing_pending) + u64::from(ledger.current_pending));
    // The second leader commits as a causal child of the first, never as a stale overlapping loser.
    t.complete(1, "second-output");
    wait_for(&mut h, base + 310_000, &bus, "second leader commit", || count(&bus, EventKind::RoundCommitted) == 2);
    assert_eq!(count(&bus, EventKind::RoundAborted), 0, "serialized leaders never abort on stale follow bases");
    assert!(h.archive_mut().await_writes(Duration::from_secs(10)));
    let final_head = h.archive().head(Some(hnd)).expect("final head");
    let final_chain = h.archive().chain(final_head).unwrap();
    assert!(final_chain.contains(&first_head), "the second leader is a child of the first: {final_chain:?}");
    let text = serde_json::to_string(&h.archive().prefix(final_head).unwrap().items().collect::<Vec<_>>()).unwrap();
    let pos_first = text.find("first-output").expect("first leader output");
    let pos_second = text.find("second-output").expect("second leader output");
    assert!(pos_first < pos_second, "the second request truly followed the first: {text}");
    assert_eq!(text.matches("first-output").count(), 1);
    assert_eq!(text.matches("second-output").count(), 1);
}
#[test]
fn direct_archive_edit_barrier_rejects_late_plain_round_and_keeps_edited_head() {
    let (mut h, t, bus) = host();
    let hnd: Handle = h.register(0, Ring::Reactor, Rights::ALL, Arc::new(external_config()), NOW).unwrap();
    let deliver = |h: &mut Host, now: u64| { let _ = h.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now); };
    deliver(&mut h, NOW + 1);
    wait_for(&mut h, NOW + 10, &bus, "prime stream", || t.streams() == 1);
    t.complete(0, "prime");
    wait_for(&mut h, NOW + 10, &bus, "prime committed", || count(&bus, EventKind::RoundCommitted) == 1);
    assert!(h.archive_mut().await_writes(Duration::from_secs(10)));
    let base_id = h.archive().head(Some(hnd)).expect("base visible");
    // A plain round is already in flight from base_id.
    deliver(&mut h, NOW + 20);
    wait_for(&mut h, NOW + 30, &bus, "late plain stream", || t.streams() == 2);
    // A winning edit publishes a child branch; rebase the slot as archive_edit does.
    let outcome = h.archive_mut().edit(
        &RoundRef::trigger(hnd, Ring::Reactor, base_id),
        &[ArchiveEditOp::Keep(1), ArchiveEditOp::Edit(1, "edited-winner".to_owned())],
    ).expect("winning edit publishes");
    let edited_head = h.archive().head(Some(hnd)).expect("edit mapped");
    assert_eq!(edited_head, outcome.node);
    assert!(h.kernel_mut().retarget_prompt_from(hnd, outcome.prefix.clone(), Some(outcome.node)));
    t.complete(1, "late-plain-output");
    wait_for(&mut h, NOW + 30, &bus, "late plain stale abort after edit", || count(&bus, EventKind::RoundAborted) == 1);
    assert_eq!(count(&bus, EventKind::RoundCommitted), 1, "late plain round must not commit over the edit");
    let stale = bus.snapshot(0).into_iter().find(|e| e.kind == EventKind::RoundAborted).unwrap();
    let reason = stale.data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("archive commit conflict") && reason.contains("stale archive commit"), "edit stale reason: {reason}");
    let _ = h.archive_mut().await_writes(Duration::from_secs(10));
    let final_head = h.archive().head(Some(hnd)).expect("final edited head");
    let final_chain = h.archive().chain(final_head).unwrap();
    assert_eq!(final_head, edited_head);
    assert!(final_chain.contains(&edited_head), "edited winner stays on mapped head chain: {final_chain:?}");
    let text = serde_json::to_string(&h.archive().prefix(final_head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(text.contains("edited-winner"), "edited content retained: {text}");
    assert!(!text.contains("late-plain-output"), "late plain output not committed: {text}");
}
