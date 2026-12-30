//! Combined hard-kill regression for the archive-conflict refusal timing with
//! three late overlapping rounds: winner round 4's device effect is Applied and
//! its archive branch is durably committed, while late round 1 has a terminal
//! Applied receipt, late round 2 has a terminal Uncertain receipt and late
//! round 3 has a terminal Rejected receipt, and all three late model streams
//! have already Completed. All three late rounds sit in Committing (collected
//! turns, no abort yet) because the archive conflict check/refusal runs on a
//! later step. Kill the child before that refusal; reopen only durable files:
//! the winner round 4 Applied receipt plus round 1 Applied, round 2 Uncertain
//! and round 3 Rejected receipts keep their attribution, recovery reports all
//! three coarse model_round interruptions (the granular model_request
//! descriptors were cleared when the streams completed), the winner prefix
//! survives without any late output, nothing is replayed, and a fresh delivery
//! gets only the winner prefix.
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::llm::ModelState, host::testing::ActScript, obs::EventKind};

#[test]
fn hard_kill_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_CONFLICT_THREE_LATE_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, "combined-conflict-three-late", registry(), Some(streams.clone()), device.clone());
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(4);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late rounds 1..3 start first and stay open while winner round 4 commits;
    // max_inflight=4 lets all four overlap.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let late_1 = streams.0.lock().unwrap()[0].clone();
    assert!(late_1.send(TransportEvent::TextDelta("uncommitted-late-1".into())));

    deliver_flow(&mut host, NOW + 13);
    until(&mut host, NOW + 14, |_| streams.0.lock().unwrap().len() == 2);
    let late_2 = streams.0.lock().unwrap()[1].clone();
    assert!(late_2.send(TransportEvent::TextDelta("uncommitted-late-2".into())));

    deliver_flow(&mut host, NOW + 16);
    until(&mut host, NOW + 17, |_| streams.0.lock().unwrap().len() == 3);
    let late_3 = streams.0.lock().unwrap()[2].clone();
    assert!(late_3.send(TransportEvent::TextDelta("uncommitted-late-3".into())));

    // Winner round 4 is the last overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 4);
    let winner = streams.0.lock().unwrap()[3].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |_| device.held_tickets().len() == 1);
    let winner_ticket = device.held_tickets()[0];
    assert!(device.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 23, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(4))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(4))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");
    assert_eq!(device.acts().len(), 1, "winner's applied click is the only action so far");

    // Late round 1 submits a click answered terminal Applied.
    click_tool(&late_1, "late-1-click", 11, 21);
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_1_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_1_ticket, "winner and first late clicks use distinct adapter tickets");
    assert!(device.answer_held(late_1_ticket, ActScript::applied()), "answer first late held click as applied");
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });

    // Late round 2 submits a click answered terminal Uncertain.
    click_tool(&late_2, "late-2-click", 11, 21);
    until(&mut host, NOW + 32, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_2_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_2_ticket, "winner and second late clicks use distinct adapter tickets");
    assert_ne!(late_1_ticket, late_2_ticket, "first and second late clicks use distinct adapter tickets");
    assert!(device.answer_held(late_2_ticket, ActScript::uncertain("device returned uncertain for the second late click")), "answer second late held click as uncertain");
    until(&mut host, NOW + 33, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Uncertain && r.round == Some(2))
    });

    // Late round 3 submits a click answered terminal Rejected.
    click_tool(&late_3, "late-3-click", 11, 21);
    until(&mut host, NOW + 34, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_3_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_3_ticket, "winner and third late clicks use distinct adapter tickets");
    assert_ne!(late_1_ticket, late_3_ticket, "first and third late clicks use distinct adapter tickets");
    assert_ne!(late_2_ticket, late_3_ticket, "second and third late clicks use distinct adapter tickets");
    assert!(device.answer_held(late_3_ticket, ActScript::rejected("device rejected the third late click")), "answer third late held click as rejected");
    until(&mut host, NOW + 35, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Rejected && r.round == Some(3))
    });
    assert!(late_1.send(TransportEvent::Completed { usage: None }), "first late model stream completes");
    assert!(late_2.send(TransportEvent::Completed { usage: None }), "second late model stream completes");
    assert!(late_3.send(TransportEvent::Completed { usage: None }), "third late model stream completes");

    // The first normal step drains all three Completed streams into Draining and
    // clears their granular model_request descriptors; the second collects the
    // settled turns into Committing. The archive conflict refusal runs only on
    // the next step, so all three late rounds are unaborted at the kill.
    host.step(NOW + 36);
    for round in [1u64, 2u64, 3u64] {
        assert!(
            host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Draining),
            "late round {round} enters Draining after Completed: {:?}",
            host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
        );
    }
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && matches!(e.round, Some(1) | Some(2) | Some(3))),
        "late rounds are not yet committed or aborted after draining Completed"
    );
    host.step(NOW + 37);
    for round in [1u64, 2u64, 3u64] {
        assert!(
            host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Committing),
            "late round {round} waits in Committing before the archive conflict refusal: {:?}",
            host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
        );
    }
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && matches!(e.round, Some(1) | Some(2) | Some(3))),
        "late rounds are still unaborted at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| matches!(e.round, Some(1) | Some(2) | Some(3))).map(|e| (e.round, e.kind.to_string())).collect::<Vec<_>>()
    );
    assert_eq!(device.acts().len(), 4, "winner and three late clicks reached the device exactly once");
    assert!(!host.checkpoint_failed(), "checkpoint with applied/uncertain/rejected receipts and three Committing late rounds is valid");
    // Exit without Drop/final flush or receipt: real hard kill after a normal
    // end-of-step write-ahead checkpoint containing the contested state.
    std::process::exit(74);
}

#[test]
fn combined_winner_committed_with_three_late_rounds_committing_hardkill_recovers_coarse_model_rounds_without_replay() {
    let dir = temp_dir("conflict-three-late");
    spawn_child(
        "combined_conflict_commit_three_late::hard_kill_worker",
        "HR_COMBINED_CONFLICT_THREE_LATE_DIR",
        &dir,
        ChildExit::HardKillWindow,
    );

    // Only durable state files are read here: winner round 4 Applied plus late
    // round 1 Applied, round 2 Uncertain and round 3 Rejected receipts and the
    // coarse pending model_round descriptors for all three completed late
    // rounds are durable.
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 4, "four durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(4)).expect("winner applied receipt persisted");
    let raw_late_1 = raw_records.iter().find(|r| r["round"] == json!(1)).expect("first late applied receipt persisted");
    let raw_late_2 = raw_records.iter().find(|r| r["round"] == json!(2)).expect("second late uncertain receipt persisted");
    let raw_late_3 = raw_records.iter().find(|r| r["round"] == json!(3)).expect("third late rejected receipt persisted");
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_late_1["outcome"], json!("applied"), "first late click was answered Applied before the kill");
    assert_eq!(raw_late_2["outcome"], json!("uncertain"), "second late click was answered Uncertain before the kill");
    assert_eq!(raw_late_3["outcome"], json!("rejected"), "third late click was answered Rejected before the kill");
    let raw_all = [raw_winner, raw_late_1, raw_late_2, raw_late_3];
    for raw_rec in raw_all {
        assert!(raw_rec["ticket"].as_u64().is_some(), "receipt has ticket: {raw_rec:?}");
        assert_eq!(raw_rec["invocation"], serde_json::Value::Null);
        assert_eq!(raw_rec["effect_id"], json!(1), "each round's own effect id 1");
        assert_eq!(raw_rec["id"]["session"], raw_winner["id"]["session"], "same host lineage session");
    }
    for i in 0..raw_all.len() {
        for j in (i + 1)..raw_all.len() {
            assert_ne!(raw_all[i]["ticket"], raw_all[j]["ticket"], "distinct adapter tickets");
            assert_ne!(raw_all[i]["id"], raw_all[j]["id"], "action ids differ by stream/round");
        }
    }

    // Each completed stream cleared its granular model_request descriptor, so
    // all three still-live Committing rounds are persisted once as coarse model_rounds.
    let raw_models = raw["payload"]["pending"]["model_rounds"].as_array().expect("durable model_rounds");
    assert_eq!(raw_models.len(), 3, "three coarse pending model rounds at the kill: {raw_models:?}");
    for (id, round, root) in [(1u64, 1u64, 1u64), (2u64, 2u64, 2u64), (3u64, 3u64, 3u64)] {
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
    assert!(raw_effects.is_empty(), "all late effects settled terminal, no pending device descriptor: {raw_effects:?}");

    let transport = Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]));
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-conflict-three-late", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");

    // Winner archive head/chain survived durably and contains only winner text;
    // none of the completed late outputs was accepted into the archive.
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-1"), "first late completed output is absent from restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-2"), "second late completed output is absent from restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-3"), "third late completed output is absent from restored archive prefix: {prefix}");

    // Durable receipts: winner round 4 Applied, late round 1 Applied, late
    // round 2 Uncertain and late round 3 Rejected keep their outcomes and
    // original attribution.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 4, "exactly winner + three late receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(4)).expect("winner applied record round4");
    let late_1_rec = records.iter().find(|r| r.round == Some(1)).expect("first late applied record round1");
    let late_2_rec = records.iter().find(|r| r.round == Some(2)).expect("second late uncertain record round2");
    let late_3_rec = records.iter().find(|r| r.round == Some(3)).expect("third late rejected record round3");
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_1_rec.outcome, DeviceOutcome::Applied, "first late Applied receipt must stay Applied after restart");
    assert_eq!(late_2_rec.outcome, DeviceOutcome::Uncertain, "second late Uncertain receipt must stay Uncertain after restart");
    assert_eq!(late_3_rec.outcome, DeviceOutcome::Rejected, "third late Rejected receipt must stay Rejected after restart");
    for (rec, raw_rec, label) in [
        (winner_rec, raw_winner, "winner"),
        (late_1_rec, raw_late_1, "first late"),
        (late_2_rec, raw_late_2, "second late"),
        (late_3_rec, raw_late_3, "third late"),
    ] {
        assert_eq!(json!(rec.id), raw_rec["id"], "{label} action_id unchanged by recovery");
        assert_eq!(rec.ticket, raw_rec["ticket"].as_u64());
        assert_eq!(json!(rec.trigger), raw_rec["trigger"], "{label} trigger attribution preserved");
        assert_eq!(rec.effect_id, 1);
        assert_eq!(rec.invocation, None);
        assert_eq!(rec.trigger, report.restored_triggers[0]);
    }
    assert_eq!(winner_rec.round, Some(4));
    assert_eq!(late_1_rec.round, Some(1));
    assert_eq!(late_2_rec.round, Some(2));
    assert_eq!(late_3_rec.round, Some(3));
    let old_session = winner_rec.id.session;
    let rec_all = [winner_rec, late_1_rec, late_2_rec, late_3_rec];
    for rec in rec_all {
        assert_eq!(rec.id.session, old_session);
    }
    for i in 0..rec_all.len() {
        for j in (i + 1)..rec_all.len() {
            assert_ne!(rec_all[i].id, rec_all[j].id);
            assert_ne!(rec_all[i].ticket, rec_all[j].ticket);
        }
    }

    // Recovery descriptors: each completed-but-uncommitted late round is
    // reported once as a coarse model_round; every effect settled terminal, and
    // the committed winner has no pending descriptor.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert!(report.uncertain.is_empty(), "terminal Applied/Uncertain/Rejected receipts never become uncertain: {report:?}");
    assert_eq!(report.interrupted.len(), 3, "all three completed late model rounds interrupted: {report:?}");
    for (id, round, root) in [(1u64, 1u64, 1u64), (2u64, 2u64, 2u64), (3u64, 3u64, 3u64)] {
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
    assert_eq!(host.device_receipts().count(), 4, "still exactly winner+three late receipts");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    assert_eq!(host.device_receipts().count(), 4);

    // Fresh delivery: request prefix has winner and none of the completed late
    // outputs; one fresh action executes with a new action_id.session.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 5 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late-1"), "fresh request excludes first late completed output: {input}");
    assert!(!input.contains("uncommitted-late-2"), "fresh request excludes second late completed output: {input}");
    assert!(!input.contains("uncommitted-late-3"), "fresh request excludes third late completed output: {input}");
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), 5, "old four receipts retained plus one fresh receipt: {after:?}");
    assert!(after.contains(&winner_rec), "old winner applied receipt remains queryable unchanged");
    assert!(after.contains(&late_1_rec), "old first late applied receipt remains queryable unchanged");
    assert!(after.contains(&late_2_rec), "old second late uncertain receipt remains queryable unchanged");
    assert!(after.contains(&late_3_rec), "old third late rejected receipt remains queryable unchanged");
    let fresh = after.iter().find(|r| r.id != winner_rec.id && r.id != late_1_rec.id && r.id != late_2_rec.id && r.id != late_3_rec.id).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
