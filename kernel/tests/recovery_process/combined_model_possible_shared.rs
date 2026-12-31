use super::*;
use hyperreactor_kernel::{
    adapter::Device, checkpoint::DeviceOutcome, host::testing::ActScript, obs::EventKind,
};

#[derive(Clone, Copy, Debug)]
pub enum ModelPossibleOutcome {
    Rejected,
    Uncertain,
}

impl ModelPossibleOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::Uncertain => "uncertain",
        }
    }

    pub fn device_outcome(self) -> DeviceOutcome {
        match self {
            Self::Rejected => DeviceOutcome::Rejected,
            Self::Uncertain => DeviceOutcome::Uncertain,
        }
    }

    pub fn act_script(self) -> ActScript {
        match self {
            Self::Rejected => ActScript::rejected("device rejected the first late click"),
            Self::Uncertain => {
                ActScript::uncertain("device answered the first late click uncertain")
            }
        }
    }
}

pub fn model_possible_worker(dir: &Path, outcome: ModelPossibleOutcome) {
    let observer = Arc::new(RecordingDevice::new(scene(
        "https://example.com/combined",
        1,
        1,
    )));
    observer.hold_acts(true);
    let device: Arc<dyn Device + Send + Sync> = Arc::new(CutAt {
        device: observer.clone(),
        at: 3,
    });
    let streams = Arc::new(Streams::default());
    let mut host = open_point(
        dir,
        &format!("combined-model-{}-possible", outcome.label()),
        registry(),
        Some(streams.clone()),
        device,
    );
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(2);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW)
        .unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late A is round 1 and stays open without committing.
    deliver_flow(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| {
        streams.0.lock().unwrap().len() == 1
    });
    let late = streams.0.lock().unwrap()[0].clone();
    assert!(late.send(TransportEvent::TextDelta("uncommitted-late".into())));

    // Winner B is a second overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| {
        streams.0.lock().unwrap().len() == 2
    });
    let winner = streams.0.lock().unwrap()[1].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |_| observer.held_tickets().len() == 1);
    let winner_ticket = observer.held_tickets()[0];
    assert!(
        observer.answer_held(winner_ticket, ActScript::applied()),
        "answer winner held click as applied"
    );
    until(&mut host, NOW + 23, |h| {
        h.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(2))
            && h.device_receipts()
                .any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(2))
    });
    assert!(
        host.archive_mut().await_writes(Duration::from_secs(5)),
        "winner archive branch writes visible before kill"
    );
    assert_eq!(
        observer.acts().len(),
        1,
        "winner's applied click is the only action so far"
    );

    // Late A submits two own clicks while its model stream remains open:
    // the first is rejected by the device, the second reaches the adapter and
    // the child exits inside send before the Host receives a ticket.
    click_tool(&late, "late-click-1", 11, 21);
    until(&mut host, NOW + 30, |h| {
        h.pending_device_effects() == 1
            && observer.held_tickets().len() == 1
            && observer.acts().len() == 2
    });
    let late_ticket_1 = observer.held_tickets()[0];
    assert_ne!(
        winner_ticket, late_ticket_1,
        "winner and first late click use distinct adapter tickets"
    );
    assert!(
        observer.answer_held(late_ticket_1, outcome.act_script()),
        "answer first late held click with terminal outcome"
    );
    until(&mut host, NOW + 31, |h| {
        h.pending_device_effects() == 0
            && h.device_receipts().any(|r| {
                r.round == Some(1) && r.effect_id == 1 && r.outcome == outcome.device_outcome()
            })
    });
    click_tool(&late, "late-click-2", 12, 22);
    for _ in 0..4000 {
        host.step(NOW + 32);
        std::thread::sleep(Duration::from_micros(500));
    }
    panic!("model dispatch did not exit inside send");
}

fn assert_raw_receipts(
    raw: &serde_json::Value,
    outcome: ModelPossibleOutcome,
) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    let raw_records = raw["payload"]["pending"]["device_records"]
        .as_array()
        .expect("durable device_records")
        .clone();
    assert_eq!(
        raw_records.len(),
        3,
        "three durable records before recovery: {raw_records:?}"
    );
    let raw_winner = raw_records
        .iter()
        .find(|r| r["round"] == json!(2))
        .expect("winner receipt persisted")
        .clone();
    let raw_late_1 = raw_records
        .iter()
        .find(|r| r["round"] == json!(1) && r["effect_id"] == json!(1))
        .expect("first late receipt persisted")
        .clone();
    let raw_late_2 = raw_records
        .iter()
        .find(|r| r["round"] == json!(1) && r["effect_id"] == json!(2))
        .expect("second late pre-dispatch record persisted")
        .clone();
    assert_eq!(raw_winner["outcome"], json!("applied"));
    assert_eq!(
        raw_late_1["outcome"],
        json!(outcome.label()),
        "first late terminal outcome was persisted before the kill"
    );
    assert_eq!(
        raw_late_2["outcome"],
        json!("possible"),
        "second late click is the conservative pre-dispatch Possible entry"
    );
    assert!(
        raw_winner["ticket"].as_u64().is_some(),
        "winner receipt has its ticket"
    );
    assert!(
        raw_late_1["ticket"].as_u64().is_some(),
        "first late terminal receipt has its ticket"
    );
    assert!(
        raw_late_2["ticket"].is_null(),
        "second late Possible record has no ticket: {raw_late_2:?}"
    );
    for raw in [&raw_winner, &raw_late_1, &raw_late_2] {
        assert_eq!(raw["invocation"], serde_json::Value::Null);
        assert_eq!(
            raw["trigger"], raw_winner["trigger"],
            "all records belong to the single restored Trigger"
        );
    }
    assert_ne!(raw_winner["ticket"], raw_late_1["ticket"]);
    assert_ne!(raw_winner["id"], raw_late_1["id"]);
    assert_eq!(
        raw_winner["id"]["session"], raw_late_1["id"]["session"],
        "same host lineage session"
    );
    assert_eq!(
        raw_late_1["id"]["session"], raw_late_2["id"]["session"],
        "same host lineage session"
    );
    assert_ne!(
        raw_late_1["id"], raw_late_2["id"],
        "action ids differ by late effect"
    );
    let pending = &raw["payload"]["pending"];
    let model_rounds = pending["model_rounds"]
        .as_array()
        .expect("durable model_rounds");
    assert_eq!(
        model_rounds.len(),
        1,
        "the pre-dispatch snapshot keeps one coarse open model_round: {model_rounds:?}"
    );
    assert_eq!(model_rounds[0]["kind"], json!("model_round"));
    assert_eq!(model_rounds[0]["id"], json!("round:1"));
    assert_eq!(model_rounds[0]["round"], json!(1));
    assert_eq!(model_rounds[0]["trigger"], raw_late_2["trigger"]);
    assert!(
        pending["program_invocations"]
            .as_array()
            .expect("durable program_invocations")
            .is_empty()
    );
    assert!(
        pending["macro_invocations"]
            .as_array()
            .expect("durable macro_invocations")
            .is_empty()
    );
    let dispatches = pending["dispatches"]
        .as_array()
        .expect("durable dispatches");
    assert_eq!(
        dispatches.len(),
        1,
        "only the pre-dispatch device_request descriptor is dispatched before the ticket: {dispatches:?}"
    );
    assert_eq!(dispatches[0]["kind"], json!("device_request"));
    assert_eq!(dispatches[0]["id"], json!("device:round:1"));
    assert_eq!(dispatches[0]["round"], json!(1));
    assert_eq!(dispatches[0]["trigger"], raw_late_2["trigger"]);
    let effects = pending["device_effects"]
        .as_array()
        .expect("durable device_effects");
    assert!(
        effects.is_empty(),
        "first late click is terminal and second has no ticket, so no device_effect pending descriptor: {effects:?}"
    );
    assert!(
        pending["step_write_ahead"].is_null(),
        "normal checkpoint has no step write-ahead marker"
    );
    (raw_winner, raw_late_1, raw_late_2)
}

pub fn recover_model_possible_case(
    dir: &Path,
    worker: &str,
    env_key: &str,
    point: &str,
    outcome: ModelPossibleOutcome,
) {
    spawn_child(worker, env_key, dir, ChildExit::InsideModelSend);

    let raw: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("state.json")).expect("read durable state"),
    )
    .unwrap();
    let (raw_winner, raw_late_1, raw_late_2) = assert_raw_receipts(&raw, outcome);

    let transport = fresh_transport(FreshTransport::ClickOnly);
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(
        dir,
        point,
        registry(),
        Some(transport.clone()),
        device.clone(),
    );
    let t1 = host
        .harness()
        .resolve("T1")
        .expect("stable restored Trigger label");
    let report = host
        .recovery_report()
        .expect("recover only durable files")
        .clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(
        report.restored_triggers.len(),
        1,
        "single Trigger restored: {:?}",
        report.restored_triggers
    );
    let hc_t1 = report
        .restored_triggers
        .iter()
        .find(|h| h.slot == t1.slot())
        .cloned()
        .expect("Trigger restored in its slot");
    assert_eq!(report.restart_policy, "pause");
    assert_eq!(
        host.kernel().state(t1).unwrap().status(),
        hyperreactor_kernel::contract::Status::Paused,
        "restored Trigger paused"
    );
    let head = host
        .archive()
        .head(Some(t1))
        .expect("winner archived head durable");
    let prefix = serde_json::to_string(
        &host
            .archive()
            .prefix(head)
            .unwrap()
            .items()
            .collect::<Vec<_>>(),
    )
    .unwrap();
    assert!(
        prefix.contains("committed-winner"),
        "winner output in restored archive prefix: {prefix}"
    );
    assert!(
        !prefix.contains("uncommitted-late"),
        "late uncommitted output is absent from restored archive prefix: {prefix}"
    );

    assert_eq!(
        report.interrupted.len(),
        1,
        "one interrupted coarse open late model round: {report:?}"
    );
    assert_eq!(report.interrupted[0].kind, "model_round");
    assert_eq!(report.interrupted[0].round, Some(1));
    assert_eq!(report.interrupted[0].round_root, Some(1));
    assert_eq!(report.interrupted[0].trigger, Some(hc_t1.clone()));
    assert!(
        report.abandoned.is_empty(),
        "no abandoned Program or macro item in this window: {report:?}"
    );
    assert_eq!(
        report.uncertain.len(),
        1,
        "one uncertain pre-dispatch second late device_request: {report:?}"
    );
    assert_eq!(report.uncertain[0].kind, "device_request");
    assert_eq!(report.uncertain[0].round, Some(1));
    assert_eq!(report.uncertain[0].trigger, Some(hc_t1.clone()));

    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(
        records.len(),
        3,
        "exactly winner applied + late terminal + late possible records: {records:?}"
    );
    let winner_rec = records
        .iter()
        .find(|r| r.round == Some(2))
        .expect("winner record round2")
        .clone();
    let late_1 = records
        .iter()
        .find(|r| r.round == Some(1) && r.effect_id == 1)
        .expect("late record effect1")
        .clone();
    let late_2 = records
        .iter()
        .find(|r| r.round == Some(1) && r.effect_id == 2)
        .expect("late record effect2")
        .clone();
    assert_eq!(winner_rec.outcome, DeviceOutcome::Applied);
    assert_eq!(
        late_1.outcome,
        outcome.device_outcome(),
        "first late terminal receipt stays terminal on reopen"
    );
    assert_eq!(
        late_2.outcome,
        DeviceOutcome::Possible,
        "second late pre-dispatch record stays Possible after reopen"
    );
    assert_eq!(
        late_2.ticket, None,
        "Possible record never received a ticket"
    );
    assert_receipt_attribution(
        &winner_rec,
        &raw_winner,
        EffectIdCheck::Raw,
        InvocationCheck::RawStaysNone,
        RoundCheck::Raw,
    );
    assert_receipt_attribution(
        &late_1,
        &raw_late_1,
        EffectIdCheck::Raw,
        InvocationCheck::RawStaysNone,
        RoundCheck::Raw,
    );
    assert_receipt_attribution(
        &late_2,
        &raw_late_2,
        EffectIdCheck::Raw,
        InvocationCheck::RawStaysNone,
        RoundCheck::Raw,
    );
    assert_eq!(winner_rec.trigger, hc_t1);
    assert_eq!(late_1.trigger, hc_t1);
    assert_eq!(late_2.trigger, hc_t1);
    let old_session = winner_rec.id.session;
    assert_eq!(late_1.id.session, old_session);
    assert_eq!(late_2.id.session, old_session);
    assert_ne!(winner_rec.id, late_1.id);
    assert_ne!(late_1.id, late_2.id);
    assert_ne!(winner_rec.ticket, late_1.ticket);
    assert!(
        winner_rec.ticket.is_some() && late_1.ticket.is_some(),
        "winner and first late receipt keep their tickets"
    );

    assert_eq!(
        host.pending_device_effects(),
        0,
        "no old device effect rehydrated"
    );
    assert!(
        host.rounds().is_empty() && host.llm_rounds().is_empty(),
        "no old rounds restored"
    );
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "flow".into()
            },
            NOW + 50_000
        ),
        0,
        "paused Trigger ignores delivery"
    );
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(
        transport.requests().len(),
        0,
        "paused step issues no model request"
    );
    assert!(
        device.acts().is_empty(),
        "paused step issues no device action"
    );
    assert_eq!(
        host.device_receipts().count(),
        3,
        "still exactly three receipts"
    );

    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(
        transport.requests().len(),
        0,
        "resume alone issues no model request/replay"
    );
    assert!(
        device.acts().is_empty(),
        "resume alone issues no device action/replay"
    );

    // Fresh delivery: winner prefix only; one new click applies.
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "flow".into()
            },
            NOW + 60_000
        ),
        1,
        "resumed Trigger accepts new delivery"
    );
    wait_until(
        &mut host,
        NOW + 61_000,
        |h| {
            transport.requests().len() == 1
                && h.rounds().is_empty()
                && h.llm_rounds().is_empty()
                && h.device_receipts().count() == 4
                && device.acts().len() == 1
        },
        "fresh delivery settles with one new applied click",
    );
    let requests = transport.requests();
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(
        input.contains("committed-winner"),
        "fresh request carries committed winner prefix: {input}"
    );
    assert!(
        !input.contains("uncommitted-late"),
        "fresh request excludes late uncommitted text: {input}"
    );
    let after: Vec<_> = host.device_receipts().collect();
    for rec in &records {
        assert!(
            after.contains(rec),
            "old receipt remains queryable unchanged: {rec:?}"
        );
    }
    let fresh = after
        .iter()
        .find(|r| !records.contains(r))
        .expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied);
    assert!(
        fresh.id.session > old_session,
        "new action_id.session > old lineage session"
    );
    assert_eq!(fresh.trigger, hc_t1);
    assert_eq!(fresh.invocation, None);
    assert_eq!(fresh.effect_id, 1);
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    assert_eq!(transport.requests().len(), 1, "old model work not replayed");
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}
