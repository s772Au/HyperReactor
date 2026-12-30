//! Combined hard-kill regression for the archive-conflict refusal timing with
//! two late overlapping rounds where one is text-only and one has a terminal
//! Applied click: winner round 3's device effect is Applied and its archive
//! branch is durably committed, while late round 1 only completed a text model
//! stream (no device receipt) and late round 2 has a terminal Applied receipt;
//! both late model streams have already Completed. Both late rounds sit in
//! Committing (collected turns, no abort yet) because the archive conflict
//! check/refusal runs on a later step. Kill the child before that refusal;
//! reopen only durable files: the winner round 3 Applied receipt plus round 2
//! Applied receipt keep their attribution, recovery reports both coarse
//! model_round interruptions including the text-only round (the granular
//! model_request descriptors were cleared when the streams completed), the
//! winner prefix survives without either late output, nothing is replayed, and
//! a fresh delivery gets only the winner prefix.
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::llm::ModelState, host::testing::ActScript, obs::EventKind};

#[test]
fn hard_kill_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_CONFLICT_TWO_LATE_TEXT_APPLIED_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, "combined-conflict-two-late-text-applied", registry(), Some(streams.clone()), device.clone());
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(3);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late round 1 is text-only and stays open while late round 2 and winner
    // round 3 start too; max_inflight=3 lets all three overlap.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let late_1 = streams.0.lock().unwrap()[0].clone();
    assert!(late_1.send(TransportEvent::TextDelta("uncommitted-late-text".into())));

    deliver_flow(&mut host, NOW + 14);
    until(&mut host, NOW + 15, |_| streams.0.lock().unwrap().len() == 2);
    let late_2 = streams.0.lock().unwrap()[1].clone();
    assert!(late_2.send(TransportEvent::TextDelta("uncommitted-late-click".into())));

    // Winner round 3 is the last overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 3);
    let winner = streams.0.lock().unwrap()[2].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |_| device.held_tickets().len() == 1);
    let winner_ticket = device.held_tickets()[0];
    assert!(device.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 23, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(3))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(3))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");
    assert_eq!(device.acts().len(), 1, "winner's applied click is the only action so far");

    // Late round 2 submits a click answered terminal Applied; late round 1
    // emits no click and has no device receipt.
    click_tool(&late_2, "late-2-click", 11, 21);
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_2_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_2_ticket, "winner and late click use distinct adapter tickets");
    assert!(device.answer_held(late_2_ticket, ActScript::applied()), "answer late held click as applied");
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2))
    });
    assert!(late_1.send(TransportEvent::Completed { usage: None }), "text-only late model stream completes");
    assert!(late_2.send(TransportEvent::Completed { usage: None }), "click late model stream completes");

    // The first normal step drains both Completed streams into Draining and
    // clears their granular model_request descriptors; the second collects the
    // settled turns into Committing. The archive conflict refusal runs only on
    // the next step, so both late rounds are unaborted at the kill.
    host.step(NOW + 34);
    for round in [1u64, 2u64] {
        assert!(
            host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Draining),
            "late round {round} enters Draining after Completed: {:?}",
            host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
        );
    }
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && (e.round == Some(1) || e.round == Some(2))),
        "late rounds are not yet committed or aborted after draining Completed"
    );
    host.step(NOW + 35);
    for round in [1u64, 2u64] {
        assert!(
            host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Committing),
            "late round {round} waits in Committing before the archive conflict refusal: {:?}",
            host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
        );
    }
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && (e.round == Some(1) || e.round == Some(2))),
        "late rounds are still unaborted at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| e.round == Some(1) || e.round == Some(2)).map(|e| (e.round, e.kind.to_string())).collect::<Vec<_>>()
    );
    assert_eq!(device.acts().len(), 2, "winner and late click reached the device exactly once");
    assert!(!host.checkpoint_failed(), "checkpoint with applied receipts, a text-only late round and two Committing late rounds is valid");
    // Exit without Drop/final flush or receipt: real hard kill after a normal
    // end-of-step write-ahead checkpoint containing the contested state.
    std::process::exit(74);
}

#[test]
fn combined_winner_committed_with_two_late_rounds_text_and_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay() {
    let dir = temp_dir("conflict-two-late-text-applied");
    spawn_child(
        "combined_conflict_commit_two_late_text_applied::hard_kill_worker",
        "HR_COMBINED_CONFLICT_TWO_LATE_TEXT_APPLIED_DIR",
        &dir,
        ChildExit::HardKillWindow,
    );

    // Only durable state files are read here: winner round 3 Applied plus late
    // round 2 Applied receipts and the coarse pending model_round descriptors
    // for both completed late rounds (including the text-only round) are durable.
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(3)).expect("winner applied receipt persisted");
    let raw_late = raw_records.iter().find(|r| r["round"] == json!(2)).expect("late applied receipt persisted");
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_late["outcome"], json!("applied"), "late click was answered Applied before the kill");
    for raw_rec in [raw_winner, raw_late] {
        assert!(raw_rec["ticket"].as_u64().is_some(), "receipt has ticket: {raw_rec:?}");
        assert_eq!(raw_rec["invocation"], serde_json::Value::Null);
        assert_eq!(raw_rec["effect_id"], json!(1), "each round's own effect id 1");
        assert_eq!(raw_rec["id"]["session"], raw_winner["id"]["session"], "same host lineage session");
    }
    assert_ne!(raw_winner["ticket"], raw_late["ticket"], "distinct adapter tickets");
    assert_ne!(raw_winner["id"], raw_late["id"], "action ids differ by stream");

    // Both completed streams cleared their granular model_request descriptors,
    // so both still-live Committing rounds are persisted once as coarse model_rounds.
    let raw_models = raw["payload"]["pending"]["model_rounds"].as_array().expect("durable model_rounds");
    assert_eq!(raw_models.len(), 2, "two coarse pending model rounds at the kill: {raw_models:?}");
    for (id, round, root) in [(1u64, 1u64, 1u64), (2u64, 2u64, 2u64)] {
        let raw_round = raw_models.iter().find(|m| m["round"] == json!(round)).unwrap_or_else(|| panic!("coarse model_round for round {round}: {raw_models:?}"));
        assert_eq!(raw_round["kind"], json!("model_round"));
        assert_eq!(raw_round["id"], json!(format!("round:{id}")));
        assert_eq!(raw_round["round"], json!(round));
        assert_eq!(raw_round["round_root"], json!(root));
        assert_eq!(raw_round["epoch"], json!(id));
        assert!(raw_round["trigger"].is_object(), "coarse model_round carries trigger attribution: {raw_models:?}");
    }
    let raw_dispatches = raw["payload"]["pending"]["dispatches"].as_array().expect("durable dispatches");
    assert!(raw_dispatches.iter().all(|d| d["kind"] != "model_request"), "completed streams cleared their model_request descriptors: {raw_dispatches:?}");
    let raw_effects = raw["payload"]["pending"]["device_effects"].as_array().expect("durable device_effects");
    assert!(raw_effects.is_empty(), "all effects settled terminal, no pending device descriptor: {raw_effects:?}");

    let transport = Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]));
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-conflict-two-late-text-applied", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");

    // Winner archive head/chain survived durably and contains only winner text;
    // neither completed late output was accepted into the archive.
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-text"), "text-only late output is absent from restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-click"), "click late output is absent from restored archive prefix: {prefix}");

    // Durable receipts: winner round 3 Applied and late round 2 Applied keep
    // their attribution; the text-only late round produced no receipt.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner + click late receipt: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(3)).expect("winner applied record round3");
    let late_rec = records.iter().find(|r| r.round == Some(2)).expect("late applied record round2");
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_rec.outcome, DeviceOutcome::Applied, "late Applied receipt must stay Applied after restart");
    for (rec, raw_rec, label) in [(winner_rec, raw_winner, "winner"), (late_rec, raw_late, "late")] {
        assert_eq!(json!(rec.id), raw_rec["id"], "{label} action_id unchanged by recovery");
        assert_eq!(rec.ticket, raw_rec["ticket"].as_u64());
        assert_eq!(json!(rec.trigger), raw_rec["trigger"], "{label} trigger attribution preserved");
        assert_eq!(rec.effect_id, 1);
        assert_eq!(rec.invocation, None);
        assert_eq!(rec.trigger, report.restored_triggers[0]);
    }
    assert_eq!(winner_rec.round, Some(3));
    assert_eq!(late_rec.round, Some(2));
    let old_session = winner_rec.id.session;
    assert_eq!(late_rec.id.session, old_session);
    assert_ne!(winner_rec.id, late_rec.id);
    assert_ne!(winner_rec.ticket, late_rec.ticket);
    assert!(!records.iter().any(|r| r.round == Some(1)), "text-only late round has no device receipt: {records:?}");

    // Recovery descriptors: both completed-but-uncommitted late rounds are
    // reported once as coarse model_rounds, including the text-only round;
    // every effect settled terminal and the committed winner has no descriptor.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert!(report.uncertain.is_empty(), "terminal Applied receipts never become uncertain: {report:?}");
    assert_eq!(report.interrupted.len(), 2, "both completed late model rounds interrupted: {report:?}");
    for (id, round, root) in [(1u64, 1u64, 1u64), (2u64, 2u64, 2u64)] {
        let item = report.interrupted.iter().find(|i| i.round == Some(round)).unwrap_or_else(|| panic!("interrupted round {round}: {report:?}"));
        assert_eq!(item.kind, "model_round", "coarse model_round descriptor, not granular model_request: {item:?}");
        assert_eq!(item.id, format!("round:{id}"));
        assert_eq!(item.round_root, Some(root));
        assert_eq!(item.epoch, Some(id));
        assert_eq!(item.trigger, Some(report.restored_triggers[0].clone()));
    }

    // Paused recovery and explicit resume issue no action/model request.
    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused recovery ignores new delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 2, "still exactly winner+click late receipts");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    assert_eq!(host.device_receipts().count(), 2);

    // Fresh delivery: request prefix has winner and neither completed late
    // output; one fresh action executes with a new action_id.session.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 3 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late-text"), "fresh request excludes text-only late output: {input}");
    assert!(!input.contains("uncommitted-late-click"), "fresh request excludes click late output: {input}");
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), 3, "old two receipts retained plus one fresh receipt: {after:?}");
    assert!(after.contains(&winner_rec), "old winner applied receipt remains queryable unchanged");
    assert!(after.contains(&late_rec), "old late applied receipt remains queryable unchanged");
    let fresh = after.iter().find(|r| r.id != winner_rec.id && r.id != late_rec.id).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
