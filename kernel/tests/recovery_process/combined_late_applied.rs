//! Combined hard-kill regression: winner B's device effect is Applied and its
//! archive branch is durably committed, then late round A also has an Applied
//! device receipt while its model stream is still open (unaborted). Kill the
//! child after both receipts are durable; reopen only durable files: both
//! receipts stay Applied with original attribution, no Uncertain descriptor is
//! invented, the open late model request is reported once, the winner prefix
//! survives, nothing is replayed, and a fresh delivery gets only the winner
//! prefix plus a new action id.
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::testing::ActScript, obs::EventKind};

#[test]
fn hard_kill_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_LATE_APPLIED_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, "combined", registry(), Some(streams.clone()), device.clone());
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

    // Late A submits its own click while its model stream remains open. The
    // adapter holds it briefly, then reports Applied; no Completion or Abort
    // is delivered before the kill.
    click_tool(&late, "late-click", 11, 21);
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_ticket, "winner and late clicks use distinct adapter tickets");
    assert!(device.answer_held(late_ticket, ActScript::applied()), "answer late held click as applied");
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });
    // One more normal step ensures the end-of-step checkpoint includes both
    // Applied receipts; the late round still has not committed or aborted.
    host.step(NOW + 32);
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && e.round == Some(1)),
        "late round is still open at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| e.round == Some(1)).map(|e| e.kind.to_string()).collect::<Vec<_>>()
    );
    assert_eq!(device.acts().len(), 2, "both applied clicks reached the device exactly once");
    assert!(!host.checkpoint_failed(), "checkpoint with both Applied receipts is valid");
    // Exit without Drop/final flush or receipt: real hard kill after a normal
    // end-of-step write-ahead checkpoint containing both applied receipts.
    std::process::exit(74);
}

#[test]
fn combined_winner_applied_and_late_applied_unaborted_hardkill_recovers_both_receipts_without_uncertain_or_replay() {
    let dir = std::env::temp_dir().join(format!(
        "hr-combined-late-applied-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "combined_late_applied::hard_kill_worker", "--nocapture"])
        .env("HR_COMBINED_LATE_APPLIED_DIR", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn().expect("spawn combined late-applied child");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() { break status; }
        if Instant::now() > deadline { let _ = child.kill(); let out = child.wait_with_output().unwrap(); panic!("combined late-applied worker timeout: {}", String::from_utf8_lossy(&out.stderr)); }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.code() != Some(74) {
        let out = child.wait_with_output().unwrap();
        panic!("combined late-applied worker did not reach the hard-kill window: {status}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(dir.join("state.json.lock").exists(), "hard-killed child leaves its owner lock marker");

    // Only durable state files are read here: both Applied receipts are
    // already in state.json with distinct action ids/tickets.
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    assert!(raw_records.iter().all(|r| r["outcome"] == "applied"), "both receipts are durable Applied records: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(2)).expect("winner applied receipt persisted");
    let raw_late = raw_records.iter().find(|r| r["round"] == json!(1)).expect("late applied receipt persisted");
    assert!(raw_winner["ticket"].as_u64().is_some(), "winner receipt has ticket: {raw_winner:?}");
    assert!(raw_late["ticket"].as_u64().is_some(), "late receipt has ticket: {raw_late:?}");
    assert_ne!(raw_winner["ticket"], raw_late["ticket"], "distinct adapter tickets");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_late["invocation"], serde_json::Value::Null);
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_late["effect_id"], json!(1), "late own effect id 1");
    assert_eq!(raw_winner["id"]["session"], raw_late["id"]["session"], "same host lineage session");
    assert_ne!(raw_winner["id"], raw_late["id"], "action ids differ by stream/call despite same local effect id");

    let transport = Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]));
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");

    // Winner archive head/chain survived durably and contains only winner text.
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late"), "late uncommitted output is absent from restored archive prefix: {prefix}");

    // Durable receipts: both stay Applied with original attribution; no pending
    // receipt existed at the kill, so no Uncertain descriptor is invented.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner + late applied receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(2)).expect("winner applied record round2");
    let late_rec = records.iter().find(|r| r.round == Some(1)).expect("late applied record round1");
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_rec.outcome, DeviceOutcome::Applied, "Applied late receipt must stay Applied after restart");
    assert_eq!(json!(winner_rec.id), raw_winner["id"], "winner action_id unchanged by recovery");
    assert_eq!(json!(late_rec.id), raw_late["id"], "late action_id unchanged by recovery");
    assert_eq!(winner_rec.ticket, raw_winner["ticket"].as_u64());
    assert_eq!(late_rec.ticket, raw_late["ticket"].as_u64());
    assert_eq!(json!(winner_rec.trigger), raw_winner["trigger"], "winner trigger attribution preserved");
    assert_eq!(json!(late_rec.trigger), raw_late["trigger"], "late trigger attribution preserved");
    assert_eq!(winner_rec.effect_id, 1); assert_eq!(late_rec.effect_id, 1);
    assert_eq!(winner_rec.invocation, None); assert_eq!(late_rec.invocation, None);
    assert_eq!(winner_rec.round, Some(2)); assert_eq!(late_rec.round, Some(1));
    assert_eq!(winner_rec.trigger, report.restored_triggers[0]);
    let old_session = winner_rec.id.session;
    assert_eq!(late_rec.id.session, old_session);
    assert_ne!(winner_rec.id, late_rec.id);
    assert_ne!(winner_rec.ticket, late_rec.ticket);

    // Recovery descriptors: only the still-open late model request is listed;
    // both applied effects are settled, so no uncertain or abandoned entries.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert!(report.uncertain.is_empty(), "no pending receipt became uncertain: {report:?}");
    let interrupted_models: Vec<_> = report.interrupted.iter().filter(|i| i.kind == "model_request").collect();
    assert_eq!(interrupted_models.len(), 1, "late model request descriptor exactly once: {report:?}");
    let interrupted = interrupted_models[0];
    assert_eq!(interrupted.round, Some(1)); assert_eq!(interrupted.round_root, Some(1)); assert_eq!(interrupted.epoch, Some(1));
    assert_eq!(interrupted.trigger, Some(report.restored_triggers[0].clone()));
    assert_eq!(report.interrupted.len(), 1, "only late open model request interrupted: {report:?}");
    assert_eq!(report.uncertain.len(), 0, "both applied effects settled: {report:?}");
    assert!(report.interrupted.iter().all(|i| i.round != Some(2)), "winner committed round2 has no pending descriptor: {report:?}");

    // Paused recovery and explicit resume issue no action/model request.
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
    assert_eq!(host.device_receipts().count(), 2);

    // Fresh delivery: request prefix has winner and not late; one fresh action
    // executes with a new action_id.session greater than the old lineage session.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 3 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late"), "fresh request excludes late uncommitted text: {input}");
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), 3, "old two receipts retained plus one fresh receipt: {after:?}");
    assert!(after.contains(&winner_rec), "old winner applied receipt remains queryable unchanged");
    assert!(after.contains(&late_rec), "old late applied receipt remains queryable unchanged");
    let fresh = after.iter().find(|r| r.id != winner_rec.id && r.id != late_rec.id).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session: {} > {old_session}", fresh.id.session);
    assert!(fresh.ticket.is_some(), "fresh receipt has ticket: {fresh:?}");
    assert_eq!(fresh.effect_id, 1);
    assert_eq!(fresh.invocation, None);
    assert_eq!(fresh.trigger, winner_rec.trigger);

    println!("COMBINED_LATE_APPLIED winner_id={:?} winner_ticket={:?} winner_round={:?} late_id={:?} late_ticket={:?} late_outcome={:?} late_round={:?} fresh_id={:?} fresh_ticket={:?} old_session={} fresh_session={} archive_head={} interrupted={} uncertain={} abandoned={}", winner_rec.id, winner_rec.ticket, winner_rec.round, late_rec.id, late_rec.ticket, late_rec.outcome, late_rec.round, fresh.id, fresh.ticket, old_session, fresh.id.session, head, report.interrupted.len(), report.uncertain.len(), report.abandoned.len());
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
