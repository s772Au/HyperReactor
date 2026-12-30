//! Combined hard-kill window with a late model round that invokes a local
//! macro with two device actions: the first click is already Applied and the
//! second reaches the device adapter inside send, where the child exits before
//! the Host receives a ticket, after the winner committed. Durable-only reopen
//! keeps the winner Applied receipt, the first macro Applied receipt and the
//! second macro pre-dispatch Possible record (no ticket, same invocation id),
//! reports one interrupted coarse model round, one abandoned macro invocation
//! and one uncertain device_request, restores the macro definition/grant,
//! keeps only the winner archive prefix, replays nothing on pause/resume, and
//! fresh deliveries start new model and both macro actions.
use super::*;
use hyperreactor_kernel::{
    Handle,
    adapter::{Caps, Device, DeviceMessage, DeviceRequest, Ticket},
    checkpoint::DeviceOutcome,
    host::testing::ActScript,
    obs::EventKind,
};

struct CutMacro {
    device: Arc<RecordingDevice>,
    at: usize,
}
impl Device for CutMacro {
    fn send(&self, req: DeviceRequest, now: u64) -> Ticket {
        let act = matches!(req, DeviceRequest::Act(_));
        let ticket = self.device.send(req, now);
        // The adapter accepted the request, but the bridge has neither the
        // ticket nor a receipt. No checkpoint_after_step or Host drop runs.
        if act && self.device.acts().len() == self.at {
            std::process::exit(73);
        }
        ticket
    }
    fn poll(&self) -> Vec<DeviceMessage> { self.device.poll() }
    fn cancel(&self, t: &[Ticket]) { self.device.cancel(t) }
    fn estop(&self, s: &str) { self.device.estop(s) }
    fn caps(&self) -> Caps { self.device.caps() }
}

fn macro_call(sink: &EventSink, id: &str) {
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: id.into(),
        name: "macro".into(),
        arguments: r#"{"id":"press_twice","args":[]}"#.into(),
    }));
}

fn press_twice_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press_twice");
    def["returns"] = json!("bool");
    def["required_rights"] = json!(["hid"]);
    def["effects"] = json!({"actions":["click"],"resources":["hid"],"max_effects":2,"allow_high_risk":false});
    def["budget"]["max_effects"] = json!(2);
    def["steps"] = json!([
        {"id":"press1","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
        {"id":"press2","after":["press1"],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":12,"y":22},"resources":["hid"],"high_risk":false}},
        {"id":"done","after":["press2"],"rights":[],"body":{"kind":"return","value":true}}
    ]);
    def
}

fn macro_trigger() -> TriggerConfig {
    let mut c = llm_flow_trigger(&["macro"], "invoke macro");
    c.source.external = Some(ExternalSpec { channel: "macro-go".into() });
    c
}

fn open_combined_macro(dir: &Path, device: Arc<dyn Device + Send + Sync>, streams: Arc<Streams>) -> (Host, Handle, Handle) {
    let mut host = open_point(dir, "combined-macro-twice-applied-possible", registry(), Some(streams), device);
    let t1 = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(llm_flow_trigger(&["click"], "observe")), NOW).unwrap();
    let t2 = host.register(1, Ring::Reactor, Rights::ALL, Arc::new(macro_trigger()), NOW).unwrap();
    let def: MacroDef = serde_json::from_value(press_twice_def()).expect("valid press_twice macro definition");
    host.macro_runner_mut().publish_approved(def, NOW).expect("host trusts and publishes press_twice macro");
    host.macro_runner_mut().grant(None, Principal::Trigger(t2), "press_twice", 1, Level::Use, NOW).expect("grant press_twice to T2");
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
                arguments: r#"{"id":"press_twice","args":[]}"#.into(),
            }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ],
        vec![Step::Event(TransportEvent::Completed { usage: None })],
    ]))
}

#[test]
fn macro_twice_applied_possible_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MACRO_TWICE_APPLIED_POSSIBLE_DIR") else { return; };
    let dir = PathBuf::from(dir);
    let observer = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    observer.hold_acts(true);
    let device: Arc<dyn Device + Send + Sync> = Arc::new(CutMacro { device: observer.clone(), at: 3 });
    let streams = Arc::new(Streams::default());
    let (mut host, _t1, _t2) = open_combined_macro(&dir, device, streams.clone());

    // Winner model round 1: commit its output and apply its held click.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| streams.0.lock().unwrap().len() == 1);
    let winner = streams.0.lock().unwrap()[0].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 12, |_| observer.held_tickets().len() == 1);
    let winner_ticket = observer.held_tickets()[0];
    assert!(observer.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 13, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(1))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(1))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");

    // Late model round 2 (T2): it completes its stream and calls press_twice,
    // whose first click is answered Applied and whose second click reaches the
    // adapter; the child exits inside send before the Host gets a ticket.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 20), 1);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == 2);
    let late = streams.0.lock().unwrap()[1].clone();
    macro_call(&late, "late-macro");
    assert!(late.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |_| observer.held_tickets().len() == 1 && observer.acts().len() == 2);
    let first_macro_ticket = observer.held_tickets()[0];
    assert!(observer.answer_held(first_macro_ticket, ActScript::applied()), "answer first macro held click as applied");
    // The dependent second click is dispatched only after press1 Applied; it
    // reaches the adapter and the child exits inside send before the Host gets a ticket.
    for _ in 0..4000 {
        host.step(NOW + 23);
        std::thread::sleep(Duration::from_micros(500));
    }
    panic!("macro second dispatch did not exit inside send");
}

fn assert_raw_receipts(raw: &serde_json::Value) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    assert_eq!(raw_records.len(), 3, "three durable records before recovery: {raw_records:?}");
    let raw_winner = raw_records.iter().find(|r| r["round"] == json!(1)).expect("winner receipt persisted").clone();
    let raw_macro_1 = raw_records.iter().find(|r| r["round"] == json!(2) && r["effect_id"] == json!(1)).expect("first macro receipt persisted").clone();
    let raw_macro_2 = raw_records.iter().find(|r| r["round"] == json!(2) && r["effect_id"] == json!(2)).expect("second macro pre-dispatch record persisted").clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(raw_macro_1["outcome"], json!("applied"), "first macro click was answered Applied before the kill");
    assert_eq!(raw_macro_2["outcome"], json!("possible"), "second macro click is the conservative pre-dispatch Possible entry");
    assert!(raw_winner["ticket"].as_u64().is_some(), "winner receipt has its ticket");
    assert!(raw_macro_1["ticket"].as_u64().is_some(), "first macro Applied receipt has its ticket");
    assert!(raw_macro_2["ticket"].is_null(), "second macro Possible record has no ticket: {raw_macro_2:?}");
    assert_eq!(raw_winner["invocation"], serde_json::Value::Null);
    assert_eq!(raw_macro_1["invocation"], json!(1), "first macro receipt carries its invocation id");
    assert_eq!(raw_macro_2["invocation"], json!(1), "second macro pre-dispatch record carries the same invocation id");
    assert_eq!(raw_winner["effect_id"], json!(1), "winner own effect id 1");
    assert_eq!(raw_macro_1["effect_id"], json!(1), "first macro action uses effect id 1");
    assert_eq!(raw_macro_2["effect_id"], json!(2), "second macro action uses effect id 2");
    assert_ne!(raw_winner["ticket"], raw_macro_1["ticket"]);
    assert_ne!(raw_winner["id"], raw_macro_1["id"]);
    assert_eq!(raw_winner["id"]["session"], raw_macro_1["id"]["session"], "same host lineage session");
    assert_eq!(raw_macro_1["id"]["session"], raw_macro_2["id"]["session"], "same host lineage session");
    assert_ne!(raw_macro_1["id"], raw_macro_2["id"], "action ids differ by macro step");
    assert_ne!(raw_macro_1["trigger"], raw_winner["trigger"], "late macro belongs to the second Trigger");
    assert_eq!(raw_macro_1["trigger"], raw_macro_2["trigger"], "both macro actions share the trigger");
    let pending = &raw["payload"]["pending"];
    assert!(pending["program_invocations"].as_array().expect("durable program_invocations").is_empty());
    assert!(pending["macro_invocations"].as_array().expect("durable macro_invocations").is_empty(), "granular macro_invocation covers the active macro: {}", pending["macro_invocations"]);
    let model_rounds = pending["model_rounds"].as_array().expect("durable model_rounds");
    assert_eq!(model_rounds.len(), 1, "one coarse model round descriptor remains for the completed-stream late round: {model_rounds:?}");
    assert_eq!(model_rounds[0]["kind"], json!("model_round"));
    assert_eq!(model_rounds[0]["id"], json!("round:2"));
    assert_eq!(model_rounds[0]["round"], json!(2));
    assert_eq!(model_rounds[0]["trigger"], raw_macro_2["trigger"]);
    assert_eq!(model_rounds[0]["epoch"], json!(2));
    let dispatches = pending["dispatches"].as_array().expect("durable dispatches");
    assert_eq!(dispatches.len(), 2, "macro invocation and pre-dispatch device_request descriptors remain: {dispatches:?}");
    assert!(
        dispatches.iter().any(|d| d["kind"] == json!("macro_invocation") && d["id"] == json!("macro:invocation:1") && d["macro_id"] == json!("press_twice") && d["macro_version"] == json!(1) && d["round"] == json!(2) && d["trigger"] == raw_macro_2["trigger"] && d["epoch"] == json!(1)),
        "late macro invocation descriptor persisted: {dispatches:?}"
    );
    assert!(
        dispatches.iter().any(|d| d["kind"] == json!("device_request") && d["round"] == json!(2) && d["trigger"] == raw_macro_2["trigger"]),
        "pre-dispatch device_request descriptor for the second click persisted: {dispatches:?}"
    );
    let effects = pending["device_effects"].as_array().expect("durable device_effects");
    assert!(effects.is_empty(), "first click Applied and second click has no ticket, so no device_effect pending descriptor: {effects:?}");
    assert!(pending["step_write_ahead"].is_null(), "normal checkpoint has no step write-ahead marker");
    (raw_winner, raw_macro_1, raw_macro_2)
}

#[test]
fn combined_winner_committed_and_late_macro_twice_applied_possible_hardkill_recovers_applied_possible_without_replay() {
    let dir = temp_dir("macro-twice-applied-possible");
    spawn_child("combined_macro_twice_applied_possible::macro_twice_applied_possible_worker", "HR_COMBINED_MACRO_TWICE_APPLIED_POSSIBLE_DIR", &dir, ChildExit::InsideMacroSend);
    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("state.json")).expect("read durable state")).unwrap();
    let (raw_winner, raw_macro_1, raw_macro_2) = assert_raw_receipts(&raw);

    let transport = fresh_transport();
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, "combined-macro-twice-applied-possible", registry(), Some(transport.clone()), device.clone());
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
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");

    assert_eq!(report.interrupted.len(), 1, "one interrupted coarse model round: {report:?}");
    assert_eq!(report.interrupted[0].kind, "model_round");
    assert_eq!(report.interrupted[0].id, "round:2");
    assert_eq!(report.interrupted[0].round, Some(2));
    assert_eq!(report.interrupted[0].round_root, Some(2));
    assert_eq!(report.interrupted[0].trigger, Some(hc_t2.clone()), "late model round attributed to T2");
    assert_eq!(report.interrupted[0].epoch, Some(2));
    assert_eq!(report.abandoned.len(), 1, "one abandoned macro invocation: {report:?}");
    assert_eq!(report.abandoned[0].kind, "macro_invocation");
    assert_eq!(report.abandoned[0].id, "macro:invocation:1");
    assert_eq!(report.abandoned[0].round, Some(2));
    assert_eq!(report.abandoned[0].round_root, Some(2));
    assert_eq!(report.abandoned[0].trigger, Some(hc_t2.clone()), "macro invocation attributed to T2");
    assert_eq!(report.abandoned[0].macro_id.as_deref(), Some("press_twice"));
    assert_eq!(report.abandoned[0].macro_version, Some(1));
    assert_eq!(report.abandoned[0].epoch, Some(1));
    assert_eq!(report.uncertain.len(), 1, "one uncertain pre-dispatch macro device_request: {report:?}");
    assert_eq!(report.uncertain[0].kind, "device_request");
    assert_eq!(report.uncertain[0].round, Some(2));
    assert_eq!(report.uncertain[0].trigger, Some(hc_t2.clone()), "macro device_request attributed to T2");

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), 3, "exactly winner applied + macro applied + macro possible records: {records:?}");
    let winner_rec = records.iter().find(|r| r.round == Some(1)).expect("winner record round1").clone();
    let macro_1 = records.iter().find(|r| r.round == Some(2) && r.effect_id == 1).expect("macro record effect1").clone();
    let macro_2 = records.iter().find(|r| r.round == Some(2) && r.effect_id == 2).expect("macro record effect2").clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(macro_1.outcome, DeviceOutcome::Applied, "first macro Applied receipt stays Applied on reopen");
    assert_eq!(macro_2.outcome, DeviceOutcome::Possible, "second macro pre-dispatch record stays Possible after reopen");
    assert_eq!(macro_2.ticket, None, "Possible macro record never received a ticket");
    assert_receipt_attribution(&winner_rec, &raw_winner, EffectIdCheck::Raw, InvocationCheck::RawMacro, RoundCheck::Raw);
    assert_receipt_attribution(&macro_1, &raw_macro_1, EffectIdCheck::Raw, InvocationCheck::RawMacro, RoundCheck::Raw);
    assert_receipt_attribution(&macro_2, &raw_macro_2, EffectIdCheck::Raw, InvocationCheck::RawMacro, RoundCheck::Raw);
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(macro_1.trigger, hc_t2);
    assert_eq!(macro_2.trigger, hc_t2);
    assert_eq!(winner_rec.invocation, None);
    assert_eq!(macro_1.invocation, Some(1));
    assert_eq!(macro_2.invocation, Some(1));
    let old_session = winner_rec.id.session;
    assert_eq!(macro_1.id.session, old_session);
    assert_eq!(macro_2.id.session, old_session);
    assert_ne!(winner_rec.id, macro_1.id);
    assert_ne!(macro_1.id, macro_2.id);
    assert_ne!(winner_rec.ticket, macro_1.ticket);
    assert!(winner_rec.ticket.is_some() && macro_1.ticket.is_some(), "Applied receipts keep their tickets");

    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused winner Trigger ignores delivery");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 50_500), 0, "paused macro Trigger ignores delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), 3, "still exactly three receipts");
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

    // Fresh macro delivery: the restored press_twice macro runs both clicks anew;
    // the old Applied action, old pre-dispatch candidate and invocation are not replayed.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "macro-go".into() }, NOW + 70_000), 1, "resumed macro Trigger accepts new delivery");
    wait_until(&mut host, NOW + 71_000, |h| {
        device.acts().len() == 3 && h.device_receipts().count() == 6 && h.rounds().is_empty() && h.llm_rounds().is_empty()
    }, "fresh macro delivery settles with two new applied clicks");
    let final_requests = transport.requests();
    assert!(final_requests.len() >= 2, "fresh requests include one per Trigger; old macro work not replayed: {}", final_requests.len());
    let macro_input = serde_json::to_string(&final_requests[1].input).unwrap();
    assert!(!macro_input.contains("committed-winner"), "second Trigger fresh request does not borrow the winner prefix: {macro_input}");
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
    assert_eq!(device.acts().len(), 3, "one fresh model click and two fresh macro clicks only");
    let macro_events = host.bus().snapshot(0).iter().filter(|e| e.kind == EventKind::Other("macro.invoked".into())).count();
    assert_eq!(macro_events, 1, "the restored macro ran once for the fresh delivery only");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
