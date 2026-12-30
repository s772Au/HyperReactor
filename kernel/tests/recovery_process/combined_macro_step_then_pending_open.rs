//! Combined hard-kill window with a late second-Trigger model round whose
//! own stream is still open that invokes a local macro whose model step
//! completes and then advances to a second effect click that stays Pending:
//! winner B (model) Applied + archive committed; a second model Trigger's
//! round calls the published press_wait_press macro without completing its own
//! stream, its first click is answered Applied, its own ask model step stream
//! delivers text and completes, and the dependent second click reaches the
//! held adapter and stays Pending when the child is killed. Durable-only reopen
//! keeps the winner and first macro Applied receipts, turns the second macro
//! Pending receipt Uncertain, keeps no coarse model_round (the live granular
//! model_request covers it) plus one generic macro_invocations item
//! (invocation#0) and one pending device effect, reports one interrupted
//! model_request, one abandoned macro invocation and one uncertain macro
//! device effect (all T2), restores the macro definition/grant, keeps only the
//! winner archive prefix, replays nothing on pause/resume, and fresh deliveries
//! start new model and both macro clicks with their model step.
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
            "combined macro step-then-pending-open worker timeout; events: {:?}",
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
        arguments: r#"{"id":"press_wait_press","args":[]}"#.into(),
    }));
}

fn press_wait_press_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press_wait_press");
    def["returns"] = json!("text");
    def["required_rights"] = json!(["hid", "inference"]);
    def["effects"] = json!({"actions":["click"],"resources":["hid"],"max_effects":2,"allow_high_risk":false});
    def["budget"]["max_effects"] = json!(2);
    def["budget"]["max_steps"] = json!(6);
    def["steps"] = json!([
        {"id":"press1","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
        {"id":"ask","after":["press1"],"rights":["inference"],"output":{"name":"answer","ty":"text"},"body":{"kind":"model","prompt":"wait for model","effort":"low","tools":[],"inputs":[]}},
        {"id":"press2","after":["ask"],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":12,"y":22},"resources":["hid"],"high_risk":false}},
        {"id":"done","after":["press2"],"rights":[],"body":{"kind":"return","value":{"$step":"ask"}}}
    ]);
    def
}
fn macro_trigger() -> TriggerConfig {
    let mut c = llm_flow_trigger(&["macro"], "invoke macro");
    c.source.external = Some(ExternalSpec { channel: "macro-go".into() });
    c
}

fn open_combined_macro(dir: &Path, device: Arc<RecordingDevice>, streams: Arc<Streams>) -> (Host, Handle, Handle) {
    let mut host = open_point(dir, "combined-macro-step-then-pending-open", registry(), Some(streams), device);
    let t1 = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(llm_flow_trigger(&["click"], "observe")), NOW).unwrap();
    let t2 = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(macro_trigger()), NOW).unwrap();
    let def: MacroDef = serde_json::from_value(press_wait_press_def()).expect("valid press_wait_press macro definition");
    host.macro_runner_mut().publish_approved(def, NOW).expect("host trusts and publishes press_wait_press macro");
    host.macro_runner_mut().grant(None, Principal::Trigger(t2), "press_wait_press", 1, Level::Use, NOW).expect("grant press_wait_press to T2");
    until(&mut host, NOW + 1, |h| h.scene().observed);
    (host, t1, t2)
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
                arguments: r#"{"id":"press_wait_press","args":[]}"#.into(),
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
        .expect("spawn combined macro step-then-pending-open child");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("combined macro step-then-pending-open worker timeout: {}", String::from_utf8_lossy(&out.stderr));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.code() != Some(74) {
        let out = child.wait_with_output().unwrap();
        panic!(
            "combined macro step-then-pending-open worker did not reach the hard-kill window: {status}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(dir.join("state.json.lock").exists(), "hard-killed child leaves its owner lock marker");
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
fn macro_step_then_pending_open_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MACRO_STEP_THEN_PENDING_OPEN_DIR") else { return; };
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
    // press_wait_press. The first click is answered Applied, the macro ask
    // model step stream completes with text, and the dependent second click
    // reaches the held adapter and stays Pending at the kill.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 20), 1);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 2);
    let late = streams.0.lock().unwrap()[1].clone();
    macro_call(&late, "late-macro");
    until(&mut host, NOW + 22, |_| device.held_tickets().len() == 1 && device.acts().len() == 2);
    let first_ticket = device.held_tickets()[0];
    assert!(device.answer_held(first_ticket, ActScript::applied()), "answer first macro held click as applied");
    until(&mut host, NOW + 23, |h| {
        streams.0.lock().unwrap().len() == 3
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2) && r.effect_id == 1)
    });
    assert_eq!(host.pending_device_effects(), 0, "first macro click already settled Applied");
    let step = streams.0.lock().unwrap()[2].clone();
    assert!(step.send(TransportEvent::TextDelta("macro-step-answer".into())));
    assert!(step.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 24, |h| {
        h.pending_device_effects() == 1
            && device.held_tickets().len() == 1
            && device.acts().len() == 3
            && h.device_receipts().any(|r| r.round == Some(2) && r.effect_id == 2 && r.outcome == DeviceOutcome::Pending)
    });
    assert!(
        !host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::Other("macro.finished".into())),
        "macro is still waiting on its second click at the kill"
    );
    assert!(
        host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundStarted && e.round == Some(2)),
        "late macro model round started"
    );
    assert_eq!(host.device_receipts().count(), 3, "winner Applied, first macro click Applied and second macro click Pending are queryable");
    host.step(NOW + 25);
    let rev = host.checkpoint_now().expect("checkpoint during pending second macro click after completed model step");
    assert!(rev >= 1);
    assert_eq!(host.pending_device_effects(), 1, "one macro click is still device-pending at the kill");
    assert_eq!(device.held_tickets().len(), 1, "adapter still holds the second macro ticket");
    assert_eq!(device.acts().len(), 3, "winner, first macro click and second macro click each reached the device once");
    assert!(!host.checkpoint_failed(), "checkpoint with winner archive and pending second macro click is valid");
    std::process::exit(74);
}
fn assert_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 3, "three durable receipts before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(1)).expect("winner receipt persisted").clone();
    let raw_macro1 = raw_records.iter().find(|r| r["round"] == json!(2) && r["effect_id"] == json!(1)).expect("first macro receipt persisted").clone();
    let raw_macro2 = raw_records.iter().find(|r| r["round"] == json!(2) && r["effect_id"] == json!(2)).expect("second macro receipt persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_macro1["outcome"], json!("applied"), "first macro click was already answered Applied before the kill");
    assert_eq!(raw_macro2["outcome"], json!("pending"), "second macro click is adapter-pending before the kill");
    assert!(raw_winner["ticket"].as_u64().is_some() && raw_macro1["ticket"].as_u64().is_some() && raw_macro2["ticket"].as_u64().is_some());
    assert_ne!(raw_winner["ticket"], raw_macro1["ticket"], "distinct adapter tickets");
    assert_ne!(raw_macro1["ticket"], raw_macro2["ticket"], "distinct macro tickets");
    assert_ne!(raw_winner["ticket"], raw_macro2["ticket"], "distinct adapter tickets");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_macro1["invocation"], json!(1), "first macro receipt carries its invocation id");
    assert_eq!(raw_macro2["invocation"], json!(1), "second macro receipt carries its invocation id");
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_macro1["effect_id"], json!(1), "first macro action uses effect id 1");
    assert_eq!(raw_macro2["effect_id"], json!(2), "second macro action uses effect id 2");
    assert_eq!(raw_winner["id"]["session"], raw_macro1["id"]["session"], "same host lineage session");
    assert_eq!(raw_macro1["id"]["session"], raw_macro2["id"]["session"], "same host lineage session");
    assert_ne!(raw_winner["id"], raw_macro1["id"], "action ids differ by stream");
    assert_ne!(raw_macro1["id"], raw_macro2["id"], "macro action ids differ by effect step");
    let pending = &raw["payload"]["pending"];
    assert!(pending["model_rounds"].as_array().expect("durable model_rounds").is_empty(), "the live granular model_request covers the coarse model round: {}", pending["model_rounds"]);
    let macro_invocations = pending["macro_invocations"].as_array().expect("durable macro_invocations");
    assert_eq!(macro_invocations.len(), 1, "one coarse macro invocation item remains after the macro model step completed: {macro_invocations:?}");
    assert_eq!(macro_invocations[0]["kind"], json!("macro_invocation"));
    assert_eq!(macro_invocations[0]["id"], json!("invocation#0"));
    assert_eq!(macro_invocations[0]["macro_id"], json!("press_wait_press"));
    assert_eq!(macro_invocations[0]["macro_version"], json!(1));
    assert_eq!(macro_invocations[0]["round"], json!(2));
    assert_eq!(macro_invocations[0]["round_root"], json!(2));
    assert_eq!(macro_invocations[0]["trigger"], raw_macro1["trigger"]);
    assert_eq!(macro_invocations[0]["epoch"], json!(1));
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty());
    let macro_trigger = raw_macro1["trigger"].clone();
    assert_ne!(macro_trigger, raw_winner["trigger"], "late macro belongs to the second Trigger");
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert_eq!(dispatches.len(), 1, "only the live granular caller model_request descriptor remains: {dispatches:?}");
    assert!(
        !dispatches.iter().any(|d| d["kind"] == json!("macro_model_step")),
        "completed macro model step clears the granular macro_model_step descriptor: {dispatches:?}"
    );
    assert!(
        !dispatches.iter().any(|d| d["kind"] == json!("macro_invocation")),
        "no granular macro_invocation dispatch remains after the macro model step completed: {dispatches:?}"
    );
    let request = &dispatches[0];
    assert_eq!(request["kind"], json!("model_request"));
    assert_eq!(request["id"], json!("model:round:2"));
    assert_eq!(request["round"], json!(2));
    assert_eq!(request["round_root"], json!(2));
    assert_eq!(request["trigger"], raw_macro1["trigger"]);
    assert_eq!(request["epoch"], json!(2));
    let device_effects = pending["device_effects"].as_array().expect("durable device_effects");
    assert_eq!(device_effects.len(), 1, "only the pending second macro click descriptor remains: {device_effects:?}");
    assert_eq!(device_effects[0]["kind"], json!("device_effect"));
    assert_eq!(device_effects[0]["id"], json!("pending:0"));
    assert_eq!(device_effects[0]["round"], json!(2));
    assert_eq!(device_effects[0]["round_root"], json!(2));
    assert_eq!(device_effects[0]["trigger"], raw_macro1["trigger"]);
    assert_eq!(device_effects[0]["epoch"], json!(2));
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");
    (raw_winner, raw_macro1, raw_macro2)
}

fn assert_receipt_attribution(rec: &hyperreactor_kernel::checkpoint::DeviceRecord, raw: &serde_json::Value) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    assert_eq!(json!(rec.effect_id), raw["effect_id"], "effect id preserved");
    assert_eq!(json!(rec.invocation), raw["invocation"], "macro invocation id preserved");
}


#[test]
fn combined_winner_committed_and_late_macro_step_returned_then_second_click_pending_with_open_caller_hardkill_recovers_granular_request_without_replay() {
    let dir = temp_dir("macro-step-then-pending-open");
    spawn_child("combined_macro_step_then_pending_open::macro_step_then_pending_open_worker", "HR_COMBINED_MACRO_STEP_THEN_PENDING_OPEN_DIR", &dir);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_macro1, raw_macro2) = assert_raw_receipts(&raw);

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-macro-step-then-pending-open", registry(), Some(transport.clone()), device.clone());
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
    assert!(!t2_prefix.contains("late-macro"), "pending late macro attempt is not in the macro Trigger archive prefix: {t2_prefix}");
    assert!(!t2_prefix.contains("macro-step-answer"), "macro model step answer is not in the macro Trigger archive prefix: {t2_prefix}");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");

    assert_eq!(report.interrupted.len(), 1, "one interrupted granular late model request: {report:?}");
    assert_eq!(report.interrupted[0].kind, "model_request");
    assert_eq!(report.interrupted[0].id, "model:round:2");
    assert_eq!(report.interrupted[0].round, Some(2));
    assert_eq!(report.interrupted[0].round_root, Some(2));
    assert_eq!(report.interrupted[0].trigger, Some(hc_t2.clone()), "late model round attributed to T2");
    assert_eq!(report.interrupted[0].epoch, Some(2));
    assert_eq!(report.abandoned.len(), 1, "one abandoned macro invocation: {report:?}");
    assert_eq!(report.abandoned[0].kind, "macro_invocation");
    assert_eq!(report.abandoned[0].id, "invocation#0");
    assert_eq!(report.abandoned[0].round, Some(2));
    assert_eq!(report.abandoned[0].round_root, Some(2));
    assert_eq!(report.abandoned[0].trigger, Some(hc_t2.clone()), "macro invocation attributed to T2");
    assert_eq!(report.abandoned[0].macro_id.as_deref(), Some("press_wait_press"));
    assert_eq!(report.abandoned[0].macro_version, Some(1));
    assert_eq!(report.abandoned[0].epoch, Some(1));
    assert_eq!(report.uncertain.len(), 1, "one uncertain macro device effect: {report:?}");
    assert_eq!(report.uncertain[0].kind, "device_effect");
    assert_eq!(report.uncertain[0].id, "pending:0");
    assert_eq!(report.uncertain[0].round, Some(2));
    assert_eq!(report.uncertain[0].round_root, Some(2));
    assert_eq!(report.uncertain[0].trigger, Some(hc_t2.clone()), "macro device effect attributed to T2");
    assert_eq!(report.uncertain[0].epoch, Some(2));

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 3, "exactly winner applied + first macro applied + second macro uncertain receipts: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(1)).expect("winner record round1").clone();
    let macro1_rec = records.iter().find(|r| r.round == Some(2) && r.effect_id == 1).expect("first macro record round2 effect1").clone();
    let macro2_rec = records.iter().find(|r| r.round == Some(2) && r.effect_id == 2).expect("second macro record round2 effect2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(macro1_rec.outcome, DeviceOutcome::Applied, "first applied macro receipt stays Applied on reopen");
    assert_eq!(macro2_rec.outcome, DeviceOutcome::Uncertain, "pending second macro receipt becomes Uncertain on reopen");
    assert_receipt_attribution(&winner_rec, &raw_winner);
    assert_receipt_attribution(&macro1_rec, &raw_macro1);
    assert_receipt_attribution(&macro2_rec, &raw_macro2);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(macro1_rec.trigger, hc_t2);
    assert_eq!(macro2_rec.trigger, hc_t2);
    assert_eq!(winner_rec.invocation, None);
    assert_eq!(macro1_rec.invocation, Some(1));
    assert_eq!(macro2_rec.invocation, Some(1));
    let old_session = winner_rec.id.session;
    assert_eq!(macro1_rec.id.session, old_session);
    assert_eq!(macro2_rec.id.session, old_session);
    assert_ne!(winner_rec.id, macro1_rec.id);
    assert_ne!(macro1_rec.id, macro2_rec.id);
    assert_ne!(winner_rec.ticket, macro1_rec.ticket);
    assert_ne!(macro1_rec.ticket, macro2_rec.ticket);

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused winner Trigger ignores delivery");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 50_500), 0, "paused macro Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 3, "still exactly winner+macro receipts");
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
    assert_eq!(fresh_model.invocation, None);

    // Fresh macro delivery: the restored press_wait_press macro runs its first
    // click, its model step and its dependent second click anew; the old applied
    // and pending macro actions are not replayed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 70_000), 1, "resumed macro Trigger accepts new delivery");
    wait_until(&mut host, NOW + 71_000, |h| {
        device.acts().len() == 3 && h.device_receipts().count() == 6 && h.rounds().is_empty() && h.llm_rounds().is_empty()
    }, "fresh macro delivery settles with two new applied clicks and its model step");
    let final_requests = transport.requests();
    assert!(final_requests.len() >= 2, "fresh requests include one per Trigger; old macro work not replayed: {}", final_requests.len());
    let macro_input = serde_json::to_string(&final_requests[1].input).unwrap();
    assert!(!macro_input.contains("committed-winner"), "second Trigger fresh request does not borrow the winner prefix: {macro_input}");
    assert!(!macro_input.contains("late-macro"), "second Trigger fresh request does not replay the pending late macro attempt: {macro_input}");
    assert!(!macro_input.contains("macro-step-answer"), "second Trigger fresh request does not replay the old macro model step answer: {macro_input}");
    let final_records: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(final_records.contains(rec), "old receipt remains queryable after fresh macro work: {rec:?}");
    }
    let fresh_macro: Vec<_> = final_records.iter().filter(|r| !after_model.contains(r)).collect();
    assert_eq!(fresh_macro.len(), 2, "two fresh macro receipts: {fresh_macro:?}");
    for rec in &fresh_macro {
        assert_eq!(rec.outcome, DeviceOutcome::Applied);
        assert_eq!(rec.trigger, hc_t2);
        assert!(rec.invocation.is_some(), "fresh macro receipt carries an invocation id: {rec:?}");
        assert!(rec.id.session > old_session);
        assert_ne!(rec.id, fresh_model.id);
    }
    assert_eq!(fresh_macro[0].invocation, fresh_macro[1].invocation, "both fresh macro actions share one fresh invocation");
    assert_ne!(fresh_macro[0].id, fresh_macro[1].id);
    assert_eq!(fresh_macro[0].effect_id, 1);
    assert_eq!(fresh_macro[1].effect_id, 2);
    assert_eq!(device.acts().len(), 3, "one fresh model click and two fresh macro clicks only");
    let macro_events = host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::Other("macro.invoked".into())).count();
    assert_eq!(macro_events, 1, "the restored macro ran once for the fresh delivery only");
    assert!(
        host.bus().snapshot(0).iter().any(|e| e.kind == EventKind::Other("macro.finished".into()) && e.data["kind"] == json!("returned") && e.data["value"] == json!("fresh-macro-step")),
        "fresh macro ran its model step and returned its answer after the second click"
    );
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
