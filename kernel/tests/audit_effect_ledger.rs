//! Audit observability: committed/aborted model rounds carry their own effect ledger.
#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{Rights, Ring, contract::{TriggerConfig, config::{BlockKind, BlockSpec, ExternalSpec, ProgramRef, Protocol, RenewMode, RpmClass, SourceKind, TargetKind}}, entries::Access, host::{Host, HostDeps, ManualClock, program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec}, testing::{RecordingDevice, RecordingOutput}}, obs::{EventBus, EventKind, Projection}, programs::{Limits, Policy as QueuePolicy}, security::{Mode, Policy, Rule}, tools::Action, transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent}, triggers::Event};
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
    assert_eq!(
        committed.data["origin"], "direct",
        "committed round carries attribution origin: {}",
        committed.data
    );
    assert_eq!(
        committed.data["root_round"], 2,
        "committed round carries root_round: {}",
        committed.data
    );
    assert!(
        committed.data["parent_round"].is_null(),
        "direct committed round has null parent_round: {}",
        committed.data
    );
    assert!(aborted.data.get("effects").is_none(), "existing aborted payload shape only gains additive effect_ledger");
    assert_eq!(aborted.data["effect_ledger"], ledger(1, 1, 1), "late round own applied click is reported, not zero: {}", aborted.data);
    let applied_total = committed.data["effect_ledger"]["applied"].as_u64().unwrap() + aborted.data["effect_ledger"]["applied"].as_u64().unwrap();
    assert_eq!(applied_total, 2, "winner and aborted ledgers together account for both physical applied clicks");
    assert_eq!(device.acts().len(), 2, "no replay/retry added an act");
    assert_eq!(count(&bus, EventKind::EffectApplied), 2); assert_eq!(count(&bus, EventKind::EffectRejected), 0);
    let finished = events.iter().find(|e| e.kind == EventKind::RoundFinished && e.round == Some(2)).expect("winner round emits RoundFinished");
    assert_eq!(finished.data["effect_ledger"], ledger(1, 1, 1), "normal finish reports the settled round ledger: {}", finished.data);
    assert!(finished.data.get("effects").is_none(), "finish only gains additive effect_ledger");
    assert_eq!(count(&bus, EventKind::RoundFinished), 1, "only normally finished winner has RoundFinished; late abort is terminal RoundAborted");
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
    let finished = ev.iter().find(|e| e.kind == EventKind::RoundFinished && e.round == Some(2)).expect("sibling winner finish event");
    assert_eq!(finished.data["effect_ledger"], ledger(0, 0, 0), "winner-without-actions finish ledger zeros: {}", finished.data);
}

fn program_registry() -> ProgramRegistry {
    let limits = || Limits { concurrency: 4.try_into().unwrap(), pending_per_trigger: 8.try_into().unwrap(), default: QueuePolicy::Ordered, rights: Rights::ALL };
    let run = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Display { text: "ledger-program-run-1".to_owned() }).map_err(|e| format!("{e:?}"))?;
        ctx.act(Action::Display { text: "ledger-program-run-2".to_owned() }).map_err(|e| format!("{e:?}"))?;
        Ok(())
    });
    let abort = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Display { text: "ledger-program-abort".to_owned() }).map_err(|e| format!("{e:?}"))?;
        Err("ledger-program-abort".to_owned())
    });
    let reject = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 }).map_err(|e| format!("{e:?}"))?;
        Ok(())
    });
    let pair = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        let first = ctx.submit(Action::Click { x: 31, y: 42 }).map_err(|e| format!("{e:?}"))?;
        ctx.act(Action::Click { x: 32, y: 42 }).map_err(|e| format!("{e:?}"))?;
        ctx.wait_effect(first).map_err(|e| format!("{e:?}"))?;
        Ok(())
    });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(70, limits())
        .entry(EntrySpec { name: "pair".to_owned(), access: Access::Exclusive, default: QueuePolicy::Ordered, rights: Rights::ALL, body: Body::Thread(pair) })
        .entry(EntrySpec { name: "run".to_owned(), access: Access::Concurrent(1.try_into().unwrap()), default: QueuePolicy::Ordered, rights: Rights::ALL, body: Body::Thread(run) })
        .entry(EntrySpec { name: "abort".to_owned(), access: Access::Concurrent(1.try_into().unwrap()), default: QueuePolicy::Ordered, rights: Rights::ALL, body: Body::Thread(abort) })
        .entry(EntrySpec { name: "reject".to_owned(), access: Access::Concurrent(1.try_into().unwrap()), default: QueuePolicy::Ordered, rights: Rights::ALL, body: Body::Thread(reject) }));
    registry
}
fn program_cfg(function: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External; c.source.external = Some(ExternalSpec { channel: "p".to_owned() });
    c.target.kind = TargetKind::Program; c.target.program = Some(ProgramRef { id: 70, version: None, function: function.to_owned() });
    c.limits.max_fires = Some(10); c.limits.expires_at_us = Some(1_000_000_000); c.lifecycle.renew_mode = RenewMode::Auto; c
}
fn program_scene(hold_acts: bool) -> (Host, Arc<RecordingDevice>, EventBus, u64) {
    let mut hc = hyperreactor_kernel::host::config::HostConfig::default(); hc.security.policy = open_policy(); hc.concurrency.slots = 8; hc.tools.enabled = false;
    let bus = EventBus::new(1 << 16);
    let device = Arc::new(RecordingDevice::default());
    if hold_acts { device.hold_acts(true); }
    let mut h = Host::new(hc, HostDeps { device: device.clone(), output: Arc::new(RecordingOutput::new()), model: None, bus: bus.clone(), programs: program_registry(), runners: Vec::new(), clock: Arc::new(ManualClock::new(NOW)) });
    let t = T::default(); let mut now = NOW;
    pump(&mut h, &t, &bus, &mut now, |h, _, _| h.scene().observed, "program scene observed");
    (h, device, bus, now)
}

fn program_host(function: &str, hold_acts: bool) -> (Host, Arc<RecordingDevice>, EventBus, u64) {
    let (mut h, device, bus, now) = program_scene(hold_acts);
    h.register(0, Ring::Reactor, Rights::ALL, Arc::new(program_cfg(function)), now).unwrap();
    h.deliver(Event::ExternalChannel { channel: "p".to_owned() }, now + 1);
    (h, device, bus, now)
}
#[test] fn program_round_finish_reports_multiple_local_effect_ledger() {
    let (mut h, _device, bus, mut now) = program_host("run", false); let t = T::default();
    pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundFinished) >= 1, "program RoundFinished");
    let ev = bus.snapshot(0); let finished = ev.iter().find(|e| e.kind == EventKind::RoundFinished).expect("program finish event");
    assert_eq!(finished.data["effect_ledger"], ledger(2, 2, 2), "program two sequential local Display effects report queued/dispatched/applied accurately: {}", finished.data);
    assert!(finished.data.get("effects").is_none(), "program RoundFinished gains additive effect_ledger only");
    let applied: Vec<_> = ev.iter().filter(|e| e.kind == EventKind::EffectApplied).collect();
    assert_eq!(applied.len(), 2, "two real program effects applied");
    assert!(applied.iter().all(|e| e.round == Some(1)), "program effect events attributed to their round: {:?}", applied.iter().map(|e|(e.round,e.data.clone())).collect::<Vec<_>>());
    let mut projection = Projection::new(); projection.apply_all(ev.iter()); let summary = projection.summary();
    assert_eq!(summary.counts.effects_queued, 2); assert_eq!(summary.counts.effects_dispatched, 0, "host-output Display emits no device EffectDispatched"); assert_eq!(summary.counts.effects_applied, 2);
    assert_eq!(summary.counts.effects_rejected, 0); assert_eq!(summary.counts.effects_uncertain, 0); assert_eq!(summary.counts.effects_without_round, 0);
    assert_eq!(summary.effects.len(), 2, "no phantom/misaligned effect views: {:?}", summary.effects);
    let mut ids: Vec<_> = summary.effects.iter().map(|e|(e.key.clone(),e.round,e.effect_id,e.status.clone())).collect(); ids.sort();
    assert_eq!(ids, vec![("1:1".to_owned(),Some(1),Some(1),"applied".to_owned()),("1:2".to_owned(),Some(1),Some(2),"applied".to_owned())], "queued/dispatched/applied join on the same per-stream program effect_id");
    let rounds = summary.rounds.iter().filter(|r| r.round == 1).collect::<Vec<_>>(); assert_eq!(rounds.len(),1); assert_eq!(rounds[0].direct_effects,2); assert_eq!(rounds[0].effects,2);
    assert_eq!(count(&bus, EventKind::RoundAborted), 0);
}
#[test] fn program_round_abort_reports_applied_local_effect_ledger() {
    let (mut h, _device, bus, mut now) = program_host("abort", false); let t = T::default();
    pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundAborted) >= 1, "program RoundAborted");
    let ev = bus.snapshot(0); let aborted = ev.iter().find(|e| e.kind == EventKind::RoundAborted).expect("program abort event");
    assert_eq!(aborted.data["effect_ledger"], ledger(1, 1, 1), "program abort after one applied Display reports applied=1, not zero: {}", aborted.data);
    assert!(aborted.data.get("effects").is_none(), "program RoundAborted gains additive effect_ledger only");
    assert!(aborted.data["reason"].as_str().unwrap_or_default().contains("ledger-program-abort"), "reason: {}", aborted.data);
    let applied: Vec<_> = ev.iter().filter(|e| e.kind == EventKind::EffectApplied).collect();
    assert_eq!(applied.len(), 1); assert_eq!(applied[0].round, Some(1));
}

#[test]
fn program_unsent_guard_is_rejected_once_in_the_ledger_and_projection() {
    use hyperreactor_kernel::entries::Builtin;
    let (mut h, device, bus, mut now) = program_scene(false);
    let source = h
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(program_cfg("reject")),
            now,
        )
        .unwrap();
    assert!(
        h.kernel_mut()
            .set_guard(source, Builtin::Click, |_, permit| {
                permit.reject("private guard diagnostic");
            })
    );
    assert_eq!(
        h.deliver(
            Event::ExternalChannel {
                channel: "p".into()
            },
            now + 1
        ),
        1
    );
    pump(
        &mut h,
        &T::default(),
        &bus,
        &mut now,
        |_, _, b| count(b, EventKind::RoundFinished) == 1,
        "guard refusal",
    );
    assert!(device.acts().is_empty());
    let events = bus.snapshot(0);
    let finished = events
        .iter()
        .find(|e| e.kind == EventKind::RoundFinished)
        .unwrap();
    assert_eq!(
        finished.data["effect_ledger"],
        json!({"queued":1,"dispatched":0,"applied":0,"rejected":1,"uncertain":0})
    );
    let rejected = events
        .iter()
        .find(|e| e.kind == EventKind::EffectRejected)
        .unwrap();
    assert_eq!(rejected.trigger, Some(source));
    assert!(
        !rejected
            .data
            .to_string()
            .contains("private guard diagnostic")
    );
    let mut projection = Projection::new();
    projection.apply_all(events.iter());
    let summary = projection.summary();
    assert_eq!(summary.counts.effects_rejected, 1);
    assert_eq!(summary.effects.len(), 1);
    assert_eq!(summary.effects[0].key, "1:1");
    assert_eq!(summary.effects[0].status, "rejected");
}

#[test]
fn program_unsent_revoke_does_not_replace_the_first_real_device_receipt() {
    check_unsent_pair(false);
}

#[test]
fn program_unsent_estop_closes_both_queued_effects_without_replaying_either() {
    check_unsent_pair(true);
}

fn check_unsent_pair(estop: bool) {
    use hyperreactor_kernel::host::testing::ActScript;
    let (mut h, device, bus, mut now) = program_host("pair", true);
    let t = T::default();
    pump(
        &mut h,
        &t,
        &bus,
        &mut now,
        |_, _, b| device.held() == 1 && count(b, EventKind::EffectQueued) == 2,
        "one held and one queued program click",
    );
    let ticket = device.held_tickets()[0];
    assert!(device.start_held(ticket));
    let source = bus
        .snapshot(0)
        .iter()
        .find(|e| e.kind == EventKind::EffectQueued)
        .unwrap()
        .trigger
        .unwrap();
    let end = if estop {
        h.estop("operator stop");
        EventKind::RoundAborted
    } else {
        assert!(
            h.kernel_mut()
                .revoke(None, source, Rights::HID, |_, _, _| true)
        );
        assert!(device.answer_held(ticket, ActScript::uncertain("device did not confirm")));
        EventKind::RoundFinished
    };
    pump(
        &mut h,
        &t,
        &bus,
        &mut now,
        |_, _, b| count(b, end.clone()) == 1,
        "mixed program receipts",
    );
    assert_eq!(device.acts().len(), 1);
    let events = bus.snapshot(0);
    let finished = events.iter().find(|e| e.kind == end).unwrap();
    assert_eq!(
        finished.data["effect_ledger"],
        json!({"queued":2,"dispatched":1,"applied":0,"rejected":1,"uncertain":1})
    );
    assert_eq!(count(&bus, EventKind::EffectApplied), 0);
    for (id, kind) in [
        (1, EventKind::EffectUncertain),
        (2, EventKind::EffectRejected),
    ] {
        let terminal: Vec<_> = events.iter().filter(|e| e.kind == kind).collect();
        assert_eq!(terminal.len(), 1, "{kind:?}");
        assert_eq!(terminal[0].round, finished.round);
        assert_eq!(terminal[0].data["effect_id"], id);
    }
}

#[test] fn program_device_click_rejected_counts_rejected_not_uncertain() {
    let (mut h, device, bus, mut now) = program_host("reject", true); let t = T::default();
    pump(&mut h, &t, &bus, &mut now, |_, _, _| device.held_tickets().len() == 1, "program held click reaches device");
    let held = device.held_tickets()[0];
    assert!(device.answer_held(held, hyperreactor_kernel::host::testing::ActScript::rejected("program probe device rejection")));
    pump(&mut h, &t, &bus, &mut now, |_, _, b| count(b, EventKind::RoundFinished) >= 1, "rejected program click round finishes");
    let ev = bus.snapshot(0);
    let rejected: Vec<_> = ev.iter().filter(|e| e.kind == EventKind::EffectRejected).collect();
    assert_eq!(rejected.len(), 1, "one real device-backed EffectRejected: {:?}", ev.iter().filter(|e| matches!(e.kind, EventKind::EffectRejected | EventKind::EffectUncertain | EventKind::EffectApplied)).map(|e|(e.kind.clone(),e.round,e.data.clone())).collect::<Vec<_>>());
    assert_eq!(rejected[0].round, Some(1), "program rejected effect attributed to its round");
    assert_eq!(ev.iter().filter(|e| matches!(e.kind, EventKind::EffectUncertain | EventKind::EffectApplied)).count(), 0);
    let finished = ev.iter().find(|e| e.kind == EventKind::RoundFinished).expect("program finished after rejected click");
    assert_eq!(finished.data["effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":1,"uncertain":0}), "device-backed rejection must count rejected=1, uncertain=0: {}", finished.data);
    let mut projection = Projection::new(); projection.apply_all(ev.iter()); let summary = projection.summary();
    assert_eq!(summary.counts.effects_queued, 1); assert_eq!(summary.counts.effects_dispatched, 1); assert_eq!(summary.counts.effects_applied, 0); assert_eq!(summary.counts.effects_rejected, 1); assert_eq!(summary.counts.effects_uncertain, 0);
    assert_eq!(summary.effects.len(), 1); assert_eq!(summary.effects[0].key, "1:1"); assert_eq!(summary.effects[0].status, "rejected");
}
