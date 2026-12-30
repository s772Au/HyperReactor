//! Combined hard-kill window with a late local Program round whose click is
//! already Applied while the Program body is still running:
//! winner B (model) Applied + archive committed; a second Trigger's Program
//! round sends its own click, the adapter answers Applied, and the Program
//! body keeps running (blocked after its effect) when the child is killed.
//! Durable-only reopen keeps both Applied receipts with their original
//! attribution, reports one abandoned program_request and no uncertain or
//! interrupted work, keeps only the winner archive prefix, replays nothing on
//! pause/resume, and fresh deliveries start new model and Program actions.
use super::*;
use hyperreactor_kernel::{Handle, checkpoint::DeviceOutcome, obs::EventKind};

fn program_limits() -> Limits {
    Limits {
        concurrency: 2.try_into().unwrap(),
        pending_per_trigger: 4.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

fn click_registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 }).map_err(|error| format!("{error:?}"))?;
        Ok(())
    });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(90, program_limits()).entry(EntrySpec {
        name: "run".into(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
    registry
}

fn sleepy_click_registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 }).map_err(|error| format!("{error:?}"))?;
        // Keep the Program round alive after its click was Applied; the child
        // exits at the checkpoint and the sleeping worker dies with it.
        std::thread::sleep(Duration::from_secs(30));
        Ok(())
    });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(90, program_limits()).entry(EntrySpec {
        name: "run".into(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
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

fn open_combined_program(dir: &Path, device: Arc<RecordingDevice>, streams: Arc<Streams>, registry: ProgramRegistry) -> (Host, Handle, Handle) {
    let mut host = open_point(dir, "combined-program-applied", registry, Some(streams), device);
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
fn program_applied_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_PROGRAM_APPLIED_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    let streams = Arc::new(Streams::default());
    let (mut host, _t1, _t2) = open_combined_program(&dir, device.clone(), streams.clone(), sleepy_click_registry());

    // Winner model round 1: commit its output and apply its click.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let winner = streams.0.lock().unwrap()[0].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 12, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(1))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");

    // Late local Program round 2: its click is Applied but the Program body
    // keeps running, so the round is still active when the child is killed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 20), 1);
    until(&mut host, NOW + 21, |h| {
        h.programs_busy() && device.acts().len() == 2
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2))
    });
    assert!(
        host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundStarted && e.round == Some(2)),
        "late Program round started"
    );
    assert_eq!(host.device_receipts().count(), 2, "winner Applied plus late Program Applied are queryable");
    assert_eq!(host.pending_device_effects(), 0, "Program click settled before the kill");
    host.step(NOW + 22);
    host.step(NOW + 23);
    assert!(host.programs_busy(), "late Program body is still running at the kill");
    let rev = host.checkpoint_now().expect("checkpoint while late Program click is Applied and its round is unfinished");
    assert!(rev >= 1);
    assert_eq!(device.acts().len(), 2, "winner and Program clicks each reached the device once");
    assert!(!host.checkpoint_failed(), "checkpoint with winner archive and applied Program receipt is valid");
    std::process::exit(74);
}

fn assert_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(1)).expect("winner receipt persisted").clone();
    let raw_program = raw_records.iter().find(|r| r["round"] == json!(2)).expect("Program receipt persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_program["outcome"], json!("applied"), "late Program click was Applied before the kill");
    assert!(raw_winner["ticket"].as_u64().is_some() && raw_program["ticket"].as_u64().is_some());
    assert_ne!(raw_winner["ticket"], raw_program["ticket"], "distinct adapter tickets");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_program["invocation"], serde_json::Value::Null);
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_program["effect_id"], json!(1), "Program own effect id 1");
    assert_eq!(raw_winner["id"]["session"], raw_program["id"]["session"], "same host lineage session");
    assert_ne!(raw_winner["id"], raw_program["id"], "action ids differ by stream");
    let pending = &raw["payload"]["pending"];
    assert!(pending["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "no model round pending: {}", pending["model_rounds"]);
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty(), "active program_request covers the unfinished Program round: {}", pending["program_invocations"]);
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert!(
        dispatches.iter().any(|d| d["kind"] == json!("program_request") && d["round"] == json!(2)),
        "late Program request descriptor persisted: {dispatches:?}"
    );
    assert!(
        pending["device_effects"].as_array().expect("durable device_effects").is_empty(),
        "no pending device descriptor remains after the Program click applied: {}",
        pending["device_effects"]
    );
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");
    (raw_winner, raw_program)
}

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(rec.effect_id, 1);
    assert_eq!(rec.invocation, None);
}

#[test]
fn combined_winner_committed_and_late_program_click_applied_unfinished_hardkill_recovers_both_applied_without_replay() {
    let dir = temp_dir("program-applied");
    spawn_child("combined_program_applied::program_applied_worker", "HR_COMBINED_PROGRAM_APPLIED_DIR", &dir, ChildExit::HardKillWindow);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_program) = assert_raw_receipts(&raw);

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-program-applied", click_registry(), Some(transport.clone()), device.clone());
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

    assert_eq!(report.interrupted.len(), 0, "no model interruption in this window: {report:?}");
    assert_eq!(report.abandoned.len(), 1, "one abandoned Program request: {report:?}");
    assert_eq!(report.abandoned[0].kind, "program_request");
    assert_eq!(report.abandoned[0].round, Some(2));
    assert_eq!(report.abandoned[0].trigger, Some(hc_t2.clone()), "Program request attributed to T2");
    assert_eq!(report.uncertain.len(), 0, "both applied receipts are known outcomes: {report:?}");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner applied + Program applied receipt: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(1)).expect("winner record round1").clone();
    let program_rec = records.iter().find(|r| r.round == Some(2)).expect("Program record round2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(program_rec.outcome, DeviceOutcome::Applied, "late Program Applied receipt stays Applied on reopen");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&program_rec, &raw_program);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(program_rec.trigger, hc_t2);
    let old_session = winner_rec.id.session;
    assert_eq!(program_rec.id.session, old_session);
    assert_ne!(winner_rec.id, program_rec.id);
    assert_ne!(winner_rec.ticket, program_rec.ticket);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert!(!host.programs_busy(), "no old Program body restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused winner Trigger ignores delivery");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 50_500), 0, "paused Program Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 2, "still exactly winner+Program receipts");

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

    // Fresh Program delivery: only a new click executes; the old applied click is not replayed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 70_000), 1, "resumed Program Trigger accepts new delivery");
    wait_until(&mut host, NOW + 71_000, |h| {
        device.acts().len() == 2 && !h.programs_busy() && h.rounds().is_empty()
            && h.device_receipts().count() == 4
    }, "fresh Program delivery settles with one new applied click");
    let final_records: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(final_records.contains(rec), "old receipt remains queryable after fresh Program work: {rec:?}");
    }
    let fresh_program = final_records.iter().find(|r| !after_model.contains(r)).expect("new Program receipt distinct");
    assert_eq!(fresh_program.outcome, DeviceOutcome::Applied);
    assert_eq!(fresh_program.trigger, hc_t2);
    assert!(fresh_program.id.session > old_session);
    assert_ne!(fresh_program.id, fresh_model.id);
    assert_eq!(device.acts().len(), 2, "one fresh model click and one fresh Program click only");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
