//! Combined hard-kill window with a late direct model round that issues two
//! of its own clicks while its stream is still open: the first click is
//! answered terminal Uncertain and the second is answered Uncertain when the
//! child is killed after the winner committed. Durable-only reopen keeps all
//! three receipts (winner Applied, late effect 1 Uncertain, late effect 2
//! Uncertain) with original attribution, reports one interrupted open model
//! request with no uncertain or abandoned pending descriptors, keeps only the
//! winner archive prefix, replays nothing on pause/resume, and a fresh
//! delivery starts one new click.
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::testing::ActScript, obs::EventKind};

#[test]
fn model_uncertain_uncertain_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MODEL_UNCERTAIN_UNCERTAIN_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, "combined-model-uncertain-uncertain", registry(), Some(streams.clone()), device.clone());
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(2);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late A is round 1 and stays open without committing.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let late = streams.0.lock().unwrap()[0].clone();
    assert!(late.send(TransportEvent::TextDelta("uncommitted-late".into())));

    // Winner B is a second overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 2);
    let winner = streams.0.lock().unwrap()[1].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |_| device.held_tickets().len() == 1);
    let winner_ticket = device.held_tickets()[0];
    assert!(device.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 23, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(2))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");
    assert_eq!(device.acts().len(), 1, "winner's applied click is the only action so far");

    // Late A submits two own clicks while its model stream remains open:
    // the first is answered Uncertain, the second is answered Uncertain.
    click_tool(&late, "late-click-1", 11, 21);
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1 && device.acts().len() == 2
    });
    let late_ticket_1 = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_ticket_1, "winner and first late click use distinct adapter tickets");
    assert!(device.answer_held(late_ticket_1, ActScript::uncertain("device answered the first late model click uncertain")), "answer first late held click as uncertain");
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.round == Some(1) && r.effect_id == 1 && r.outcome == DeviceOutcome::Uncertain)
    });

    click_tool(&late, "late-click-2", 12, 22);
    until(&mut host, NOW + 32, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1 && device.acts().len() == 3
            && h.device_receipts().count() == 3
            && h.device_receipts().any(|r| r.round == Some(1) && r.effect_id == 1 && r.outcome == DeviceOutcome::Uncertain)
            && h.device_receipts().any(|r| r.round == Some(1) && r.effect_id == 2 && r.outcome == DeviceOutcome::Pending)
    });
    let late_ticket_2 = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_ticket_2, "winner and second late click use distinct adapter tickets");
    assert!(
        device.answer_held(late_ticket_2, ActScript::uncertain("device answered the second late model click uncertain")),
        "answer second late held click as uncertain"
    );
    until(&mut host, NOW + 33, |h| {
        h.pending_device_effects() == 0 && device.held_tickets().is_empty()
            && h.device_receipts().count() == 3
            && h.device_receipts().any(|r| r.round == Some(1) && r.effect_id == 1 && r.outcome == DeviceOutcome::Uncertain)
            && h.device_receipts().any(|r| r.round == Some(1) && r.effect_id == 2 && r.outcome == DeviceOutcome::Uncertain)
    });
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && e.round == Some(1)),
        "late round is still open at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| e.round == Some(1)).map(|e| e.kind.to_string()).collect::<Vec<_>>()
    );
    host.step(NOW + 34);
    host.step(NOW + 35);
    let rev = host.checkpoint_now().expect("checkpoint during uncertain and uncertain late model clicks");
    assert!(rev >= 1);
    assert_eq!(host.pending_device_effects(), 0, "both late model clicks are terminal at the kill");
    assert!(device.held_tickets().is_empty(), "adapter holds no late ticket at the kill");
    assert_eq!(device.acts().len(), 3, "winner and both late clicks each reached the device once");
    assert!(!host.checkpoint_failed(), "checkpoint with winner archive and terminal late model clicks is valid");
    std::process::exit(74);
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

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(json!(rec.effect_id), raw["effect_id"], "effect id preserved");
    assert_eq!(json!(rec.invocation), raw["invocation"], "invocation stays None");
    assert_eq!(json!(rec.round), raw["round"], "round preserved");
}

#[test]
fn combined_winner_applied_and_late_model_uncertain_uncertain_hardkill_recovers_terminal_receipts_without_replay() {
    let dir = temp_dir("model-uncertain-uncertain");
    spawn_child("combined_model_uncertain_uncertain::model_uncertain_uncertain_worker", "HR_COMBINED_MODEL_UNCERTAIN_UNCERTAIN_DIR", &dir, ChildExit::HardKillWindow);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 3, "three durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(2)).expect("winner receipt persisted").clone();
    let raw_late_1 = raw_records.iter().find(|r| r["round"] == json!(1) && r["effect_id"] == json!(1)).expect("first late receipt persisted").clone();
    let raw_late_2 = raw_records.iter().find(|r| r["round"] == json!(1) && r["effect_id"] == json!(2)).expect("second late receipt persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_late_1["outcome"], json!("uncertain"), "first late click was answered Uncertain before the kill");
    assert_eq!(raw_late_2["outcome"], json!("uncertain"), "second late click was answered Uncertain before the kill");
    for raw in [&raw_winner, &raw_late_1, &raw_late_2] {
        assert!(raw["ticket"].as_u64().is_some());
        assert_eq!(raw["invocation"], serde_json::Value::Null);
        assert_eq!(raw["trigger"], raw_winner["trigger"], "all receipts belong to the single restored Trigger");
    }
    assert_ne!(raw_winner["ticket"], raw_late_1["ticket"]);
    assert_ne!(raw_late_1["ticket"], raw_late_2["ticket"]);
    assert_ne!(raw_winner["id"], raw_late_1["id"]);
    assert_ne!(raw_late_1["id"], raw_late_2["id"]);
    assert_eq!(raw_winner["id"]["session"], raw_late_1["id"]["session"], "same host lineage session");
    assert_eq!(raw_late_1["id"]["session"], raw_late_2["id"]["session"], "same host lineage session");
    let pending = &raw["payload"]["pending"];
    assert!(pending["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "granular open model_request covers the late round: {}", pending["model_rounds"]);
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty());
    assert!(pending["macro_invocations"].as_array().expect("durable macro_invocations").is_empty());
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert!(
        dispatches.iter().any(|d| d["kind"] == json!("model_request") && d["round"] == json!(1) && d["trigger"] == raw_late_2["trigger"]),
        "open late model request descriptor persisted: {dispatches:?}"
    );
    assert!(pending["device_effects"].as_array().expect("durable device_effects").is_empty(), "both late clicks are terminal, so no pending device_effect descriptor: {}", pending["device_effects"]);
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-model-uncertain-uncertain", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(report.restored_triggers.len(), 1, "single Trigger restored: {:?}", report.restored_triggers);
    let hc_t1 = report.restored_triggers.iter().find(|h| h.slot == t1.slot()).cloned().expect("Trigger restored in its slot");
    assert_eq!(report.restart_policy, "pause");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late"), "late uncommitted output is absent from restored archive prefix: {prefix}");

    assert_eq!(report.interrupted.len(), 1, "one interrupted open late model request: {report:?}");
    assert_eq!(report.interrupted[0].kind, "model_request");
    assert_eq!(report.interrupted[0].round, Some(1));
    assert_eq!(report.interrupted[0].round_root, Some(1));
    assert_eq!(report.interrupted[0].trigger, Some(hc_t1.clone()));
    assert!(report.abandoned.is_empty(), "no abandoned Program or macro item in this window: {report:?}");
    assert!(report.uncertain.is_empty(), "both late clicks are terminal, so no pending uncertain descriptor: {report:?}");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 3, "exactly winner applied + late terminal uncertain + late uncertain receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(2)).expect("winner record round2").clone();
    let late_1 = records.iter().find(|r| r.round == Some(1) && r.effect_id == 1).expect("late record effect1").clone();
    let late_2 = records.iter().find(|r| r.round == Some(1) && r.effect_id == 2).expect("late record effect2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_1.outcome, DeviceOutcome::Uncertain, "first late Uncertain receipt stays Uncertain on reopen");
    assert_eq!(late_2.outcome, DeviceOutcome::Uncertain, "second late Uncertain receipt stays Uncertain on reopen");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&late_1, &raw_late_1);
    assert_receipt_attribution(&late_2, &raw_late_2);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(late_1.trigger, hc_t1);
    assert_eq!(late_2.trigger, hc_t1);
    let old_session = winner_rec.id.session;
    assert_eq!(late_1.id.session, old_session);
    assert_eq!(late_2.id.session, old_session);
    assert_ne!(winner_rec.id, late_1.id);
    assert_ne!(late_1.id, late_2.id);
    assert_ne!(winner_rec.ticket, late_1.ticket);
    assert_ne!(late_1.ticket, late_2.ticket);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 3, "still exactly three receipts");

    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");

    // Fresh delivery: winner prefix only; one new click applies.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 4 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late"), "fresh request excludes late uncommitted text: {input}");
    let after: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(after.contains(rec), "old receipt remains queryable unchanged: {rec:?}");
    }
    let fresh = after.iter().find(|r| !records.contains(r)).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied);
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    assert_eq!(fresh.trigger, hc_t1);
    assert_eq!(fresh.invocation, None);
    assert_eq!(fresh.effect_id, 1);
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    assert_eq!(transport.requests().len(), 1, "old model work not replayed");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
