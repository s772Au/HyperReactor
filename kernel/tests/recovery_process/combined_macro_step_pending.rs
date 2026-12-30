//! Combined hard-kill window with a late second-Trigger model round whose
//! stream is still open that invokes a local macro whose effect click is already
//! Applied while the macro waits on its own unfinished model step:
//! winner B (model) Applied + archive committed; a second model Trigger's
//! round calls the published press_then_wait macro without completing its own
//! stream, its click is answered Applied, and the macro's next model step waits
//! on an unfinished stream when the child is killed. Durable-only reopen keeps
//! both Applied receipts with their original attribution, keeps no coarse
//! descriptors and reports the live granular model_request and macro_model_step
//! dispatches once, keeps only the winner archive prefix, replays nothing on
//! pause/resume, and fresh deliveries start new model and macro actions.
use super::*;
use hyperreactor_kernel::{Handle, checkpoint::DeviceOutcome, host::testing::ActScript, obs::EventKind};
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
            "combined macro step-pending worker timeout; events: {:?}",
            h.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>()
        );
        h.step(now);
        std::thread::yield_now();
    }
}

fn wait_until(h: &mut Host, mut now: u64, f: impl Fn(&Host) -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f(h) {
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {what}; events={:?}",
            h.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>()
        );
        h.step(now);
        now = now.saturating_add(1_000);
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

fn macro_call(sink: &EventSink, id: &str) {
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: id.into(),
        name: "macro".into(),
        arguments: r#"{"id":"press_then_wait","args":[]}"#.into(),
    }));
}

fn press_then_wait_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press_then_wait");
    def["returns"] = json!("text");
    def["required_rights"] = json!(["hid", "inference"]);
    def["effects"] = json!({"actions":["click"],"resources":["hid"],"max_effects":1,"allow_high_risk":false});
    def["budget"]["max_effects"] = json!(1);
    def["steps"] = json!([
        {"id":"press","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
        {"id":"ask","after":["press"],"rights":["inference"],"output":{"name":"answer","ty":"text"},"body":{"kind":"model","prompt":"wait for model","effort":"low","tools":[],"inputs":[]}},
        {"id":"done","after":["ask"],"rights":[],"body":{"kind":"return","value":{"$step":"ask"}}}
    ]);
    def
}

fn macro_trigger() -> TriggerConfig {
    let mut c = llm_flow_trigger(&["macro"], "invoke macro");
    c.source.external = Some(ExternalSpec { channel: "macro-go".into() });
    c
}

fn open_combined_macro(dir: &Path, device: Arc<RecordingDevice>, streams: Arc<Streams>) -> (Host, Handle, Handle) {
    let mut host = open_point(dir, "combined-macro-step-pending", registry(), Some(streams), device);
    let t1 = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(llm_flow_trigger(&["click"], "observe")), NOW).unwrap();
    let t2 = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(macro_trigger()), NOW).unwrap();
    let def: MacroDef = serde_json::from_value(press_then_wait_def()).expect("valid press_then_wait macro definition");
    host.macro_runner_mut().publish_approved(def, NOW).expect("host trusts and publishes press_then_wait macro");
    host.macro_runner_mut().grant(None, Principal::Trigger(t2), "press_then_wait", 1, Level::Use, NOW).expect("grant press_then_wait to T2");
    until(&mut host, NOW + 1, |h| h.scene().observed);
    (host, t1, t2)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hr-combined-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn macro_step_pending_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MACRO_STEP_PENDING_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let (mut host, _t1, _t2) = open_combined_macro(&dir, device.clone(), streams.clone());

    // Winner model round 1: commit its output and apply its held click.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let winner = streams.0.lock().unwrap()[0].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click");
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 12, |_| device.held_tickets().len() == 1);
    let winner_ticket = device.held_tickets()[0];
    assert!(device.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 13, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(1))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");

    // Late model round 2 (T2): its own stream stays open when it calls
    // press_then_wait, its click is answered Applied, and its macro model step
    // waits on an unfinished stream when the child checkpoints.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 20), 1);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 2);
    let late = streams.0.lock().unwrap()[1].clone();
    macro_call(&late, "late-macro");
    until(&mut host, NOW + 22, |_| device.held_tickets().len() == 1 && device.acts().len() == 2);
    let macro_ticket = device.held_tickets()[0];
    assert!(device.answer_held(macro_ticket, ActScript::applied()), "answer macro held click as applied");
    until(&mut host, NOW + 23, |h| {
        streams.0.lock().unwrap().len() == 3
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2))
    });
    assert_eq!(host.pending_device_effects(), 0, "macro click already settled Applied");
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && e.round == Some(2)),
        "late caller round is still open at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| e.round == Some(2)).map(|e| e.kind.to_string()).collect::<Vec<_>>()
    );
    host.step(NOW + 24);
    host.step(NOW + 25);
    let rev = host.checkpoint_now().expect("checkpoint during waiting macro model step with open caller");
    assert!(rev >= 1);
    assert!(!host.checkpoint_failed(), "checkpoint with winner archive and waiting macro model step is valid");
    std::process::exit(74);
}

fn fresh_transport() -> Arc<ScriptedTransport> {
    Arc::new(ScriptedTransport::new(vec![
        vec![
            Step::Event(TransportEvent::FunctionArgsDone {
                call_id: "fresh-click".into(),
                name: "click".into(),
                arguments: r#"{"x":31,"y":41}"#.into(),
            }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![
            Step::Event(TransportEvent::FunctionArgsDone {
                call_id: "fresh-macro".into(),
                name: "macro".into(),
                arguments: r#"{"id":"press_then_wait","args":[]}"#.into(),
            }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![
            Step::Event(TransportEvent::TextDelta("fresh-macro-step".into())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![Step::Event(TransportEvent::Completed { usage: None })],
    ]))
}

fn spawn_child(worker: &str, env_key: &str, dir: &Path) {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", worker, "--nocapture"])
        .env(env_key, dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn combined macro step-pending child");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("combined macro step-pending worker timeout: {}", String::from_utf8_lossy(&out.stderr));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.code() != Some(74) {
        let out = child.wait_with_output().unwrap();
        panic!(
            "combined macro step-pending worker did not reach the hard-kill window: {status}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(dir.join("state.json.lock").exists(), "hard-killed child leaves its owner lock marker");
}

fn assert_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 2, "two durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(1)).expect("winner receipt persisted").clone();
    let raw_macro = raw_records.iter().find(|r| r["round"] == json!(2)).expect("macro receipt persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_macro["outcome"], json!("applied"), "macro click was already answered Applied before the kill");
    assert!(raw_winner["ticket"].as_u64().is_some() && raw_macro["ticket"].as_u64().is_some());
    assert_ne!(raw_winner["ticket"], raw_macro["ticket"], "distinct adapter tickets");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_macro["invocation"], json!(1), "macro receipt carries its invocation id");
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_macro["effect_id"], json!(1), "macro own effect id 1");
    assert_eq!(raw_winner["id"]["session"], raw_macro["id"]["session"], "same host lineage session");
    assert_ne!(raw_winner["id"], raw_macro["id"], "action ids differ by stream");
    let pending = &raw["payload"]["pending"];
    assert!(pending["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "both live granular descriptors cover the coarse model round: {}", pending["model_rounds"]);
    assert!(pending["macro_invocations"].as_array().expect("durable macro_invocations").is_empty(), "granular macro model step covers the active macro: {}", pending["macro_invocations"]);
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty());
    assert!(pending["device_effects"].as_array().expect("durable device_effects").is_empty(), "no pending device descriptor after Applied macro click: {}", pending["device_effects"]);
    let macro_trigger = raw_macro["trigger"].clone();
    assert_ne!(macro_trigger, raw_winner["trigger"], "late macro belongs to the second Trigger");
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert_eq!(dispatches.len(), 2, "both live granular descriptors remain: {dispatches:?}");
    let request = dispatches.iter().find(|d| d["kind"] == json!("model_request")).expect("unfinished caller model_request descriptor");
    assert_eq!(request["id"], json!("model:round:2"));
    assert_eq!(request["round"], json!(2));
    assert_eq!(request["round_root"], json!(2));
    assert_eq!(request["trigger"], macro_trigger, "caller model request attributed to T2");
    assert_eq!(request["epoch"], json!(2));
    let step = dispatches.iter().find(|d| d["kind"] == json!("macro_model_step")).expect("unfinished macro_model_step descriptor");
    assert_eq!(step["id"], json!("macro:model_step:1:ask:2"));
    assert_eq!(step["macro_id"], json!("press_then_wait"));
    assert_eq!(step["macro_version"], json!(1));
    assert_eq!(step["round"], json!(2));
    assert_eq!(step["round_root"], json!(2));
    assert_eq!(step["trigger"], macro_trigger, "macro model step attributed to T2");
    assert_eq!(step["epoch"], json!(1));
    assert_ne!(request["id"], step["id"], "distinct granular descriptors");
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");
    (raw_winner, raw_macro)
}

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(rec.effect_id, 1);
    assert_eq!(json!(rec.invocation), raw["invocation"], "macro invocation id preserved");
}

#[test]
fn combined_winner_committed_and_late_macro_step_pending_with_open_caller_hardkill_recovers_granular_dispatches_without_replay() {
    let dir = temp_dir("macro-step-pending");
    spawn_child("combined_macro_step_pending::macro_step_pending_worker", "HR_COMBINED_MACRO_STEP_PENDING_DIR", &dir);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_macro) = assert_raw_receipts(&raw);

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-macro-step-pending", registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored winner Trigger label");
    let t2 = host.harness().resolve("T2").expect("stable restored macro Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(report.restored_triggers.len(), 2, "both triggers restored: {:?}", report.restored_triggers);
    let hc_t1 = report.restored_triggers.iter().find(|h| h.slot == t1.slot()).cloned().expect("winner Trigger restored in its slot");
    let hc_t2 = report.restored_triggers.iter().find(|h| h.slot == t2.slot()).cloned().expect("macro Trigger restored in its slot");
    assert_eq!(report.restored_macros, 1, "published macro definition restored: {report:?}");
    assert_eq!(report.restored_macro_grants, 1, "macro use grant restored: {report:?}");
    assert_eq!(report.restart_policy, "pause");
    for handle in [t1, t2] {
        assert_eq!(host.kernel().state(handle).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");
    }
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let raw_heads = raw["payload"]["archive"]["heads"].as_array().expect("durable archive heads");
    let raw_t2_head = raw_heads.iter().find(|h| h["handle"]["slot"] == json!(t2.slot())).expect("macro Trigger durable head")["node"].clone();
    let t2_head = host.archive().head(Some(t2)).expect("macro Trigger durable head restored");
    assert_eq!(json!(t2_head), raw_t2_head, "late round was uncommitted before the kill, so T2 head stays at its base");
    let t2_prefix = serde_json::to_string(&host.archive().prefix(t2_head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(!t2_prefix.contains("late-macro"), "late macro call is not in the macro Trigger archive prefix: {t2_prefix}");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");

    assert_eq!(report.interrupted.len(), 2, "both live granular model dispatches reported once: {report:?}");
    let req = report.interrupted.iter().find(|i| i.kind == "model_request").expect("interrupted caller model_request report item");
    assert_eq!(req.id, "model:round:2");
    assert_eq!(req.round, Some(2));
    assert_eq!(req.round_root, Some(2));
    assert_eq!(req.trigger, Some(hc_t2.clone()), "late model request attributed to T2");
    assert_eq!(req.epoch, Some(2));
    let step_rep = report.interrupted.iter().find(|i| i.kind == "macro_model_step").expect("interrupted macro_model_step report item");
    assert_eq!(step_rep.id, "macro:model_step:1:ask:2");
    assert_eq!(step_rep.round, Some(2));
    assert_eq!(step_rep.round_root, Some(2));
    assert_eq!(step_rep.trigger, Some(hc_t2.clone()), "macro model step attributed to T2");
    assert_eq!(step_rep.macro_id.as_deref(), Some("press_then_wait"));
    assert_eq!(step_rep.macro_version, Some(1));
    assert_eq!(step_rep.epoch, Some(1));
    assert_ne!(req.id, step_rep.id, "every interrupted item unique");
    assert_eq!(report.abandoned.len(), 0, "granular macro model step covers the active macro invocation: {report:?}");
    assert_eq!(report.uncertain.len(), 0, "both Applied receipts are known outcomes: {report:?}");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 2, "exactly winner applied + macro applied receipt: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(1)).expect("winner record round1").clone();
    let macro_rec = records.iter().find(|r| r.round == Some(2)).expect("macro record round2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(macro_rec.outcome, DeviceOutcome::Applied, "Applied macro receipt stays Applied on reopen");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&macro_rec, &raw_macro);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(macro_rec.trigger, hc_t2);
    assert_eq!(winner_rec.invocation, None);
    assert_eq!(macro_rec.invocation, Some(1));
    let old_session = winner_rec.id.session;
    assert_eq!(macro_rec.id.session, old_session);
    assert_ne!(winner_rec.id, macro_rec.id);
    assert_ne!(winner_rec.ticket, macro_rec.ticket);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused winner Trigger ignores delivery");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 50_500), 0, "paused macro Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 2, "still exactly winner+macro receipts");
    assert!(host.bus().snapshot(0).iter().all(|e| e.kind != EventKind::Other("macro.invoked".into())), "paused step does not replay the old macro");

    host.resume_recovered(t1).unwrap();
    host.resume_recovered(t2).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    assert!(host.bus().snapshot(0).iter().all(|e| e.kind != EventKind::Other("macro.invoked".into())), "resume alone does not replay the old macro");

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
    assert_eq!(fresh_model.invocation, None);

    // Fresh macro delivery: the restored press_then_wait macro runs its click and
    // model step once; the old applied macro click and waiting step are not replayed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 70_000), 1, "resumed macro Trigger accepts new delivery");
    wait_until(&mut host, NOW + 71_000, |h| {
        device.acts().len() == 2 && h.device_receipts().count() == 4 && h.rounds().is_empty() && h.llm_rounds().is_empty()
    }, "fresh macro delivery settles with one new applied click");
    let final_requests = transport.requests();
    assert!(final_requests.len() >= 2, "fresh requests include one per Trigger; old macro work not replayed: {}", final_requests.len());
    let macro_input = serde_json::to_string(&final_requests[1].input).unwrap();
    assert!(!macro_input.contains("committed-winner"), "second Trigger fresh request does not borrow the winner prefix: {macro_input}");
    assert!(!macro_input.contains("late-macro"), "second Trigger fresh request does not replay the old late macro call: {macro_input}");
    let final_records: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(final_records.contains(rec), "old receipt remains queryable after fresh macro work: {rec:?}");
    }
    let fresh_macro = final_records.iter().find(|r| !after_model.contains(r)).expect("new macro receipt distinct");
    assert_eq!(fresh_macro.outcome, DeviceOutcome::Applied);
    assert_eq!(fresh_macro.trigger, hc_t2);
    assert!(fresh_macro.invocation.is_some(), "fresh macro receipt carries an invocation id: {fresh_macro:?}");
    assert!(fresh_macro.id.session > old_session);
    assert_ne!(fresh_macro.id, fresh_model.id);
    assert_eq!(device.acts().len(), 2, "one fresh model click and one fresh macro click only");
    let macro_events = host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::Other("macro.invoked".into())).count();
    assert_eq!(macro_events, 1, "the restored macro ran once for the fresh delivery only");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
