//! Two additional combined hard-kill windows around archive conflict refusal:
//! 1. winner B committed with an Applied click, late A Applied+Completed and
//!    actually refused by the archive conflict check (RoundAborted), then the
//!    process is killed: both Applied receipts survive, no pending descriptor
//!    or interrupted/uncertain/abandoned report item remains, and fresh
//!    delivery uses only the winner prefix with a new action session.
//! 2. winner B committed with an Applied click, late A Completed while its own
//!    device click is still Pending (unanswered), then the process is killed:
//!    reopen reports one Uncertain device_effect and one coarse model_round
//!    interruption for the same round, keeps winner Applied and late Uncertain
//!    attribution, excludes late text from the archive, and replays nothing.
use super::*;
use hyperreactor_kernel::{adapter::Ticket, checkpoint::DeviceOutcome, host::llm::ModelState, host::testing::ActScript, obs::EventKind, Handle};

fn open_combined(dir: &Path, device: Arc<RecordingDevice>, streams: Arc<Streams>) -> (Host, Handle) {
    let mut host = open_point(dir, "combined", registry(), Some(streams), device);
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(2);
    let t1 = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);
    (host, t1)
}

fn start_late_and_winner(
    host: &mut Host,
    device: &Arc<RecordingDevice>,
    streams: &Arc<Streams>,
) -> (EventSink, Ticket) {
    deliver_flow(host, NOW + 10);
    until(host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let late = streams.0.lock().unwrap()[0].clone();
    assert!(late.send(TransportEvent::TextDelta("uncommitted-late".into())));

    deliver_flow(host, NOW + 20);
    until(host, NOW + 21, |_| streams.0.lock().unwrap().len() == 2);
    let winner = streams.0.lock().unwrap()[1].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(host, NOW + 22, |_| device.held_tickets().len() == 1);
    let winner_ticket = device.held_tickets()[0];
    assert!(device.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(host, NOW + 23, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(2))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");
    assert_eq!(device.acts().len(), 1, "winner's applied click is the only action so far");
    (late, winner_ticket)
}

fn fresh_transport() -> Arc<ScriptedTransport> {
    Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]))
}

fn assert_two_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(2)).expect("winner receipt persisted").clone();
    let raw_late = raw_records.iter().find(|r| r["round"] == json!(1)).expect("late receipt persisted").clone();
    assert!(raw_winner["ticket"].as_u64().is_some(), "winner receipt has ticket: {raw_winner:?}");
    assert!(raw_late["ticket"].as_u64().is_some(), "late receipt has ticket: {raw_late:?}");
    assert_ne!(raw_winner["ticket"], raw_late["ticket"], "distinct adapter tickets");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_late["invocation"], serde_json::Value::Null);
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_late["effect_id"], json!(1), "late own effect id 1");
    assert_eq!(raw_winner["id"]["session"], raw_late["id"]["session"], "same host lineage session");
    assert_ne!(raw_winner["id"], raw_late["id"], "action ids differ by stream/call despite same local effect id");
    (raw_winner, raw_late)
}

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(rec.effect_id, 1);
    assert_eq!(rec.invocation, None);
}

fn check_fresh_delivery(host: &mut Host, t1: Handle, transport: &Arc<ScriptedTransport>, device: &Arc<RecordingDevice>, old: &[hyperreactor_kernel::checkpoint::DeviceRecord], old_session: u64) {
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == old.len() + 1 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late"), "fresh request excludes late text: {input}");
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), old.len() + 1, "old receipts retained plus one fresh receipt: {after:?}");
    for rec in old {
        assert!(after.contains(rec), "old receipt remains queryable unchanged: {rec:?}");
    }
    let fresh = after.iter().find(|r| !old.contains(r)).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    let restored = host.harness().resolve("T1").expect("stable restored Trigger label");
    assert_eq!(restored, t1);
}

#[test]
fn after_abort_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_AFTER_ABORT_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let (mut host, _t1) = open_combined(&dir, device.clone(), streams.clone());
    let (late, _winner_ticket) = start_late_and_winner(&mut host, &device, &streams);
    click_tool(&late, "late-click", 11, 21);
    until(&mut host, NOW + 30, |h| h.pending_device_effects() == 1 && device.held_tickets().len() == 1);
    let late_ticket = device.held_tickets()[0];
    assert!(device.answer_held(late_ticket, ActScript::applied()), "answer late held click as applied");
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });
    assert!(late.send(TransportEvent::Completed { usage: None }), "late model stream completes");
    host.step(NOW + 32);
    host.step(NOW + 33);
    // Third step runs commit(); the stale follow=true base is refused with an
    // archive conflict abort (round enters Draining), and the next step ends it.
    host.step(NOW + 34);
    host.step(NOW + 35);
    let events = host.bus().snapshot(0);
    let aborted = events.iter().find(|e| e.kind == EventKind::RoundAborted && e.round == Some(1)).expect("late round was aborted by archive conflict");
    let reason = aborted.data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("archive commit conflict") && reason.contains("stale archive commit"), "late abort names archive conflict: {reason}");
    assert!(!events.iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(1)), "late round never committed after conflict refusal");
    assert!(host.llm_rounds().is_empty(), "late round ended after the conflict abort: {:?}", host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>());
    assert_eq!(device.acts().len(), 2, "both applied clicks reached the device exactly once");
    assert_eq!(host.device_receipts().count(), 2, "both applied receipts remain queryable before kill");
    assert!(!host.checkpoint_failed(), "checkpoint after the conflict abort is valid");
    std::process::exit(74);
}

#[test]
fn completed_pending_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_COMPLETED_PENDING_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let (mut host, _t1) = open_combined(&dir, device.clone(), streams.clone());
    let (late, winner_ticket) = start_late_and_winner(&mut host, &device, &streams);
    click_tool(&late, "late-click", 11, 21);
    until(&mut host, NOW + 30, |h| h.pending_device_effects() == 1 && device.held_tickets().len() == 1);
    let late_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_ticket, "winner and late clicks use distinct adapter tickets");
    // The late stream completes while its own device click is still Pending
    // and unanswered; the adapter keeps holding the ticket at the kill.
    assert!(late.send(TransportEvent::Completed { usage: None }), "late stream completes while click pending");
    host.step(NOW + 32);
    assert!(
        host.llm_rounds().iter().any(|r| r.id.get() == 1 && r.state == ModelState::Draining),
        "late Completed round drains with its pending click: {:?}",
        host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
    );
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && e.round == Some(1)),
        "late round is still open at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| e.round == Some(1)).map(|e| e.kind.to_string()).collect::<Vec<_>>()
    );
    assert_eq!(host.pending_device_effects(), 1, "late click is still pending");
    assert_eq!(device.held_tickets().len(), 1, "late adapter ticket is still held");
    assert!(!host.checkpoint_failed(), "checkpoint with pending late click and Completed stream is valid");
    std::process::exit(74);
}

#[test]
fn combined_winner_and_late_conflict_abort_hardkill_keeps_receipts_and_reports_no_pending_work() {
    let dir = temp_dir("after-abort");
    spawn_child("combined_recovery_edges::after_abort_worker", "HR_COMBINED_AFTER_ABORT_DIR", &dir, ChildExit::HardKillWindow);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_late) = assert_two_raw_receipts(&raw);
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_late["outcome"], json!("applied"));
    assert!(raw["payload"]["pending"]["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "ended aborted round leaves no coarse pending model_round: {}", raw["payload"]["pending"]["model_rounds"]);
    let raw_dispatches = raw["payload"]["pending"]["dispatches"].as_array().expect("durable dispatches");
    assert!(raw_dispatches.iter().all(|d| d["kind"] != "model_request"), "no granular model_request remains after abort: {raw_dispatches:?}");
    assert!(raw["payload"]["pending"]["device_effects"].as_array().expect("durable device_effects").is_empty(), "no pending device descriptor remains");
    assert!(raw["payload"]["pending"]["step_write_ahead"].is_null(), "normal end-of-step checkpoint has no step write-ahead marker");

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late"), "refused late output is absent from restored archive prefix: {prefix}");
    assert!(report.abandoned.is_empty() && report.uncertain.is_empty() && report.interrupted.is_empty(), "ended aborted round and settled receipts leave no pending report item: {report:?}");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner + late applied receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(2)).expect("winner applied record round2").clone();
    let late_rec = records.iter().find(|r| r.round == Some(1)).expect("late applied record round1").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_rec.outcome, DeviceOutcome::Applied, "aborted late receipt keeps Applied after restart");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&late_rec, &raw_late);
    assert_eq!(winner_rec.trigger, report.restored_triggers[0]);
    let old_session = winner_rec.id.session;
    assert_eq!(late_rec.id.session, old_session);
    assert_ne!(winner_rec.id, late_rec.id);
    assert_ne!(winner_rec.ticket, late_rec.ticket);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused recovery ignores new delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 2, "still exactly winner+late receipts");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    check_fresh_delivery(&mut host, t1, &transport, &device, &[winner_rec, late_rec], old_session);
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn combined_winner_applied_and_late_completed_with_pending_device_effect_hardkill_reports_uncertain_and_coarse_model_round_once() {
    let dir = temp_dir("completed-pending");
    spawn_child("combined_recovery_edges::completed_pending_worker", "HR_COMBINED_COMPLETED_PENDING_DIR", &dir, ChildExit::HardKillWindow);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_late) = assert_two_raw_receipts(&raw);
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_late["outcome"], json!("pending"));
    let raw_models = raw["payload"]["pending"]["model_rounds"].as_array().expect("durable model_rounds");
    assert_eq!(raw_models.len(), 1, "one coarse pending model round at the kill: {raw_models:?}");
    assert_eq!(raw_models[0]["kind"], json!("model_round"));
    assert_eq!(raw_models[0]["id"], json!("round:1"));
    assert_eq!(raw_models[0]["round"], json!(1));
    assert_eq!(raw_models[0]["round_root"], json!(1));
    assert_eq!(raw_models[0]["epoch"], json!(1));
    assert!(raw_models[0]["trigger"].is_object(), "coarse model_round carries trigger attribution: {raw_models:?}");
    let raw_dispatches = raw["payload"]["pending"]["dispatches"].as_array().expect("durable dispatches");
    assert!(raw_dispatches.iter().all(|d| d["kind"] != "model_request"), "completed stream cleared its model_request descriptor: {raw_dispatches:?}");
    let raw_effects = raw["payload"]["pending"]["device_effects"].as_array().expect("durable device_effects");
    assert_eq!(raw_effects.len(), 1, "one pending device_effect descriptor for the held late click: {raw_effects:?}");
    assert_eq!(raw_effects[0]["kind"], json!("device_effect"));
    assert_eq!(raw_effects[0]["round"], json!(1));
    assert_eq!(raw_effects[0]["round_root"], json!(1));
    assert_eq!(raw_effects[0]["epoch"], json!(1));
    assert!(raw_effects[0]["trigger"].is_object(), "pending device_effect carries trigger attribution: {raw_effects:?}");

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late"), "late completed output is absent from restored archive prefix: {prefix}");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner applied + late uncertain receipt: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(2)).expect("winner applied record round2").clone();
    let late_rec = records.iter().find(|r| r.round == Some(1)).expect("late recovered record round1").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_rec.outcome, DeviceOutcome::Uncertain, "Pending late receipt becomes Uncertain after restart");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&late_rec, &raw_late);
    assert_eq!(winner_rec.trigger, report.restored_triggers[0]);
    let old_session = winner_rec.id.session;
    assert_eq!(late_rec.id.session, old_session);
    assert_ne!(winner_rec.id, late_rec.id);
    assert_ne!(winner_rec.ticket, late_rec.ticket);

    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert_eq!(report.uncertain.len(), 1, "only the late pending device effect is uncertain: {report:?}");
    let uncertain = &report.uncertain[0];
    assert_eq!(uncertain.kind, "device_effect");
    assert_eq!(uncertain.round, Some(1));
    assert_eq!(uncertain.round_root, Some(1));
    assert_eq!(uncertain.epoch, Some(1));
    assert_eq!(uncertain.trigger, Some(report.restored_triggers[0].clone()));
    assert_eq!(report.interrupted.len(), 1, "only the completed late model round is interrupted: {report:?}");
    let interrupted = &report.interrupted[0];
    assert_eq!(interrupted.kind, "model_round", "coarse model_round descriptor, not granular model_request: {interrupted:?}");
    assert_eq!(interrupted.id, "round:1");
    assert_eq!(interrupted.round, Some(1));
    assert_eq!(interrupted.round_root, Some(1));
    assert_eq!(interrupted.epoch, Some(1));
    assert_eq!(interrupted.trigger, Some(report.restored_triggers[0].clone()));
    let pending_items: Vec<_> = report.interrupted.iter().chain(report.abandoned.iter()).chain(report.uncertain.iter()).collect();
    let mut keys: Vec<_> = pending_items.iter().map(|i| (i.kind.clone(), i.id.clone())).collect();
    let total = keys.len(); keys.sort(); keys.dedup();
    assert_eq!(keys.len(), total, "every recovery descriptor listed at most once: {report:?}");

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused recovery ignores new delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 2, "still exactly winner+late receipts");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    check_fresh_delivery(&mut host, t1, &transport, &device, &[winner_rec, late_rec], old_session);
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
