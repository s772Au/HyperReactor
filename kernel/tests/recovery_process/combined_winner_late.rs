//! Combined hard-kill regression: winner B's device effect is Applied and its
//! archive branch is durably committed while late round A still owns a held
//! Pending device receipt. Reopen only durable files; winner prefix survives,
//! late output is absent, receipts/descriptors retain attribution, nothing is
//! replayed, and a fresh delivery gets only winner prefix plus a new action id.
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::testing::ActScript, obs::EventKind};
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
            "combined worker timeout; events: {:?}",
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
    let Ok(dir) = std::env::var("HR_COMBINED_DIR") else { return; };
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

    // Late A now submits its own click; the adapter holds it without answering.
    click_tool(&late, "late-click");
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1 && device.held_tickets().len() == 1
    });
    assert!(!host.checkpoint_failed(), "checkpoint with winner Applied + late Pending is valid");
    // Exit without Drop/final flush or receipt: real hard kill after a normal
    // end-of-step write-ahead checkpoint containing the held pending ticket.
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
fn combined_winner_applied_archive_commit_and_late_pending_hardkill_recovers_without_replay_and_new_delivery_uses_only_winner() {
    let dir = std::env::temp_dir().join(format!(
        "hr-combined-winner-late-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "combined_winner_late::hard_kill_worker", "--nocapture"])
        .env("HR_COMBINED_DIR", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn().expect("spawn combined winner-late child");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() { break status; }
        if Instant::now() > deadline { let _ = child.kill(); let out = child.wait_with_output().unwrap(); panic!("combined worker timeout: {}", String::from_utf8_lossy(&out.stderr)); }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.code() != Some(74) {
        let out = child.wait_with_output().unwrap();
        panic!("combined worker did not reach the hard-kill window: {status}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert!(dir.join("state.json.lock").exists(), "hard-killed child leaves its owner lock marker");

    // Only durable state files are read here: winner Applied and late Pending
    // receipts are already in state.json with distinct action ids/tickets.
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    let raw_applied = raw_records.iter().find(|r| r["outcome"] == "applied").expect("winner applied receipt persisted");
    let raw_pending = raw_records.iter().find(|r| r["outcome"] == "pending").expect("late pending receipt persisted");
    assert_eq!(raw_applied["round"], json!(2), "winner is round B=2: {raw_applied:?}");
    assert_eq!(raw_pending["round"], json!(1), "late is round A=1: {raw_pending:?}");
    assert!(raw_applied["ticket"].as_u64().is_some(), "winner receipt has ticket: {raw_applied:?}");
    assert!(raw_pending["ticket"].as_u64().is_some(), "late pending has ticket: {raw_pending:?}");
    assert_ne!(raw_applied["ticket"], raw_pending["ticket"], "distinct adapter tickets");
    assert_eq!(raw_applied["invocation"], serde_json::Value::Null);
    assert_eq!(raw_pending["invocation"], serde_json::Value::Null);
    assert_eq!(raw_applied["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_pending["effect_id"], json!(1), "late own effect id 1");
    assert_eq!(raw_applied["id"]["session"], raw_pending["id"]["session"], "same host lineage session");
    assert_ne!(raw_applied["id"], raw_pending["id"], "action ids differ by stream/call despite same local effect id");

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
    let chain = host.archive().chain(head).expect("restored archive chain");
    assert!(!chain.is_empty() && chain.contains(&head), "chain contains winner head: {chain:?}");

    // Durable receipts: winner Applied retained, late Pending normalized to Uncertain,
    // original session/stream/call/round/effect/invocation/ticket/trigger preserved.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner applied + late pending->uncertain: {records:?}");
    let applied_rec = records.iter().find(|r| r.round == Some(2)).expect("winner applied record round2");
    let late_rec = records.iter().find(|r| r.round == Some(1)).expect("late recovered record round1");
    assert_eq!(applied_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(late_rec.outcome, DeviceOutcome::Uncertain, "Pending receipt must become Uncertain after restart");
    assert_eq!(json!(applied_rec.id), raw_applied["id"], "winner action_id unchanged by recovery");
    assert_eq!(json!(late_rec.id), raw_pending["id"], "late action_id unchanged by recovery");
    assert_eq!(applied_rec.ticket, raw_applied["ticket"].as_u64());
    assert_eq!(late_rec.ticket, raw_pending["ticket"].as_u64());
    assert_eq!(json!(applied_rec.trigger), raw_applied["trigger"], "winner trigger attribution preserved");
    assert_eq!(json!(late_rec.trigger), raw_pending["trigger"], "late trigger attribution preserved");
    assert_eq!(applied_rec.effect_id, 1); assert_eq!(late_rec.effect_id, 1);
    assert_eq!(applied_rec.invocation, None); assert_eq!(late_rec.invocation, None);
    assert_eq!(applied_rec.round, Some(2)); assert_eq!(late_rec.round, Some(1));
    assert_eq!(applied_rec.trigger, report.restored_triggers[0]);
    let old_session = applied_rec.id.session;
    assert_eq!(late_rec.id.session, old_session);
    assert_ne!(applied_rec.id, late_rec.id);
    assert_ne!(applied_rec.ticket, late_rec.ticket);

    // Recovery descriptors: late work appears once per authoritative category,
    // correctly attributed; winner committed round has no pending descriptor.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    let interrupted_models: Vec<_> = report.interrupted.iter().filter(|i| i.kind == "model_request").collect();
    assert_eq!(interrupted_models.len(), 1, "late model request descriptor exactly once: {report:?}");
    let interrupted = interrupted_models[0];
    assert_eq!(interrupted.round, Some(1)); assert_eq!(interrupted.round_root, Some(1)); assert_eq!(interrupted.epoch, Some(1));
    assert_eq!(interrupted.trigger, Some(report.restored_triggers[0].clone()));
    let uncertain_devices: Vec<_> = report.uncertain.iter().filter(|i| i.kind == "device_effect").collect();
    assert_eq!(uncertain_devices.len(), 1, "late pending device descriptor exactly once: {report:?}");
    let uncertain = uncertain_devices[0];
    assert_eq!(uncertain.round, Some(1), "late device descriptor round B? no A=1: {uncertain:?}");
    assert_eq!(uncertain.round_root, Some(1)); assert_eq!(uncertain.epoch, Some(1));
    assert_eq!(uncertain.trigger, Some(report.restored_triggers[0].clone()));
    let pending_items: Vec<_> = report.interrupted.iter().chain(report.abandoned.iter()).chain(report.uncertain.iter()).collect();
    let mut keys: Vec<_> = pending_items.iter().map(|i| (i.kind.clone(), i.id.clone())).collect();
    let total = keys.len(); keys.sort(); keys.dedup();
    assert_eq!(keys.len(), total, "every recovery descriptor listed at most once: {report:?}");
    assert!(pending_items.iter().all(|i| i.round != Some(2)), "winner committed round2 has no pending descriptor: {report:?}");
    assert_eq!(report.interrupted.len(), 1, "only late open model request interrupted: {report:?}");
    assert_eq!(report.uncertain.len(), 1, "only late pending device effect uncertain: {report:?}");
    assert!(report.uncertain.iter().all(|i| i.kind == "device_effect" && i.round == Some(1)));

    // Paused recovery and explicit resume issue no action/model request.
    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused recovery ignores new delivery");
    host.step(NOW + 51_000);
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
    assert_eq!(device.acts().len(), 1, "only the fresh click replayed? no old action");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), 3, "old two receipts retained plus one fresh receipt: {after:?}");
    assert!(after.contains(&applied_rec), "old winner applied receipt remains queryable unchanged");
    assert!(after.contains(&late_rec), "old late uncertain receipt remains queryable unchanged");
    let fresh = after.iter().find(|r| r.id != applied_rec.id && r.id != late_rec.id).expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session: {} > {old_session}", fresh.id.session);
    assert!(fresh.ticket.is_some(), "fresh receipt has ticket: {fresh:?}");
    assert_eq!(fresh.effect_id, 1);
    assert_eq!(fresh.invocation, None);
    assert_eq!(fresh.trigger, applied_rec.trigger);

    println!("COMBINED_WINNER_LATE winner_id={:?} winner_ticket={:?} winner_round={:?} late_id={:?} late_ticket={:?} late_outcome={:?} late_round={:?} fresh_id={:?} fresh_ticket={:?} old_session={} fresh_session={} archive_head={} archive_chain_len={} interrupted={} uncertain={} abandoned={}", applied_rec.id, applied_rec.ticket, applied_rec.round, late_rec.id, late_rec.ticket, late_rec.outcome, late_rec.round, fresh.id, fresh.ticket, old_session, fresh.id.session, head, chain.len(), report.interrupted.len(), report.uncertain.len(), report.abandoned.len());
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
