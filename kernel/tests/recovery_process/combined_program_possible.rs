//! Combined hard-kill window where a late local Program round's click reaches
//! the device adapter but the child exits inside send before the Host receives
//! a ticket, after the winner model round committed and archived its output.
//! Durable-only reopen keeps the winner Applied receipt and the Program
//! Possible pre-dispatch record, reports one abandoned program_request and one
//! uncertain device_request, keeps only the winner archive prefix, replays
//! nothing on pause/resume, and fresh deliveries start new model and Program
//! actions.
use super::*;
use hyperreactor_kernel::{
    Handle,
    adapter::{Caps, Device, DeviceMessage, DeviceRequest, Ticket},
    checkpoint::DeviceOutcome,
    host::testing::ActScript,
    obs::EventKind,
};

struct CutProgram {
    device: Arc<RecordingDevice>,
    at: usize,
}
impl Device for CutProgram {
    fn send(&self, req: DeviceRequest, now: u64) -> Ticket {
        let act = matches!(req, DeviceRequest::Act(_));
        let ticket = self.device.send(req, now);
        // The adapter accepted the request, but the bridge has neither the
        // ticket nor a receipt. No checkpoint_after_step or Host drop runs.
        if act && self.device.acts().len() == self.at {
            std::process::exit(73);
        }
        ticket
    }
    fn poll(&self) -> Vec<DeviceMessage> { self.device.poll() }
    fn cancel(&self, t: &[Ticket]) { self.device.cancel(t) }
    fn estop(&self, s: &str) { self.device.estop(s) }
    fn caps(&self) -> Caps { self.device.caps() }
}

fn click_registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 }).map_err(|error| format!("{error:?}"))?;
        Ok(())
    });
    let limits = Limits {
        concurrency: 2.try_into().unwrap(),
        pending_per_trigger: 4.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    };
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(90, limits).entry(EntrySpec {
            name: "run".into(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        }),
    );
    registry
}

fn click_program_trigger() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "go".into() });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef { id: 90, version: None, function: "run".into() });
    c.limits.max_fires = Some(8);
    c.limits.expires_at_us = Some(NOW + 500_000_000);
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

fn open_combined_program(dir: &Path, device: Arc<dyn Device + Send + Sync>, streams: Arc<Streams>) -> (Host, Handle, Handle) {
    let mut host = open_point(dir, "combined-program-possible", click_registry(), Some(streams), device);
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(2);
    let t1 = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    let t2 = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(click_program_trigger()), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);
    (host, t1, t2)
}

fn fresh_transport() -> Arc<ScriptedTransport> {
    Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone {
            call_id: "fresh-click".into(),
            name: "click".into(),
            arguments: r#"{"x":31,"y":41}"#.into(),
        }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]))
}

#[test]
fn program_possible_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_PROGRAM_POSSIBLE_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let observer = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    observer.hold_acts(true);
    let device: Arc<dyn Device + Send + Sync> = Arc::new(CutProgram { device: observer.clone(), at: 2 });
    let streams = Arc::new(Streams::default());
    let (mut host, _t1, _t2) = open_combined_program(&dir, device, streams.clone());

    // Winner model round 1: commit its output and apply its held click.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let winner = streams.0.lock().unwrap()[0].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 12, |_| observer.held_tickets().len() == 1);
    let winner_ticket = observer.held_tickets()[0];
    assert!(observer.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 13, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(1))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");

    // Late local Program round 2: its click reaches the adapter and the child
    // exits inside send before the Host receives a ticket.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 20), 1);
    host.step(NOW + 21);
    host.step(NOW + 22);
    panic!("Program dispatch did not exit inside send");
}

fn assert_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(1)).expect("winner receipt persisted").clone();
    let raw_program = raw_records.iter().find(|r| r["round"] == json!(2)).expect("Program pre-dispatch record persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_program["outcome"], json!("possible"), "Program record is the conservative pre-dispatch Possible entry");
    assert!(raw_winner["ticket"].as_u64().is_some(), "winner receipt has its ticket");
    assert!(raw_program["ticket"].is_null(), "Program Possible record has no ticket: {raw_program:?}");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_program["invocation"], serde_json::Value::Null);
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_program["effect_id"], json!(1), "Program own effect id 1");
    assert_eq!(raw_winner["id"]["session"], raw_program["id"]["session"], "same host lineage session");
    assert_ne!(raw_winner["id"], raw_program["id"], "action ids differ by stream");
    assert_ne!(raw_winner["trigger"], raw_program["trigger"], "Program belongs to the second Trigger");
    let pending = &raw["payload"]["pending"];
    assert!(pending["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "no model round pending: {}", pending["model_rounds"]);
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty(), "active program_request covers the coarse Program round: {}", pending["program_invocations"]);
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert!(
        dispatches.iter().any(|d| d["kind"] == json!("program_request") && d["round"] == json!(2) && d["trigger"] == raw_program["trigger"]),
        "late Program request descriptor persisted: {dispatches:?}"
    );
    assert!(
        dispatches.iter().any(|d| d["kind"] == json!("device_request") && d["round"] == json!(2) && d["trigger"] == raw_program["trigger"]),
        "pre-dispatch device_request descriptor persisted: {dispatches:?}"
    );
    assert!(pending["device_effects"].as_array().expect("durable device_effects").is_empty(), "no ticket was received, so no device_effect pending descriptor: {}", pending["device_effects"]);
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");
    (raw_winner, raw_program)
}

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(rec.effect_id, 1);
    assert_eq!(rec.invocation, None);
    assert_eq!(json!(rec.round), raw["round"], "round preserved");
}

#[test]
fn combined_winner_applied_and_late_program_predispatch_hardkill_recovers_possible_without_replay() {
    let dir = temp_dir("program-possible");
    spawn_child("combined_program_possible::program_possible_worker", "HR_COMBINED_PROGRAM_POSSIBLE_DIR", &dir, ChildExit::InsideProgramSend);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_program) = assert_raw_receipts(&raw);

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-program-possible", click_registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored winner Trigger label");
    let t2 = host.harness().resolve("T2").expect("stable restored Program Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(report.restored_triggers.len(), 2, "both triggers restored: {:?}", report.restored_triggers);
    let hc_t1 = report.restored_triggers.iter().find(|h| h.slot == t1.slot()).cloned().expect("winner Trigger restored in its slot");
    let hc_t2 = report.restored_triggers.iter().find(|h| h.slot == t2.slot()).cloned().expect("Program Trigger restored in its slot");
    assert_eq!(report.restart_policy, "pause");
    for handle in [t1, t2] {
        assert_eq!(host.kernel().state(handle).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");
    }
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");

    assert!(report.interrupted.is_empty(), "no interrupted model request in this window: {report:?}");
    assert_eq!(report.abandoned.len(), 1, "one abandoned Program request: {report:?}");
    assert_eq!(report.abandoned[0].kind, "program_request");
    assert_eq!(report.abandoned[0].round, Some(2));
    assert_eq!(report.abandoned[0].trigger, Some(hc_t2.clone()), "Program request attributed to T2");
    assert_eq!(report.uncertain.len(), 1, "one uncertain pre-dispatch device_request: {report:?}");
    assert_eq!(report.uncertain[0].kind, "device_request");
    assert_eq!(report.uncertain[0].round, Some(2));
    assert_eq!(report.uncertain[0].trigger, Some(hc_t2.clone()), "device_request attributed to T2");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner applied + Program possible records: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(1)).expect("winner record round1").clone();
    let program_rec = records.iter().find(|r| r.round == Some(2)).expect("Program record round2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(program_rec.outcome, DeviceOutcome::Possible, "pre-dispatch Program record stays Possible after reopen");
    assert_eq!(program_rec.ticket, None, "Possible record never received a ticket");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&program_rec, &raw_program);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(program_rec.trigger, hc_t2);
    let old_session = winner_rec.id.session;
    assert_eq!(program_rec.id.session, old_session);
    assert_ne!(winner_rec.id, program_rec.id);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused winner Trigger ignores delivery");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 50_500), 0, "paused Program Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 2, "still exactly two receipts");

    host.resume_recovered(t1).unwrap();
    host.resume_recovered(t2).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");

    // Fresh model delivery: winner prefix is kept and only the new click applies.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed winner Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 3 && device.acts().len() == 1
    }, "fresh model delivery settles with one new applied click");
    let requests = transport.requests();
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    let after_model: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(after_model.contains(rec), "old receipt remains queryable unchanged: {rec:?}");
    }
    let fresh_model = after_model.iter().find(|r| !records.contains(r)).expect("new model receipt distinct from old actions");
    assert_eq!(fresh_model.outcome, DeviceOutcome::Applied);
    assert!(fresh_model.id.session > old_session, "new action_id.session > old lineage session");
    assert_eq!(fresh_model.trigger, hc_t1);
    assert_eq!(fresh_model.invocation, None);

    // Fresh Program delivery: one new click applies; the old pre-dispatch
    // candidate is not replayed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 70_000), 1, "resumed Program Trigger accepts new delivery");
    wait_until(&mut host, NOW + 71_000, |h| {
        device.acts().len() == 2 && h.device_receipts().count() == 4 && !h.programs_busy()
            && h.rounds().is_empty() && h.llm_rounds().is_empty()
    }, "fresh Program delivery settles with one new applied click");
    let final_records: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(final_records.contains(rec), "old receipt remains queryable after fresh Program work: {rec:?}");
    }
    let fresh_program: Vec<_> = final_records.iter().filter(|r| !after_model.contains(r)).collect();
    assert_eq!(fresh_program.len(), 1, "one fresh Program receipt: {fresh_program:?}");
    let fresh_program = fresh_program[0];
    assert_eq!(fresh_program.outcome, DeviceOutcome::Applied);
    assert_eq!(fresh_program.trigger, hc_t2);
    assert_eq!(fresh_program.invocation, None);
    assert!(fresh_program.id.session > old_session);
    assert_ne!(fresh_program.id, fresh_model.id);
    assert_eq!(device.acts().len(), 2, "one fresh model click and one fresh Program click only");
    assert_eq!(transport.requests().len(), 1, "Program deliveries issue no model request");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
