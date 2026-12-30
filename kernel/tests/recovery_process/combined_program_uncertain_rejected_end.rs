//! Combined hard-kill window with a late local Program round whose two
//! clicks are both terminal before the kill: the first click is answered
//! Uncertain and the second is answered Rejected, and the Program round ends
//! failed and clears pending descriptors:
//! winner B (model) Applied + archive committed; a second Trigger's Program
//! round runs its first click Uncertain and its second click Rejected; the
//! Program runner ends the round failed and clears pending descriptors, then
//! the child exits 74. Durable-only reopen keeps the winner Applied and both
//! Program terminal receipts (effect 1 Uncertain, effect 2 Rejected) with original
//! attribution, reports no interrupted/uncertain/abandoned work, keeps only the
//! winner archive prefix, replays nothing on pause/resume, and fresh deliveries
//! start new model and Program actions.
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

fn two_click_registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 }).map_err(|error| format!("{error:?}"))?;
        ctx.act(Action::Click { x: 32, y: 43 }).map_err(|error| format!("{error:?}"))?;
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
    let mut host = open_point(dir, "combined-program-uncertain-rejected-end", registry, Some(streams), device);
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
fn program_uncertain_rejected_end_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_PROGRAM_UNCERTAIN_REJECTED_END_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.script([
        hyperreactor_kernel::host::testing::ActScript::applied(),
        hyperreactor_kernel::host::testing::ActScript::uncertain("device answered the first Program click uncertain"),
        hyperreactor_kernel::host::testing::ActScript::rejected("device rejected the second Program click"),
    ]);
    let streams = Arc::new(Streams::default());
    let (mut host, _t1, _t2) = open_combined_program(&dir, device.clone(), streams.clone(), two_click_registry());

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

    // Late local Program round 2: its first click is Uncertain and its second
    // click is Rejected; the Program runner ends the round failed, clearing
    // pending descriptors before the kill.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 20), 1);
    until(&mut host, NOW + 21, |h| {
        !h.programs_busy()
            && device.acts().len() == 3
            && h.device_receipts().count() == 3
            && h.device_receipts().any(|r| r.round == Some(2) && r.effect_id == 1 && r.outcome == DeviceOutcome::Uncertain)
            && h.device_receipts().any(|r| r.round == Some(2) && r.effect_id == 2 && r.outcome == DeviceOutcome::Rejected)
            && h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundFinished && e.round == Some(2))
    });
    assert!(
        host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundStarted && e.round == Some(2)),
        "late Program round started"
    );
    assert_eq!(host.pending_device_effects(), 0, "both Program clicks settled before the kill");
    assert!(
        !host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(2)),
        "late Program round never commits"
    );
    assert!(
        !host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundAborted && e.round == Some(2)),
        "uncertain first click ends the Program round failed rather than aborting"
    );
    host.step(NOW + 22);
    host.step(NOW + 23);
    let rev = host.checkpoint_now().expect("checkpoint after uncertain and rejected Program clicks ended failed");
    assert!(rev >= 1);
    assert_eq!(device.acts().len(), 3, "winner and both Program clicks each reached the device once");
    assert!(!host.checkpoint_failed(), "checkpoint with winner archive and uncertain/rejected Program receipts is valid");
    std::process::exit(74);
}

fn assert_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 3, "three durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(1)).expect("winner receipt persisted").clone();
    let raw_program_1 = raw_records.iter().find(|r| r["round"] == json!(2) && r["effect_id"] == json!(1)).expect("first Program receipt persisted").clone();
    let raw_program_2 = raw_records.iter().find(|r| r["round"] == json!(2) && r["effect_id"] == json!(2)).expect("second Program receipt persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_program_1["outcome"], json!("uncertain"), "first Program click was answered Uncertain before the kill");
    assert_eq!(raw_program_2["outcome"], json!("rejected"), "second Program click was answered Rejected before the kill");
    for raw in [&raw_winner, &raw_program_1, &raw_program_2] {
        assert!(raw["ticket"].as_u64().is_some());
        assert_eq!(raw["invocation"], serde_json::Value::Null);
    }
    assert_ne!(raw_winner["ticket"], raw_program_1["ticket"], "distinct adapter tickets");
    assert_ne!(raw_program_1["ticket"], raw_program_2["ticket"], "distinct Program tickets");
    assert_ne!(raw_winner["id"], raw_program_1["id"]);
    assert_ne!(raw_program_1["id"], raw_program_2["id"]);
    assert_eq!(raw_winner["id"]["session"], raw_program_1["id"]["session"], "same host lineage session");
    assert_eq!(raw_program_1["id"]["session"], raw_program_2["id"]["session"], "same host lineage session");
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_program_1["effect_id"], json!(1), "first Program action uses effect id 1");
    assert_eq!(raw_program_2["effect_id"], json!(2), "second Program action uses effect id 2");
    let pending = &raw["payload"]["pending"];
    assert!(pending["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "no model round pending: {}", pending["model_rounds"]);
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty(), "finished Program round leaves no coarse program invocation pending: {}", pending["program_invocations"]);
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert!(
        dispatches.is_empty(),
        "finished failed Program round leaves no pending dispatch descriptor: {dispatches:?}"
    );
    assert!(
        pending["device_effects"].as_array().expect("durable device_effects").is_empty(),
        "both Program clicks are terminal, so no pending device descriptor: {}",
        pending["device_effects"]
    );
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");
    (raw_winner, raw_program_1, raw_program_2)
}

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(json!(rec.effect_id), raw["effect_id"], "effect id preserved");
    assert_eq!(rec.invocation, None);
    assert_eq!(json!(rec.round), raw["round"], "round preserved");
}

#[test]
fn combined_winner_committed_and_late_uncertain_rejected_program_end_hardkill_recovers_terminal_receipts_without_replay() {
    let dir = temp_dir("program-uncertain-rejected-end");
    spawn_child("combined_program_uncertain_rejected_end::program_uncertain_rejected_end_worker", "HR_COMBINED_PROGRAM_UNCERTAIN_REJECTED_END_DIR", &dir, ChildExit::HardKillWindow);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_program_1, raw_program_2) = assert_raw_receipts(&raw);

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-program-uncertain-rejected-end", two_click_registry(), Some(transport.clone()), device.clone());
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
    assert!(report.abandoned.is_empty(), "finished failed Program round leaves no abandoned request: {report:?}");
    assert!(report.uncertain.is_empty(), "terminal Program receipts are known outcomes: {report:?}");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 3, "exactly winner applied + Program uncertain + Program rejected receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(1)).expect("winner record round1").clone();
    let program_1 = records.iter().find(|r| r.round == Some(2) && r.effect_id == 1).expect("Program record effect1").clone();
    let program_2 = records.iter().find(|r| r.round == Some(2) && r.effect_id == 2).expect("Program record effect2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(program_1.outcome, DeviceOutcome::Uncertain, "first Program Uncertain receipt stays Uncertain on reopen");
    assert_eq!(program_2.outcome, DeviceOutcome::Rejected, "second Program Rejected receipt stays Rejected on reopen");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&program_1, &raw_program_1);
    assert_receipt_attribution(&program_2, &raw_program_2);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(program_1.trigger, hc_t2);
    assert_eq!(program_2.trigger, hc_t2);
    let old_session = winner_rec.id.session;
    assert_eq!(program_1.id.session, old_session);
    assert_eq!(program_2.id.session, old_session);
    assert_ne!(winner_rec.id, program_1.id);
    assert_ne!(program_1.id, program_2.id);
    assert_ne!(winner_rec.ticket, program_1.ticket);
    assert_ne!(program_1.ticket, program_2.ticket);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert!(!host.programs_busy(), "no old Program body restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused winner Trigger ignores delivery");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 50_500), 0, "paused Program Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 3, "still exactly winner+Program receipts");

    host.resume_recovered(t1).unwrap();
    host.resume_recovered(t2).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");

    // Fresh model delivery: winner prefix is kept and only the new click applies.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed winner Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 4 && device.acts().len() == 1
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

    // Fresh Program delivery: two new clicks execute; neither old terminal click is replayed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "go".into() }, NOW + 70_000), 1, "resumed Program Trigger accepts new delivery");
    wait_until(&mut host, NOW + 71_000, |h| {
        device.acts().len() == 3 && !h.programs_busy() && h.rounds().is_empty()
            && h.device_receipts().count() == 6
    }, "fresh Program delivery settles with two new applied clicks");
    let final_records: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(final_records.contains(rec), "old receipt remains queryable after fresh Program work: {rec:?}");
    }
    let fresh_program: Vec<_> = final_records.iter().filter(|r| !after_model.contains(r)).collect();
    assert_eq!(fresh_program.len(), 2, "two fresh Program receipts: {fresh_program:?}");
    for rec in &fresh_program {
        assert_eq!(rec.outcome, DeviceOutcome::Applied);
        assert_eq!(rec.trigger, hc_t2);
        assert!(rec.id.session > old_session);
        assert_ne!(rec.id, fresh_model.id);
    }
    assert_ne!(fresh_program[0].id, fresh_program[1].id);
    assert_ne!(fresh_program[0].ticket, fresh_program[1].ticket);
    assert_eq!(device.acts().len(), 3, "one fresh model click and two fresh Program clicks only");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
