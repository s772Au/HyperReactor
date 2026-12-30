//! Combined hard-kill regression for the archive-conflict refusal timing with
//! two late overlapping rounds: winner round 3's device effect is Applied and
//! its archive branch is durably committed, while late round 1 has a terminal
//! Rejected receipt and late round 2 has a terminal Uncertain receipt, and both
//! late model streams have already Completed. Both late rounds sit in
//! Committing (collected turns, no abort yet) because the archive conflict
//! check/refusal runs on a later step. Kill the child before that refusal;
//! reopen only durable files: the winner round 3 Applied receipt plus round 1
//! Rejected and round 2 Uncertain receipts keep their attribution, recovery
//! reports both coarse model_round interruptions (the granular model_request
//! descriptors were cleared when the streams completed), the winner prefix
//! survives without either late output, nothing is replayed, and a fresh
//! delivery gets only the winner prefix.
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::llm::ModelState, host::testing::ActScript, obs::EventKind};
use std::sync::Mutex;

#[derive(Default)]
struct Streams(Mutex<Vec<EventSink>>);
impl ModelTransport for Streams {
    fn stream_into(&self, _: ModelRequest, _: CancelToken, sink: EventSink) {
        self.0.lock().unwrap().push(sink);
    }
}

fn until(h: &mut Host, now: u64, f: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f(h) {
        assert!(
            Instant::now() < deadline,
            "combined conflict worker timeout; events: {:?}",
            h.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>()
        );
        h.step(now);
        std::thread::yield_now();
    }
}

fn deliver_flow(h: &mut Host, now: u64) {
    assert_eq!(h.deliver(Event::ExternalChannel { channel: "flow".into() }, now), 1);
}

fn click_tool(sink: &EventSink, id: &str) {
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: id.into(),
        name: "click".into(),
        arguments: r#"{"x":11,"y":21}"#.into(),
    }));
}

#[test]
fn hard_kill_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_CONFLICT_TWO_LATE_RU_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, "combined-conflict-two-late-ru", registry(), Some(streams.clone()), device.clone());
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(3);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late round 1 starts first and stays open while late round 2 and winner
    // round 3 start too; max_inflight=3 lets all three overlap.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let late_1 = streams.0.lock().unwrap()[0].clone();
    assert!(late_1.send(TransportEvent::TextDelta("uncommitted-late-1".into())));

    deliver_flow(&mut host, NOW + 14);
    until(&mut host, NOW + 15, |_| streams.0.lock().unwrap().len() == 2);
    let late_2 = streams.0.lock().unwrap()[1].clone();
    assert!(late_2.send(TransportEvent::TextDelta("uncommitted-late-2".into())));

    // Winner round 3 is the last overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 3);
    let winner = streams.0.lock().unwrap()[2].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click");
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

    // Late round 1 submits a click answered terminal Rejected.
    click_tool(&late_1, "late-1-click");
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_1_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_1_ticket, "winner and first late clicks use distinct adapter tickets");
    assert!(device.answer_held(late_1_ticket, ActScript::rejected("device rejected the first late click")), "answer first late held click as rejected");
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Rejected && r.round == Some(1))
    });

    // Late round 2 submits a click answered terminal Uncertain.
    click_tool(&late_2, "late-2-click");
    until(&mut host, NOW + 32, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    let late_2_ticket = device.held_tickets()[0];
    assert_ne!(winner_ticket, late_2_ticket, "winner and second late clicks use distinct adapter tickets");
    assert_ne!(late_1_ticket, late_2_ticket, "the two late clicks use distinct adapter tickets");
    assert!(device.answer_held(late_2_ticket, ActScript::uncertain("device returned uncertain for the second late click")), "answer second late held click as uncertain");
    until(&mut host, NOW + 33, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Uncertain && r.round == Some(2))
    });
    assert!(late_1.send(TransportEvent::Completed { usage: None }), "first late model stream completes");
    assert!(late_2.send(TransportEvent::Completed { usage: None }), "second late model stream completes");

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
    assert_eq!(device.acts().len(), 3, "winner, first late and second late clicks reached the device exactly once");
    assert!(!host.checkpoint_failed(), "checkpoint with rejected/uncertain receipts and two Committing late rounds is valid");
    // Exit without Drop/final flush or receipt: real hard kill after a normal
    // end-of-step write-ahead checkpoint containing the contested state.
    std::process::exit(74);
}

fn wait_until(h: &mut Host, mut now: u64, f: impl Fn(&Host) -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f(h) {
        assert!(Instant::now() < deadline, "timeout waiting for {what}; events={:?}", h.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>());
        h.step(now);
        now = now.saturating_add(1_000);
        std::thread::yield_now();
    }
}

#[test]
fn combined_winner_committed_with_two_late_rounds_rejected_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay() {
    let dir = std::env::temp_dir().join(format!(
        "hr-combined-conflict-two-late-ru-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "combined_conflict_commit_two_late_rejected_uncertain::hard_kill_worker", "--nocapture"])
        .env("HR_COMBINED_CONFLICT_TWO_LATE_RU_DIR", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn().expect("spawn combined conflict child");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() { break status; }
        if Instant::now() > deadline { let _ = child.kill(); let out = child.wait_with_output().unwrap(); panic!("combined conflict worker timeout: {}", String::from_utf8_lossy(&out.stderr)); }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.code() != Some(74) {
        let out = child.wait_with_output().unwrap();
        panic!("combined conflict worker did not reach the hard-kill window: {status}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(dir.join("state.json.lock").exists(), "hard-killed child leaves its owner lock marker");

    // Only durable state files are read here: winner round 3 Applied plus late
    // round 1 Rejected and round 2 Uncertain receipts and the coarse pending
    // model_round descriptors for both completed late rounds are durable.
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 3, "three durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(3)).expect("winner applied receipt persisted");
    let raw_late_1 = raw_records.iter().find(|r| r["round"] == json!(1)).expect("first late rejected receipt persisted");
    let raw_late_2 = raw_records.iter().find(|r| r["round"] == json!(2)).expect("second late uncertain receipt persisted");
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_late_1["outcome"], json!("rejected"), "first late click was answered Rejected before the kill");
    assert_eq!(raw_late_2["outcome"], json!("uncertain"), "second late click was answered Uncertain before the kill");
    for raw_rec in [raw_winner, raw_late_1, raw_late_2] {
        assert!(raw_rec["ticket"].as_u64().is_some(), "receipt has ticket: {raw_rec:?}");
        assert_eq!(raw_rec["invocation"], serde_json::Value::Null);
        assert_eq!(raw_rec["effect_id"], json!(1), "each round's own effect id 1");
        assert_eq!(raw_rec["id"]["session"], raw_winner["id"]["session"], "same host lineage session");
    }
    assert_ne!(raw_winner["ticket"], raw_late_1["ticket"], "distinct adapter tickets");
    assert_ne!(raw_winner["ticket"], raw_late_2["ticket"], "distinct adapter tickets");
    assert_ne!(raw_late_1["ticket"], raw_late_2["ticket"], "distinct adapter tickets");
    assert_ne!(raw_winner["id"], raw_late_1["id"], "action ids differ by stream");
    assert_ne!(raw_winner["id"], raw_late_2["id"], "action ids differ by stream");
    assert_ne!(raw_late_1["id"], raw_late_2["id"], "action ids differ by round");

    // Each completed stream cleared its granular model_request descriptor, so
    // both still-live Committing rounds are persisted once as coarse model_rounds.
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
    assert!(raw_effects.is_empty(), "all late effects settled terminal, no pending device descriptor: {raw_effects:?}");

    let transport = Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]));
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-conflict-two-late-ru", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");

    // Winner archive head/chain survived durably and contains only winner text;
    // neither completed late output was accepted into the archive.
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-1"), "first late completed output is absent from restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late-2"), "second late completed output is absent from restored archive prefix: {prefix}");

    // Durable receipts: winner round 3 Applied, late round 1 Rejected and late
    // round 2 Uncertain keep their outcomes and original attribution.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 3, "exactly winner + two late receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(3)).expect("winner applied record round3");
    let late_1_rec = records.iter().find(|r| r.round == Some(1)).expect("first late rejected record round1");
    let late_2_rec = records.iter().find(|r| r.round == Some(2)).expect("second late uncertain record round2");
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_1_rec.outcome, DeviceOutcome::Rejected, "first late Rejected receipt must stay Rejected after restart");
    assert_eq!(late_2_rec.outcome, DeviceOutcome::Uncertain, "second late Uncertain receipt must stay Uncertain after restart");
    for (rec, raw_rec, label) in [(winner_rec, raw_winner, "winner"), (late_1_rec, raw_late_1, "first late"), (late_2_rec, raw_late_2, "second late")] {
        assert_eq!(json!(rec.id), raw_rec["id"], "{label} action_id unchanged by recovery");
        assert_eq!(rec.ticket, raw_rec["ticket"].as_u64());
        assert_eq!(json!(rec.trigger), raw_rec["trigger"], "{label} trigger attribution preserved");
        assert_eq!(rec.effect_id, 1);
        assert_eq!(rec.invocation, None);
        assert_eq!(rec.trigger, report.restored_triggers[0]);
    }
    assert_eq!(winner_rec.round, Some(3)); assert_eq!(late_1_rec.round, Some(1)); assert_eq!(late_2_rec.round, Some(2));
    let old_session = winner_rec.id.session;
    assert_eq!(late_1_rec.id.session, old_session);
    assert_eq!(late_2_rec.id.session, old_session);
    assert_ne!(winner_rec.id, late_1_rec.id);
    assert_ne!(winner_rec.id, late_2_rec.id);
    assert_ne!(late_1_rec.id, late_2_rec.id);
    assert_ne!(winner_rec.ticket, late_1_rec.ticket);
    assert_ne!(winner_rec.ticket, late_2_rec.ticket);
    assert_ne!(late_1_rec.ticket, late_2_rec.ticket);

    // Recovery descriptors: each completed-but-uncommitted late round is
    // reported once as a coarse model_round; every effect settled terminal, and
    // the committed winner has no pending descriptor.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert!(report.uncertain.is_empty(), "terminal Rejected/Uncertain receipts never become uncertain: {report:?}");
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
    assert_eq!(host.device_receipts().count(), 3, "still exactly winner+two late receipts");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    assert_eq!(host.device_receipts().count(), 3);

    // Fresh delivery: request prefix has winner and neither completed late
    // output; one fresh action executes with a new action_id.session.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 4 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late-1"), "fresh request excludes first late completed output: {input}");
    assert!(!input.contains("uncommitted-late-2"), "fresh request excludes second late completed output: {input}");
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), 4, "old three receipts retained plus one fresh receipt: {after:?}");
    assert!(after.contains(&winner_rec), "old winner applied receipt remains queryable unchanged");
    assert!(after.contains(&late_1_rec), "old first late rejected receipt remains queryable unchanged");
    assert!(after.contains(&late_2_rec), "old second late uncertain receipt remains queryable unchanged");
    let fresh = after.iter().find(|r| r.id != winner_rec.id && r.id != late_1_rec.id && r.id != late_2_rec.id).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
