//! Combined hard-kill regression for the archive-conflict refusal timing:
//! winner B's device effect is Applied and its archive branch is durably
//! committed, then late round A completes its model stream with text only (no
//! device receipt) and sits in Draining (stream over, granular model_request
//! cleared, no abort yet). A clean text-only round has no held tool calls, so
//! the archive conflict refusal would run on the next step; kill the child in
//! this Draining window before it. Reopen only durable files: the winner
//! Applied receipt keeps its attribution, recovery reports one coarse
//! model_round interruption, the winner prefix survives without the late
//! output, nothing is replayed, and a fresh delivery gets only winner prefix.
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
    let Ok(dir) = std::env::var("HR_COMBINED_CONFLICT_TEXT_ONLY_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, "combined-conflict-text-only", registry(), Some(streams.clone()), device.clone());
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(2);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late A is round 1 and stays open while winner B commits.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let late = streams.0.lock().unwrap()[0].clone();
    assert!(late.send(TransportEvent::TextDelta("uncommitted-late".into())));

    // Winner B is a second overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 2);
    let winner = streams.0.lock().unwrap()[1].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click");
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

    // Late A completes its model stream with text only and no tool call. Its
    // base is now stale against the committed winner, so its commit would be
    // refused by the archive conflict check.
    assert!(late.send(TransportEvent::Completed { usage: None }), "late model stream completes");

    // The first normal step drains Completed into Draining and clears the
    // granular model_request descriptor. Because a text-only round holds no
    // tool call, the next step would collect it and hit the archive conflict
    // refusal in one pump pass; kill it in this Draining window instead.
    host.step(NOW + 32);
    assert!(
        host.llm_rounds().iter().any(|r| r.id.get() == 1 && r.state == ModelState::Draining),
        "late round enters Draining after Completed: {:?}",
        host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
    );
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && e.round == Some(1)),
        "late round is not yet committed or aborted after draining Completed: {:?}",
        host.bus().snapshot(0).iter().filter(|e| e.round == Some(1)).map(|e| e.kind.to_string()).collect::<Vec<_>>()
    );
    assert_eq!(host.pending_device_effects(), 0, "text-only late round has no pending device effect");
    assert_eq!(device.acts().len(), 1, "only the winner click reached the device");
    assert!(!host.checkpoint_failed(), "checkpoint with only the winner Applied receipt and the Draining late round is valid");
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
fn combined_winner_committed_late_text_only_completed_draining_hardkill_recovers_coarse_model_round_without_replay() {
    let dir = std::env::temp_dir().join(format!(
        "hr-combined-conflict-text-only-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "combined_conflict_commit_text_only::hard_kill_worker", "--nocapture"])
        .env("HR_COMBINED_CONFLICT_TEXT_ONLY_DIR", &dir)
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

    // Only durable state files are read here: only the winner Applied receipt
    // and the coarse pending model_round for the completed text-only late round
    // are durable.
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 1, "only the winner receipt is durable before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(2)).expect("winner applied receipt persisted");
    assert!(raw_records.iter().all(|r| r["round"] != json!(1)), "late text-only round produced no device receipt: {raw_records:?}");
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert!(raw_winner["ticket"].as_u64().is_some(), "winner receipt has ticket: {raw_winner:?}");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");

    // The completed stream cleared its granular model_request descriptor, so the
    // still-live Draining round is persisted once as a coarse model_round.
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
    assert!(raw_effects.is_empty(), "the winner effect settled terminal, no pending device descriptor: {raw_effects:?}");

    let transport = Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]));
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-conflict-text-only", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");

    // Winner archive head/chain survived durably and contains only winner text;
    // the completed late output was never accepted into the archive.
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    assert!(!prefix.contains("uncommitted-late"), "late completed output is absent from restored archive prefix: {prefix}");

    // Durable receipts: only the winner Applied receipt exists and keeps its
    // original attribution; the late text-only round produced no device effect.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 1, "exactly the winner applied receipt: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(2)).expect("winner applied record round2");
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert!(records.iter().all(|r| r.round != Some(1)), "no late receipt for the text-only round: {records:?}");
    assert_eq!(json!(winner_rec.id), raw_winner["id"], "winner action_id unchanged by recovery");
    assert_eq!(winner_rec.ticket, raw_winner["ticket"].as_u64());
    assert_eq!(json!(winner_rec.trigger), raw_winner["trigger"], "winner trigger attribution preserved");
    assert_eq!(winner_rec.effect_id, 1);
    assert_eq!(winner_rec.invocation, None);
    assert_eq!(winner_rec.round, Some(2));
    assert_eq!(winner_rec.trigger, report.restored_triggers[0]);
    let old_session = winner_rec.id.session;

    // Recovery descriptors: the completed-but-uncommitted late round is
    // reported once as a coarse model_round; the only effect is the winner's
    // Applied click, and the committed winner has no pending descriptor.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert!(report.uncertain.is_empty(), "no pending device effect exists and none became uncertain: {report:?}");
    assert_eq!(report.interrupted.len(), 1, "only the completed late model round interrupted: {report:?}");
    let interrupted = &report.interrupted[0];
    assert_eq!(interrupted.kind, "model_round", "coarse model_round descriptor, not granular model_request: {interrupted:?}");
    assert_eq!(interrupted.id, "round:1");
    assert_eq!(interrupted.round, Some(1));
    assert_eq!(interrupted.round_root, Some(1));
    assert_eq!(interrupted.epoch, Some(1));
    assert_eq!(interrupted.trigger, Some(report.restored_triggers[0].clone()));

    // Paused recovery and explicit resume issue no action/model request.
    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused recovery ignores new delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 1, "still exactly the winner receipt");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    assert_eq!(host.device_receipts().count(), 1);

    // Fresh delivery: request prefix has winner and not the completed late
    // output; one fresh action executes with a new action_id.session.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1 && h.rounds().is_empty() && h.llm_rounds().is_empty()
            && h.device_receipts().count() == 2 && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    assert!(!input.contains("uncommitted-late"), "fresh request excludes late completed output: {input}");
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), 2, "old winner receipt retained plus one fresh receipt: {after:?}");
    assert!(after.contains(&winner_rec), "old winner applied receipt remains queryable unchanged");
    let fresh = after.iter().find(|r| r.id != winner_rec.id).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
