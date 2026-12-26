//! Cut at two distinct durability boundaries using a synthetic adapter.
//! Positive ordinals exit inside send. Zero holds the first ticket and exits
//! after a normal Host step. The parent reopens only the durable files.
use super::*;
use hyperreactor_kernel::{
    adapter::{Caps, Device, DeviceMessage, DeviceRequest, Ticket},
    obs::EventKind,
};
use std::sync::Mutex;

#[derive(Default)]
struct Streams(Mutex<Vec<EventSink>>);
impl ModelTransport for Streams {
    fn stream_into(&self, _: ModelRequest, _: CancelToken, sink: EventSink) {
        self.0.lock().unwrap().push(sink);
    }
}
struct Cut {
    device: RecordingDevice,
    at: usize,
}
impl Device for Cut {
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
    fn poll(&self) -> Vec<DeviceMessage> {
        self.device.poll()
    }
    fn cancel(&self, t: &[Ticket]) {
        self.device.cancel(t)
    }
    fn estop(&self, s: &str) {
        self.device.estop(s)
    }
    fn caps(&self) -> Caps {
        self.device.caps()
    }
}
fn until(h: &mut Host, now: u64, f: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f(h) {
        assert!(
            Instant::now() < deadline,
            "events: {:?}",
            h.bus()
                .snapshot(0)
                .iter()
                .map(|e| (&e.kind, e.round))
                .collect::<Vec<_>>()
        );
        h.step(now);
        std::thread::yield_now();
    }
}
fn deliver(h: &mut Host, t: u64) {
    assert_eq!(
        h.deliver(
            Event::ExternalChannel {
                channel: "flow".into()
            },
            t
        ),
        1
    );
}
fn click(s: &EventSink, id: &str) {
    assert!(s.send(TransportEvent::FunctionArgsDone {
        call_id: id.into(),
        name: "click".into(),
        arguments: r#"{"x":11,"y":21}"#.into(),
    }));
}
fn twice() -> ProgramRegistry {
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 2.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    };
    let mut r = ProgramRegistry::new();
    let body = Arc::new(|ctx: &mut ProgramCtx| {
        for x in [10, 20] {
            ctx.act(Action::Click { x, y: 12 }).unwrap();
        }
        Ok(())
    });
    r.install(ProgramSpec::new(89, limits).entry(EntrySpec {
        name: "run".into(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
    r
}

#[test]
fn worker() {
    let Some(path) = std::env::var_os("HR_DISPATCH_CUT_DIR") else {
        return;
    };
    let at = std::env::var("HR_DISPATCH_CUT_AT")
        .unwrap()
        .parse()
        .unwrap();
    let device = Arc::new(Cut {
        device: RecordingDevice::new(scene("https://example.com/", 1, 1)),
        at,
    });
    device.device.hold_acts(at == 0);
    let target = std::env::var("HR_DISPATCH_CUT_TARGET").unwrap();
    if target == "macro" {
        let transport = ScriptedTransport::once(vec![
            Step::Event(TransportEvent::FunctionArgsDone {
                call_id: "invoke".into(),
                name: "macro".into(),
                arguments: r#"{"id":"press","args":[]}"#.into(),
            }),
            Step::Block,
        ]);
        let mut host = open_point(
            Path::new(&path),
            "macro",
            registry(),
            Some(Arc::new(transport)),
            device,
        );
        let h = host
            .register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(llm_flow_trigger(&["macro"], "invoke")),
                NOW,
            )
            .unwrap();
        let mut def = macro_model_def();
        def["id"] = json!("press");
        def["returns"] = json!("bool");
        def["required_rights"] = json!(["hid"]);
        def["effects"] = json!({"actions":["click"],"resources":["hid"],"max_effects":1,"allow_high_risk":false});
        def["budget"]["max_effects"] = json!(1);
        def["steps"] = json!([
          {"id":"press","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
          {"id":"done","after":["press"],"rights":[],"body":{"kind":"return","value":true}}
        ]);
        host.macro_runner_mut()
            .publish_approved(serde_json::from_value(def).unwrap(), NOW)
            .unwrap();
        host.macro_runner_mut()
            .grant(None, Principal::Trigger(h), "press", 1, Level::Use, NOW)
            .unwrap();
        until(&mut host, NOW + 1, |h| h.scene().observed);
        deliver(&mut host, NOW + 10);
        finish_cut(&mut host, NOW + 11, at);
    }
    if target == "builtin" {
        use hyperreactor_kernel::{
            contract::config::{KERNEL_PROGRAM_ID, SignalSpec},
            entries::Builtin,
            signals::CallArgs,
            triggers::Target,
        };
        let mut host = open_point(Path::new(&path), "builtin", registry(), None, device);
        let mut cfg = effect_trigger();
        cfg.source.kind = SourceKind::Signal;
        cfg.source.external = None;
        cfg.source.signal = Some(SignalSpec { name: "*".into() });
        cfg.target.program = Some(ProgramRef {
            id: KERNEL_PROGRAM_ID,
            version: None,
            function: "move".into(),
        });
        let target = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW)
            .unwrap();
        let caller = host
            .register(
                1,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(llm_flow_trigger(&[], "caller")),
                NOW,
            )
            .unwrap();
        until(&mut host, NOW + 1, |h| h.scene().observed);
        let turn = host
            .kernel_mut()
            .trigger(
                caller,
                Event::ExternalChannel {
                    channel: "flow".into(),
                },
                NOW + 10,
                || true,
            )
            .unwrap();
        assert!(
            host.kernel_mut()
                .set_call_grant(caller, Target::Kernel(Builtin::Move), true)
        );
        let (child, _) = host
            .kernel_mut()
            .call(
                &turn,
                target,
                CallArgs::from(json!({"x":10,"y":20,"restore":false})),
                NOW + 10,
                |_, _| true,
                || false,
            )
            .unwrap();
        host.dispatch(child, NOW + 10);
        finish_cut(&mut host, NOW + 11, at);
    }
    if target == "program" {
        let mut host = open_point(Path::new(&path), "program", twice(), None, device);
        host.register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(effect_trigger()),
            NOW,
        )
        .unwrap();
        until(&mut host, NOW + 1, |h| h.scene().observed);
        assert_eq!(
            host.deliver(
                Event::ExternalChannel {
                    channel: "effect".into()
                },
                NOW + 10
            ),
            1
        );
        finish_cut(&mut host, NOW + 11, at);
    }
    let streams = Arc::new(Streams::default());
    let mut host = open_point(
        Path::new(&path),
        "model",
        registry(),
        Some(streams.clone()),
        device,
    );
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(2);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW)
        .unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);
    deliver(&mut host, NOW + 10);
    until(&mut host, NOW + 11, |_| {
        streams.0.lock().unwrap().len() == 1
    });
    let late = streams.0.lock().unwrap()[0].clone();
    assert!(late.send(TransportEvent::TextDelta("uncommitted-late".into())));
    if at == 2 {
        click(&late, "first");
        until(&mut host, NOW + 12, |h| {
            h.bus()
                .snapshot(0)
                .iter()
                .any(|e| e.kind == EventKind::EffectApplied && e.round == Some(1))
        });
        assert_eq!(host.pending_device_effects(), 0);
    }
    deliver(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| {
        streams.0.lock().unwrap().len() == 2
    });
    let winner = streams.0.lock().unwrap()[1].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |h| {
        h.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(2))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)));
    click(&late, "cut");
    finish_cut(&mut host, NOW + 30, at);
}

// At zero the worker instead exits after the normal end-of-step
// checkpoint, while the adapter holds the receipt.
fn finish_cut(host: &mut Host, now: u64, at: usize) -> ! {
    // Kernel builtins may send directly inside Host::dispatch.
    host.step(now);
    until(host, now, |h| at == 0 && h.pending_device_effects() == 1);
    assert!(!host.checkpoint_failed());
    std::process::exit(74)
}
fn verify(at: usize, target: &str) {
    let dir = std::env::temp_dir().join(format!(
        "hr-dispatch-cut-{target}-{}-{at}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "device_dispatch::worker", "--nocapture"])
        .env("HR_DISPATCH_CUT_DIR", &dir)
        .env("HR_DISPATCH_CUT_TARGET", target)
        .env("HR_DISPATCH_CUT_AT", at.to_string())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(if at == 0 { 74 } else { 73 }));
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("worker timeout")
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let device = Arc::new(RecordingDevice::default());
    let model = Arc::new(ScriptedTransport::once(vec![Step::Event(
        TransportEvent::Completed { usage: None },
    )]));
    let mut host = open_point(
        &dir,
        target,
        if target == "program" {
            twice()
        } else {
            registry()
        },
        Some(model.clone()),
        device.clone(),
    );
    let report = host.recovery_report().unwrap();
    if target == "macro" {
        assert_eq!(report.abandoned.len(), 1, "{report:?}");
        assert_eq!(report.interrupted.len(), 1, "{report:?}");
    } else if target != "model" {
        assert_eq!(report.abandoned.len(), 1, "{report:?}");
        assert_eq!(report.abandoned[0].round, Some(1));
    } else {
        assert_eq!(report.interrupted.len(), 1, "{report:?}");
        assert_eq!(report.interrupted[0].round, Some(1));
    }
    use hyperreactor_kernel::checkpoint::DeviceOutcome;
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), at.max(1), "{records:?}");
    let cut = records.last().unwrap();
    assert_eq!(cut.round, Some(1));
    assert_eq!(cut.invocation.is_some(), target == "macro");
    assert_eq!(cut.ticket.is_some(), at == 0);
    assert_eq!(
        cut.outcome,
        if at == 0 {
            DeviceOutcome::Uncertain
        } else {
            DeviceOutcome::Possible
        }
    );
    if at == 2 {
        assert_eq!(records[0].outcome, DeviceOutcome::Applied);
        assert!(records[0].ticket.is_some());
        assert_ne!(records[0].id, cut.id);
    }
    let uncertain = &report.uncertain;
    assert_eq!(uncertain.len(), 1, "{report:?}");
    assert_eq!(
        uncertain[0].kind,
        if at == 0 {
            "device_effect"
        } else {
            "device_request"
        }
    );
    assert_eq!(uncertain[0].epoch, Some(1), "{report:?}");
    assert_eq!(uncertain[0].round, Some(1));
    assert_eq!(uncertain[0].round_root, Some(1));
    assert_eq!(
        uncertain[0].trigger.as_ref(),
        report.restored_triggers.first()
    );
    let handle = host.harness().resolve("T1").unwrap();
    host.step(NOW + 40);
    assert!(host.rounds().is_empty() && model.requests().is_empty());
    host.resume_recovered(handle).unwrap();
    host.step(NOW + 41);
    assert!(model.requests().is_empty());
    assert!(device.acts().is_empty() && host.pending_device_effects() == 0);
    if target != "model" {
        host.checkpoint_now().unwrap();
        drop(host);
        let reopened = open_point(
            &dir,
            target,
            if target == "program" {
                twice()
            } else {
                registry()
            },
            None,
            device.clone(),
        );
        assert_eq!(reopened.device_receipts().collect::<Vec<_>>(), records);
        assert!(reopened.recovery_report().unwrap().uncertain.is_empty());
        assert!(device.acts().is_empty());
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
        return;
    }
    deliver(&mut host, NOW + 42);
    until(&mut host, NOW + 43, |h| {
        !model.requests().is_empty() && h.rounds().is_empty()
    });
    let req = model.requests();
    assert_eq!(req.len(), 1);
    let input = serde_json::to_string(&req[0].input).unwrap();
    assert!(
        input.contains("committed-winner") && !input.contains("uncommitted-late"),
        "{input}"
    );
    assert!(device.acts().is_empty());
    assert_eq!(host.pending_device_effects(), 0);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn late_first_dispatch() {
    verify(1, "model")
}
#[test]
fn late_dispatch_after_prior_receipt() {
    verify(2, "model")
}

#[test]
fn program_first() {
    verify(1, "program")
}
#[test]
fn program_second() {
    verify(2, "program")
}

#[test]
fn kernel_move() {
    verify(1, "builtin")
}

#[test]
fn macro_click() {
    verify(1, "macro")
}

#[test]
fn model_held() {
    verify(0, "model")
}
#[test]
fn macro_held() {
    verify(0, "macro")
}
#[test]
fn builtin_held() {
    verify(0, "builtin")
}
#[test]
fn program_held() {
    verify(0, "program")
}

// Fence the exact interval between queueing and dispatch. A normal step
// would fail its earlier step barrier first, missing the device barrier.
#[test]
fn failed_preflight_stops_before_adapter_send() {
    let dir = std::env::temp_dir().join(format!(
        "hr-preflight-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/", 1, 1)));
    let mut host = open_point(&dir, "model", registry(), None, device.clone());
    let source = host
        .register(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(llm_flow_trigger(&["click"], "observe")),
            NOW,
        )
        .unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);
    let turn = host
        .kernel_mut()
        .trigger(
            source,
            Event::ExternalChannel {
                channel: "flow".into(),
            },
            NOW + 10,
            || true,
        )
        .unwrap();
    let round = host.begin_round(turn, NOW + 10);
    let turn = host.rounds_mut().take_turn(round).unwrap();
    let stream = host.kernel_mut().open_stream(turn, NOW + 10).ok().unwrap();
    host.kernel_mut()
        .tool_chunk(
            stream,
            1,
            br#"{"action":{"click":{"x":10,"y":20}}}"#,
            true,
            NOW + 10,
        )
        .unwrap();
    let state = host.round_mut(round).unwrap();
    state.stream = Some(stream);
    state.bind_effect_id(stream, 1, 1);
    host.checkpoint_now().unwrap();
    let good = std::fs::read(dir.join("state.json")).unwrap();
    std::fs::create_dir(dir.join("state.checkpoint.tmp")).unwrap();
    assert_eq!(host.dispatch_effects(NOW + 11), 0);
    assert!(host.checkpoint_failed() && host.is_estopped());
    assert!(device.acts().is_empty() && host.pending_device_effects() == 0);
    assert_eq!(std::fs::read(dir.join("state.json")).unwrap(), good);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn terminal_receipts_survive_reused_round_and_ticket_numbers_without_payloads() {
    use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::testing::ActScript};
    let dir = std::env::temp_dir().join(format!(
        "hr-terminal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let mut saved = vec![];
    for (i, (script, expected)) in [
        (ActScript::applied(), DeviceOutcome::Applied),
        (
            ActScript::rejected("private-fixture-detail"),
            DeviceOutcome::Rejected,
        ),
        (
            ActScript::uncertain("private-fixture-detail"),
            DeviceOutcome::Uncertain,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/", 1, 1)));
        device.script([script]);
        let streams = Arc::new(Streams::default());
        let mut host = open_point(
            &dir,
            "model",
            registry(),
            Some(streams.clone()),
            device.clone(),
        );
        assert_eq!(host.device_receipts().collect::<Vec<_>>(), saved);
        let now = NOW + 100 * i as u64;
        if i == 0 {
            host.register(
                0,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(llm_flow_trigger(&["click"], "observe")),
                now,
            )
            .unwrap();
        } else {
            host.resume_recovered(host.harness().resolve("T1").unwrap())
                .unwrap();
        }
        until(&mut host, now + 1, |h| h.scene().observed);
        assert!(device.acts().is_empty());
        deliver(&mut host, now + 2);
        until(&mut host, now + 3, |_| {
            !streams.0.lock().unwrap().is_empty()
        });
        let sink = streams.0.lock().unwrap()[0].clone();
        click(&sink, "same");
        until(&mut host, now + 4, |h| {
            h.device_receipts().any(|r| r.outcome == expected)
        });
        let record = host.device_receipts().last().unwrap();
        assert_eq!(record.outcome, expected);
        assert!(saved.iter().all(|old| old.id.session < record.id.session));
        if let Some(first) = saved.first() {
            assert_eq!(first.ticket, record.ticket);
            assert_eq!(first.round, record.round);
        }
        let linked = host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.data["action_id"] == json!(record.id))
            .count();
        assert_eq!(linked, 2);
        saved.push(record);
        assert_eq!(device.acts().len(), 1);
        assert!(!host.checkpoint_failed());
        assert!(
            !std::fs::read_to_string(dir.join("state.json"))
                .unwrap()
                .contains("private-fixture-detail")
        );
    }
    let device = Arc::new(RecordingDevice::default());
    let host = open_point(&dir, "model", registry(), None, device.clone());
    assert_eq!(host.device_receipts().collect::<Vec<_>>(), saved);
    assert!(device.acts().is_empty());
    drop(host);
    // Pure hr-host opt-in projection from the real durable checkpoint just written by Host.
    let config_path = dir.join("host.json");
    std::fs::create_dir_all(dir.join("browser")).unwrap();
    std::fs::write(dir.join("page.html"), "<html><body>receipt probe</body></html>").unwrap();
    std::fs::write(dir.join("browser/adapter.mjs"), "// pure recovery-check never launches this adapter\n").unwrap();
    let mut probe_config = config(&dir); probe_config.device.url = "page.html".into();
    std::fs::write(&config_path, serde_json::to_string(&probe_config).unwrap()).unwrap();
    let raw_checkpoint = std::fs::read(dir.join("state.json")).unwrap();
    let envelope = hyperreactor_kernel::checkpoint::decode_envelope(&raw_checkpoint).unwrap();
    let expected_raw = envelope.payload.pending.device_records;
    assert_eq!(expected_raw, saved, "actual Host persisted records include applied, rejected and uncertain with Pending->Uncertain already part of the saved raw evidence");
    assert_eq!(expected_raw.len(), 3);
    let archive_before = std::fs::read(dir.join("archive.sqlite")).unwrap();
    let state_mtime = std::fs::metadata(dir.join("state.json")).unwrap().modified().unwrap();
    let archive_mtime = std::fs::metadata(dir.join("archive.sqlite")).unwrap().modified().unwrap();
    let mut outputs = Vec::new();
    for _ in 0..2 {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_hr-host"))
            .arg("--config").arg(&config_path).args(["--recovery-check", "--recovery-receipts"])
            .output().expect("spawn pure hr-host receipts probe");
        assert!(out.status.success(), "real hr-host receipts probe exits 0: status {:?}\nstdout: {}\nstderr: {}", out.status, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        outputs.push(out.stdout);
    }
    assert_eq!(outputs[0], outputs[1], "repeated opt-in probe is byte-idempotent");
    let stdout = String::from_utf8_lossy(&outputs[0]);
    let parsed: serde_json::Value = stdout.lines().find_map(|l| l.strip_prefix("hr-host: recovery ")).map(|s| serde_json::from_str(s).expect("probe JSON")).expect("real recovery probe line");
    assert_eq!(parsed["read_only"], json!(true));
    let projection = &parsed["persisted_device_receipts"];
    assert_eq!(projection["total"], json!(3));
    assert_eq!(projection["returned"], json!(3));
    assert_eq!(projection["omitted"], json!(0));
    assert_eq!(projection["records"], json!(expected_raw), "raw persisted receipts match actual Host-saved records exactly, including outcome values and order");
    let outcomes: Vec<_> = projection["records"].as_array().unwrap().iter().map(|r| r["outcome"].clone()).collect();
    assert_eq!(outcomes, vec![json!("applied"), json!("rejected"), json!("uncertain")]);
    assert_eq!(std::fs::read(dir.join("state.json")).unwrap(), raw_checkpoint, "pure receipts probe leaves checkpoint bytes unchanged");
    assert_eq!(std::fs::read(dir.join("archive.sqlite")).unwrap(), archive_before, "pure receipts probe leaves archive bytes unchanged");
    assert_eq!(std::fs::metadata(dir.join("state.json")).unwrap().modified().unwrap(), state_mtime);
    assert_eq!(std::fs::metadata(dir.join("archive.sqlite")).unwrap().modified().unwrap(), archive_mtime);
    assert!(!dir.join("state.json.lock").exists() && !dir.join("state.lock").exists(), "pure probe creates no checkpoint lock");
    std::fs::remove_dir_all(dir).unwrap();
}
