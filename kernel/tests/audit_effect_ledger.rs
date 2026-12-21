//! Audit observability: committed/aborted model rounds carry their own effect ledger.
#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{Rights, Ring, contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, RpmClass, SourceKind, TargetKind}}, host::{Host, HostDeps, ManualClock, testing::{RecordingDevice, RecordingOutput}}, obs::{EventBus, EventKind}, security::{Mode, Policy, Rule}, transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent}, triggers::Event};
use serde_json::json;
use std::{sync::{Arc, Mutex}, time::{Duration, Instant}};
const NOW: u64 = 1_000_000;
fn open_policy() -> Policy { let mut p = Policy::default(); for r in [Rule::TargetIdentity, Rule::HitTestMissing, Rule::HitTestFailed, Rule::UnidentifiedTarget] { p.set(r, Mode::Off); } p }
#[derive(Clone, Default)] struct T { sinks: Arc<Mutex<Vec<EventSink>>> }
impl ModelTransport for T { fn stream_into(&self, _r: ModelRequest, _c: CancelToken, sink: EventSink) { self.sinks.lock().unwrap().push(sink); } }
impl T {
    fn sink(&self, i: usize) -> EventSink { let deadline = Instant::now() + Duration::from_secs(5); loop { if let Some(s) = self.sinks.lock().unwrap().get(i) { return s.clone(); } assert!(Instant::now() < deadline, "sink {i} missing"); std::thread::sleep(Duration::from_millis(1)); } }
    fn streams(&self) -> usize { self.sinks.lock().unwrap().len() }
    fn text(&self, i: usize, text: &str) { let s = self.sink(i); assert!(s.send(TransportEvent::TextDelta(text.to_owned()))); }
    fn completed(&self, i: usize) { let s = self.sink(i); assert!(s.send(TransportEvent::Completed { usage: None })); }
}
fn cfg() -> TriggerConfig { let mut c = TriggerConfig::default(); c.source.kind = SourceKind::External; c.source.external = Some(ExternalSpec { channel: "m".to_owned() }); c.target.kind = TargetKind::Llm; c.inference.protocol = Protocol::Functions; c.input.blocks = vec![BlockSpec { kind: BlockKind::Text, text: "look at the screen".to_owned(), ..Default::default() }]; c.input.tools.core = false; c.input.tools.tail = vec!["click".to_owned()]; c.limits.max_fires = Some(100); c.limits.expires_at_us = Some(1_000_000_000); c.limits.budget.rpm_class = RpmClass::Shared; c.lifecycle.renew_mode = RenewMode::Auto; c.schedule.max_inflight = Some(4); c }
fn count(bus: &EventBus, k: EventKind) -> usize { bus.snapshot(0).into_iter().filter(|e| e.kind == k).count() }
fn pump(h: &mut Host, t: &T, bus: &EventBus, now: &mut u64, want: impl Fn(&Host, &T, &EventBus) -> bool, what: &str) { for _ in 0..4000 { *now += 1000; h.step(*now); if want(h, t, bus) { return; } std::thread::sleep(Duration::from_micros(200)); } panic!("timeout waiting {what}") }
fn click(t: &T, i: usize, call_id: &str, x: i32, y: i32) { let s = t.sink(i); assert!(s.send(TransportEvent::FunctionArgsDone { call_id: call_id.to_owned(), name: "click".to_owned(), arguments: format!("{{\"x\":{x},\"y\":{y}}}") })); }
fn rig() -> (Host, Arc<RecordingDevice>, T, EventBus, u64) { let mut hc = HostConfigDefault(); hc.security.policy = open_policy(); let t = T::default(); let device = Arc::new(RecordingDevice::default()); let bus = EventBus::new(1 << 16); let mut h = Host::new(hc, HostDeps { device: device.clone(), output: Arc::new(RecordingOutput::new()), model: Some(Arc::new(t.clone())), bus: bus.clone(), programs: Default::default(), runners: Vec::new(), clock: Arc::new(ManualClock::new(NOW)) }); let mut now = NOW; pump(&mut h, &t, &bus, &mut now, |h, _, _| h.scene().observed, "scene observed"); h.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg()), now).unwrap(); h.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now + 1); h.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now + 2); pump(&mut h, &t, &bus, &mut now, |_, t, _| t.streams() >= 2, "two overlap streams"); (h, device, t, bus, now) }
#[allow(non_snake_case)] fn HostConfigDefault() -> hyperreactor_kernel::host::config::HostConfig { hyperreactor_kernel::host::config::HostConfig::default() }
fn ledger(queued: u64, dispatched: u64, applied: u64) -> serde_json::Value { json!({"queued": queued, "dispatched": dispatched, "applied": applied, "rejected": 0, "uncertain": 0}) }

#[test] fn overlapping_rounds_report_own_effect_ledgers_and_keep_effects_as_dispatched() {
    let (mut h, device, t, bus, mut now) = rig();
    device.hold_acts(true);
    // Newer round2 reaches the pointer first; older round1 queues behind its receipt.
    click(&t, 1, "c2", 31, 42); pump(&mut h, &t, &bus, &mut now, |_, _, _| device.held_tickets().len() == 1, "round2 held click");
    click(&t, 0, "c1", 11, 22); for _ in 0..30 { now += 1000; h.step(now); } assert_eq!(device.acts().len(), 1);
    let ticket1 = device.held_tickets()[0]; assert!(device.answer_held(ticket1, hyperreactor_kernel::host::testing::ActScript::applied()));
    pump(&mut h, &t, &bus, &mut now, |_, _, _| device.acts().len() == 2 && device.held_tickets().len() == 1, "round1 click held");
    let ticket2 = device.held_tickets()[0]; assert_ne!(ticket1, ticket2); assert!(device.answer_held(ticket2, hyperreactor_kernel::host::testing::ActScript::applied()));
    pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::EffectApplied) >= 2, "two clicks applied");
    assert_eq!(count(&bus, EventKind::RoundCommitted), 0); assert_eq!(count(&bus, EventKind::RoundAborted), 0);
    t.text(1, "winner-output"); t.completed(1); pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundCommitted) >= 1, "winner commits");
    t.text(0, "late-output"); t.completed(0); pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundAborted) >= 1, "late abort");
    let events = bus.snapshot(0);
    let committed = events.iter().find(|e| e.kind == EventKind::RoundCommitted).unwrap();
    let aborted = events.iter().find(|e| e.kind == EventKind::RoundAborted).unwrap();
    assert_eq!(committed.round, Some(2)); assert_eq!(aborted.round, Some(1));
    assert_eq!(committed.data["effects"], 1, "existing effects remains this round's dispatched count");
    assert_eq!(committed.data["effect_ledger"], ledger(1, 1, 1), "winner ledger: {}", committed.data);
    assert!(aborted.data.get("effects").is_none(), "existing aborted payload shape only gains additive effect_ledger");
    assert_eq!(aborted.data["effect_ledger"], ledger(1, 1, 1), "late round own applied click is reported, not zero: {}", aborted.data);
    let applied_total = committed.data["effect_ledger"]["applied"].as_u64().unwrap() + aborted.data["effect_ledger"]["applied"].as_u64().unwrap();
    assert_eq!(applied_total, 2, "winner and aborted ledgers together account for both physical applied clicks");
    assert_eq!(device.acts().len(), 2, "no replay/retry added an act");
    assert_eq!(count(&bus, EventKind::EffectApplied), 2); assert_eq!(count(&bus, EventKind::EffectRejected), 0);
}

#[test] fn late_aborted_round_with_two_applied_clicks_reports_applied_two() {
    let (mut h, device, t, bus, mut now) = rig();
    device.hold_acts(true);
    click(&t, 0, "c1a", 11, 22); click(&t, 0, "c1b", 33, 44);
    pump(&mut h, &t, &bus, &mut now, |_, _, _| device.held_tickets().len() == 1, "late round first click held");
    let t1 = device.held_tickets()[0]; assert!(device.answer_held(t1, hyperreactor_kernel::host::testing::ActScript::applied()));
    pump(&mut h, &t, &bus, &mut now, |_, _, _| device.acts().len() == 2 && device.held_tickets().len() == 1, "late round second click held");
    let t2 = device.held_tickets()[0]; assert_ne!(t1, t2); assert!(device.answer_held(t2, hyperreactor_kernel::host::testing::ActScript::applied()));
    pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::EffectApplied) >= 2, "late round two clicks applied");
    let ev = bus.snapshot(0); let applied: Vec<_> = ev.iter().filter(|e| e.kind == EventKind::EffectApplied).collect();
    assert_eq!(applied.len(), 2); assert!(applied.iter().all(|e| e.round == Some(1)), "both applied clicks belong to the late round");
    assert_eq!(count(&bus, EventKind::RoundCommitted), 0); assert_eq!(count(&bus, EventKind::RoundAborted), 0);
    // Sibling round2 is the archive winner; it has no click actions.
    t.text(1, "winner-sibling"); t.completed(1); pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundCommitted) >= 1, "sibling winner commits");
    t.text(0, "late-two-click-output"); t.completed(0); pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundAborted) >= 1, "late two-click round aborts");
    let ev = bus.snapshot(0); let committed = ev.iter().find(|e| e.kind == EventKind::RoundCommitted).unwrap(); let aborted = ev.iter().find(|e| e.kind == EventKind::RoundAborted).unwrap();
    assert_eq!(committed.round, Some(2)); assert_eq!(committed.data["effects"], 0); assert_eq!(committed.data["effect_ledger"], ledger(0, 0, 0));
    assert_eq!(aborted.round, Some(1)); assert_eq!(aborted.data["reason"].as_str().unwrap_or_default().contains("stale archive commit"), true);
    assert_eq!(aborted.data["effect_ledger"], ledger(2, 2, 2), "late abort reports both queued/dispatched/applied clicks: {}", aborted.data);
    assert_eq!(device.acts().len(), 2);
}
