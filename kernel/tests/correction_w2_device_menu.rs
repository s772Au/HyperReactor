//! W2.5 effective menu execution: every declared device action reaches the
//! recording device (or speech/HUD output) when authorized, and reaches
//! nothing when its kernel right is revoked; a Tail of click/speak declares
//! no unconfigured action and calls outside the menu are refused.
use hyperreactor_kernel::{
    Rights, Ring,
    adapter::{ActOp, DeviceRequest},
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, RenewMode, SourceKind, TargetKind},
    },
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind},
    security::{Mode, Policy, Rule},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const NOW: u64 = 2_000_000;

pub fn test_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}

pub fn call(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

pub fn completed() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

pub fn model_config(
    ring: hyperreactor_kernel::contract::config::Ring,
    tail: &[&str],
    free_text: bool,
    renew_mode: RenewMode,
) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.identity.ring = ring;
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "*".into() });
    c.target.kind = TargetKind::Llm;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "go".into(),
        ..Default::default()
    }];
    c.input.tools.core = true;
    c.input.tools.tail = tail.iter().map(|s| (*s).to_owned()).collect();
    c.output.free_text = free_text;
    c.limits.max_fires = Some(50);
    c.limits.expires_at_us = Some(20_000_000);
    c.lifecycle.renew_mode = renew_mode;
    c
}

pub const ALL_TAIL: &[&str] = &[
    "click", "dbl_click", "type", "press", "hold_key", "key_up", "hold_button",
    "move", "scroll", "hover", "focus", "virtual_click", "speak", "display",
    "announce", "capture", "scroll_at", "drag",
];

pub struct Rig {
    pub host: Host,
    pub device: Arc<RecordingDevice>,
    pub output: Arc<RecordingOutput>,
    pub transport: Arc<ScriptedTransport>,
    pub caller: hyperreactor_kernel::Handle,
    pub now: u64,
}

impl Rig {
    pub fn new(
        ring: Ring,
        tail: &[&str],
        free_text: bool,
        scripts: Vec<Vec<Step>>,
        programs: hyperreactor_kernel::host::program::ProgramRegistry,
    ) -> Self {
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        config.tools.enabled = true;
        config.security.policy = test_policy();
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = Arc::new(ScriptedTransport::new(scripts));
        let mut host = Host::new(
            config,
            HostDeps {
                device: device.clone(),
                output: output.clone(),
                model: Some(transport.clone()),
                bus: EventBus::default(),
                programs,
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        let mut now = NOW;
        for _ in 0..2000 {
            if host.scene().observed {
                break;
            }
            host.step(now);
            now += 1_000;
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(host.scene().observed, "the host observed the scene");
        let contract_ring = match ring {
            Ring::System => hyperreactor_kernel::contract::config::Ring::System,
            Ring::Supervisor => hyperreactor_kernel::contract::config::Ring::Supervisor,
            Ring::Reactor => hyperreactor_kernel::contract::config::Ring::Reactor,
        };
        let caller = host
            .register(
                0,
                ring,
                Rights::ALL,
                Arc::new(model_config(contract_ring, tail, free_text, RenewMode::Auto)),
                now,
            )
            .expect("caller registered");
        Self {
            host,
            device,
            output,
            transport,
            caller,
            now,
        }
    }

    pub fn deliver(&mut self) {
        assert!(self.host.deliver(Event::External, self.now) >= 1);
    }

    pub fn drive_until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..4000 {
            self.now += 1_000;
            let now = self.now;
            self.host.step(now);
            if done(self) && self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        false
    }

    pub fn fire_and_settle(&mut self) {
        self.deliver();
        assert!(self.drive_until(|rig| {
            !rig.transport.requests().is_empty()
        }), "the round did not run");
    }

    pub fn refused(&self) -> usize {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::Other("intent.refused".to_owned()))
            .count()
    }

    pub fn round_committed(&self) -> usize {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::RoundCommitted)
            .count()
    }

    pub fn capture_requests(&self) -> usize {
        self.device
            .requests()
            .into_iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_)))
            .count()
    }
}

#[test]
fn target_output_key_names_do_not_authorize_each_other() {
    use hyperreactor_kernel::contract::ConfigVersion;
    for allowed in ["key_down", "hold_key"] {
        let mut rig = Rig::new(
            Ring::Reactor,
            &["hold_key"],
            true,
            vec![vec![
                call("one", "key_down", r#"{"text":"Shift"}"#),
                call("two", "hold_key", r#"{"text":"Shift"}"#),
                completed(),
            ]],
            Default::default(),
        );
        let mut config = rig.host.kernel().config(rig.caller).unwrap().as_ref().clone();
        config.output.actions = vec![allowed.to_owned()];
        rig.host.kernel_mut().replace_config(
            rig.caller, Arc::new(config), ConfigVersion::new(2).unwrap(), rig.now,
        ).unwrap();
        rig.fire_and_settle();
        let requests = rig.transport.requests();
        let tools = requests[0].tools.as_ref().unwrap();
        for name in ["key_down", "hold_key"] {
            assert_eq!(tools.iter().any(|t| t["name"] == name), name == allowed);
        }
        let input = serde_json::to_string(&requests[0].input).unwrap();
        assert!(input.contains(&format!("Actions: [{allowed}]")), "{input}");
        assert_eq!(rig.refused(), 1);
        assert_eq!(rig.device.acts().iter().filter(|a| a.op == ActOp::HoldKey).count(), 1);
    }
}

#[test]
fn target_output_edits_narrow_the_shared_schema_and_device_calls() {
    use hyperreactor_kernel::contract::ConfigVersion;
    for (name, entry, point, text) in [
        ("fill", "type", false, "hi"),
        ("fill", "fill_at", true, "hi"),
        ("scroll", "scroll_at", true, "0,40"),
    ] {
        let tail = if name == "fill" { ["type", "fill_at"] } else { ["scroll", "scroll_at"] };
        let mut rig = Rig::new(
            Ring::Reactor,
            &tail,
            true,
            vec![vec![
                call("point", name, &format!(r#"{{"x":10,"y":20,"text":"{text}"}}"#)),
                call("object", name, &format!(r#"{{"id":3,"text":"{text}"}}"#)),
                completed(),
            ]],
            Default::default(),
        );
        let mut config = rig.host.kernel().config(rig.caller).unwrap().as_ref().clone();
        config.output.actions = vec![entry.to_owned()];
        rig.host.kernel_mut().replace_config(
            rig.caller, Arc::new(config), ConfigVersion::new(2).unwrap(), rig.now,
        ).unwrap();
        rig.fire_and_settle();
        let acts = rig.device.acts();
        assert_eq!(acts.len(), 1, "{entry}: {acts:?}");
        assert_eq!(acts[0].at.map(|p| (p.x, p.y)), point.then_some((10.0, 20.0)));
        assert_eq!(acts[0].object_id, (!point).then_some(3));
        assert_eq!(rig.refused(), 1, "{entry}");
        let requests = rig.transport.requests();
        let request = &requests[0];
        let tools = request.tools.as_ref().unwrap();
        let params = &tools.iter().find(|t| t["name"] == name).unwrap()["parameters"];
        for (field, allowed) in [("id", !point), ("x", point), ("y", point), ("text", true)] {
            assert_eq!(params["properties"].get(field).is_some(), allowed, "{entry}: {params}");
            assert_eq!(params["required"].as_array().unwrap().iter().any(|n| n == field), allowed);
        }
        let input = serde_json::to_string(&request.input).unwrap();
        assert!(input.contains(&format!("Actions: [{entry}]")), "{input}");
    }
}

#[test]
fn shared_action_schemas_and_device_calls_follow_the_live_target_entries() {
    use hyperreactor_kernel::{entries::Builtin, triggers::Target};
    for (tool, op, object, point, text) in [
        ("fill", ActOp::Fill, Builtin::Type, Builtin::FillAt, "hi"),
        ("scroll", ActOp::Scroll, Builtin::Scroll, Builtin::ScrollAt, "0,40"),
    ] {
        for at_point in [true, false] {
            let mut rig = Rig::new(
                Ring::Reactor,
                &[object.name(), point.name()],
                true,
                vec![vec![
                    call("point", tool, &format!(r#"{{"x":10,"y":20,"text":"{text}"}}"#)),
                    call("object", tool, &format!(r#"{{"id":3,"text":"{text}"}}"#)),
                    completed(),
                ]],
                Default::default(),
            );
            let revoked = if at_point { object } else { point };
            assert!(rig.host.kernel_mut().set_call_grant(rig.caller, Target::Kernel(revoked), false));
            rig.fire_and_settle();
            let acts = rig.device.acts();
            assert_eq!(acts.len(), 1, "{tool} point={at_point}: {acts:?}");
            assert_eq!(acts[0].op, op);
            assert_eq!(acts[0].at.map(|p| (p.x, p.y)), at_point.then_some((10.0, 20.0)));
            assert_eq!(acts[0].object_id, (!at_point).then_some(3));
            if op == ActOp::Fill {
                assert_eq!(acts[0].text.as_deref(), Some(text));
            }
            let requests = rig.transport.requests();
            let offered = requests[0].tools.as_ref().unwrap();
            let schema = &offered.iter().find(|t| t["name"] == tool).unwrap()["parameters"];
            let required = schema["required"].as_array().unwrap();
            for (field, allowed) in [("id", !at_point), ("x", at_point), ("y", at_point), ("text", true)] {
                assert_eq!(schema["properties"].get(field).is_some(), allowed, "{schema}");
                assert_eq!(required.iter().any(|n| n == field), allowed, "{schema}");
            }
        }
    }
}

#[test]
fn ambiguous_drag_arguments_never_reach_the_device_queue() {
    for args in [
        r#"{"id":7,"id":8,"to_x":3,"to_y":4}"#,
        r#"{"id":7,"\u0069d":8,"to_x":3,"to_y":4}"#,
        r#"{"id":7,"from_x":1,"from_y":2,"to_x":3,"to_y":4}"#,
        r#"{"from_x":1,"from_y":2,"to_x":1000,"to_x":3,"to_y":4}"#,
        r#"{"action":{"drag_object":{"object":7,"object":8,"to_x":3,"to_y":4}}}"#,
        r#"{"action":{"drag_object":{"object":0,"to_x":3,"to_y":4}}}"#,
    ] {
        let mut rig = Rig::new(
            Ring::Reactor,
            &["drag"],
            false,
            vec![vec![call("d", "drag", args), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        assert!(rig.device.acts().is_empty(), "{args}");
        let events = rig.host.bus().snapshot(0);
        assert!(events.iter().all(|e| !matches!(
            e.kind,
            EventKind::EffectQueued | EventKind::EffectDispatched | EventKind::EffectApplied
        )), "{args}");
    }
}

#[test]
fn drag_requires_a_live_entry_and_carries_both_endpoints_to_the_device() {
    use hyperreactor_kernel::{entries::Builtin, tools::Status as CallStatus, triggers::Target};
    for (args, object) in [
        (r#"{"from_x":1,"from_y":2,"to_x":30,"to_y":40}"#, None),
        (r#"{"id":7,"to_x":30,"to_y":40}"#, Some(7)),
    ] {
        for (tail, revoked) in [(&["drag"][..], false), (&["drag"][..], true), (&[][..], false)] {
            let mut rig = Rig::new(
                Ring::Reactor, tail, false,
                vec![vec![call("d", "drag", args), completed()]],
                Default::default(),
            );
            if revoked {
                assert!(rig.host.kernel_mut().set_call_grant(rig.caller, Target::Kernel(Builtin::Drag), false));
            }
            rig.fire_and_settle();
            let requests = rig.transport.requests();
            let tool = requests[0].tools.as_ref().unwrap().iter().find(|t| t["name"] == "drag");
            let acts = rig.device.acts();
            if revoked || tail.is_empty() {
                assert!(tool.is_none());
                assert!(acts.is_empty(), "a hidden drag was dispatched");
                continue;
            }
            let params = &tool.expect("the caller offers drag")["parameters"];
            for key in ["from_x", "from_y", "to_x", "to_y", "id"] {
                assert_eq!(params["properties"][key]["type"], "integer");
            }
            assert_eq!(params["required"], serde_json::json!(["to_x", "to_y"]));
            assert_eq!(params["additionalProperties"], false);
            assert_eq!(acts.len(), 1);
            assert_eq!(acts[0].op, ActOp::Drag);
            assert_eq!(acts[0].from.map(|p| (p.x, p.y)), object.is_none().then_some((1.0, 2.0)));
            assert_eq!(acts[0].object_id, object);
            assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)));
            let receipts: Vec<_> = rig.host.kernel().receipts(rig.caller, 0, u64::MAX).collect();
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].method, Builtin::Drag);
            assert_eq!(receipts[0].status, CallStatus::Success);
            assert!(receipts[0].reported_success);
        }
    }
}

#[test]
fn w2_5_every_device_action_reaches_device_or_output_when_authorized_and_nothing_when_denied() {
    // (tool, args, required kernel right, expected act op or output marker)
    let table: &[(&str, &str, Rights, Option<ActOp>, Option<&str>)] = &[
        ("click", r#"{"x":10,"y":20}"#, Rights::HID, Some(ActOp::Click), None),
        ("dblclick", r#"{"x":10,"y":20}"#, Rights::HID, Some(ActOp::Dblclick), None),
        ("move", r#"{"x":10,"y":20}"#, Rights::HID, Some(ActOp::Move), None),
        ("drag", r#"{"from_x":1,"from_y":2,"to_x":30,"to_y":40}"#, Rights::HID, Some(ActOp::Drag), None),
        ("scroll", r#"{"x":10,"y":20,"text":"0,40"}"#, Rights::HID, Some(ActOp::Scroll), None),
        ("hover", r#"{"id":1}"#, Rights::HID, Some(ActOp::Hover), None),
        ("fill", r#"{"id":1,"text":"hi"}"#, Rights::HID, Some(ActOp::Fill), None),
        ("press", r#"{"text":"Enter"}"#, Rights::HID, Some(ActOp::Press), None),
        ("key_down", r#"{"text":"Shift"}"#, Rights::HID, Some(ActOp::HoldKey), None),
        ("key_up", r#"{"text":"Shift"}"#, Rights::HID, Some(ActOp::KeyUp), None),
        ("hold_key", r#"{"text":"Shift"}"#, Rights::HID, Some(ActOp::HoldKey), None),
        ("hold_button", r#"{"text":"left"}"#, Rights::HID, Some(ActOp::HoldButton), None),
        ("focus", r#"{"window":7}"#, Rights::HID, Some(ActOp::Focus), None),
        ("virtual_click", r#"{"window":7,"x":1,"y":2}"#, Rights::VIRTUAL, Some(ActOp::VirtualClick), None),
        ("speak", r#"{"text":"hi"}"#, Rights::TTS, None, Some("speak")),
        ("display", r#"{"text":"hud"}"#, Rights::HUD, None, Some("display")),
        ("announce", r#"{"text":"both"}"#, Rights::TTS | Rights::HUD, None, Some("announce")),
        ("capture", r#"{}"#, Rights::VIEW, None, Some("capture")),
    ];
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        for (tool, args, required, want_op, want_output) in table {
            // Authorized: the call from the real model stream reaches the
            // recording device (or speech/HUD output / capture request).
            let mut rig = Rig::new(
                ring,
                ALL_TAIL,
                true,
                vec![vec![
                    call("c1", tool, args),
                    completed(),
                ]],
                Default::default(),
            );
            rig.fire_and_settle();
            assert!(
                rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
                "authorized {tool} ({ring:?}) round did not settle"
            );
            assert_eq!(rig.refused(), 0, "authorized {tool} ({ring:?}) was refused");
            if let Some(op) = want_op {
                let acts = rig.device.acts();
                assert_eq!(acts.len(), 1, "authorized {tool} ({ring:?}) reached device {acts:?}");
                assert_eq!(acts[0].op, *op, "authorized {tool} ({ring:?}) act op");
            } else {
                match *want_output {
                    Some("speak") => assert_eq!(rig.output.spoken(), vec!["hi".to_owned()], "{tool} {ring:?}"),
                    Some("display") => assert_eq!(rig.output.displayed(), vec!["hud".to_owned()], "{tool} {ring:?}"),
                    Some("announce") => {
                        assert_eq!(rig.output.spoken(), vec!["both".to_owned()], "{tool} {ring:?}");
                        assert_eq!(rig.output.displayed(), vec!["both".to_owned()], "{tool} {ring:?}");
                    }
                    Some("capture") => {
                        assert_eq!(rig.capture_requests(), 1, "capture {ring:?} reached device requests");
                    }
                    _ => unreachable!(),
                }
            }

            // Denied: the same call with the kernel capability revoked reaches
            // nothing and is not dispatched as an applied effect.
            let mut rig = Rig::new(
                ring,
                ALL_TAIL,
                true,
                vec![vec![
                    call("c1", tool, args),
                    completed(),
                ]],
                Default::default(),
            );
            assert!(rig.host.kernel_mut().revoke(None, rig.caller, *required, |_, _, _| true));
            rig.fire_and_settle();
            rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
            assert!(rig.device.acts().is_empty(), "denied {tool} ({ring:?}) reached device: {:?}", rig.device.acts());
            assert!(rig.output.spoken().is_empty(), "denied {tool} ({ring:?}) spoke");
            assert!(rig.output.displayed().is_empty(), "denied {tool} ({ring:?}) displayed");
            assert_eq!(rig.capture_requests(), 0, "denied {tool} ({ring:?}) captured");
            let dispatched = rig
                .host
                .bus()
                .snapshot(0)
                .into_iter()
                .filter(|e| e.kind == EventKind::EffectDispatched)
                .count();
            assert_eq!(dispatched, 0, "denied {tool} ({ring:?}) dispatched an effect");
        }
    }
}

#[test]
fn duplicate_coordinates_cannot_reach_the_recording_device() {
    let mut rig = Rig::new(
        Ring::Reactor,
        &["click"],
        false,
        vec![vec![call("c", "click", r#"{"x":1,"x":2,"y":3}"#), completed()]],
        Default::default(),
    );
    rig.fire_and_settle();
    assert!(rig.device.acts().is_empty());
    assert!(rig.host.bus().snapshot(0).iter().all(|e| {
        !matches!(e.kind, EventKind::EffectQueued | EventKind::EffectDispatched | EventKind::EffectApplied)
    }));
}

#[test]
fn w2_5_narrow_tail_only_click_and_speak_declared_and_other_calls_refused() {
use hyperreactor_kernel::{
        contract::config::Ring as CRing,
        host::assembly::core_tool_names,
        prompt::Offer,
        entries::Builtin,
    };
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        // Authorized click and speak run; the unconfigured dblclick, macro and
        // archive edit/sql calls in the same stream are refused by parser/host
        // and never reach the device.
        let mut rig = Rig::new(
            ring,
            &["click", "speak"],
            true,
            vec![vec![
                call("c1", "click", r#"{"x":10,"y":20}"#),
                call("c2", "speak", r#"{"text":"hi"}"#),
                call("c3", "dblclick", r#"{"x":10,"y":20}"#),
                call("c4", "macro", r#"{"id":"A"}"#),
                call("c5", "edit", r#"[{"Keep":1}]"#),
                call("c6", "sql", r#"{"query":"SELECT 1"}"#),
                call("c7", "define", r#"{"target":"T1","code":"A","steps":[]}"#),
                completed(),
            ]],
            Default::default(),
        );
        rig.fire_and_settle();
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty());
        let acts = rig.device.acts();
        assert_eq!(acts.len(), 1, "only the configured click acts ({ring:?}): {acts:?}");
        assert_eq!(acts[0].op, ActOp::Click);
        assert_eq!(rig.output.spoken(), vec!["hi".to_owned()]);
        let refused_ops: Vec<String> = rig
            .host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|e| e.kind == EventKind::Other("intent.refused".to_owned()))
            .filter_map(|e| e.data["op"].as_str().map(str::to_owned))
            .collect();
        assert!(
            rig.refused() >= 2,
            "unconfigured calls are refused ({ring:?}): ops={refused_ops:?}"
        );
        // The unified host now installs the real macro handler at startup, so
        // `macro` and `define` calls reach its gate: no grant is held here
        // (`macro`), and the withdrawal names no bound character (`define`).
        // With W6's sqlite archive host the edit/sql handlers are genuinely
        // wired and effective, so they are not refusals; an unwired (no-sqlite)
        // build still refuses both before any effect.
        for op in ["macro", "define"] {
            assert!(refused_ops.contains(&op.to_owned()), "unwired {op} must be refused explicitly ({ring:?}): {refused_ops:?}");
        }
        #[cfg(feature = "sqlite")]
        {
            // A wired edit handler validates the operation against the source
            // prefix. This role's initial prefix has no items, so Keep(1) is
            // an explicit structural rejection from the archive editor, not
            // an unwired/unauthorized refusal. sql succeeds immediately.
            let refused: Vec<(String, String)> = rig
                .host
                .bus()
                .snapshot(0)
                .into_iter()
                .filter(|event| event.kind == EventKind::Other("intent.refused".to_owned()))
                .filter_map(|event| Some((event.data["op"].as_str()?.to_owned(), event.data["reason"].as_str()?.to_owned())))
                .collect();
            let edit_reason = refused
                .iter()
                .find(|(op, _)| op == "edit")
                .map(|(_, reason)| reason)
                .expect("wired edit reports its validation rejection");
            assert!(
                edit_reason.contains("rejected:") && edit_reason.contains("source items"),
                "wired edit must reach archive validation ({ring:?}): {edit_reason}"
            );
            assert!(
                !edit_reason.contains("not wired") && !edit_reason.contains("no context archive") && !edit_reason.contains("not authorized"),
                "wired edit must not be refused as missing handler or rights ({ring:?}): {edit_reason}"
            );
            assert!(!refused.iter().any(|(op, _)| op == "sql"), "wired sql must be handled, not refused ({ring:?}): {refused:?}");
            let archive_events = rig.host.archive_mut().drain_events();
            assert!(archive_events.is_empty(), "the out-of-range edit published no node ({ring:?}): {archive_events:?}");
            assert!(rig.drive_until(|r| r.host.archive().writes_ready()), "wired archive writes settle ({ring:?})");
            let head = rig.host.archive().head(Some(rig.caller)).expect("archived round");
            let archive = rig.host.harness_mut().archive_mut().unwrap();
            let items: Vec<String> = archive.load(head).unwrap().items().map(|item| item.to_string()).collect();
            let rows = archive.load(head).unwrap().items().any(|item| {
                item["output"].as_str().is_some_and(|out| out.contains("\"state\":\"Rows\""))
            });
            assert!(rows, "wired sql SELECT 1 returns its Rows tool result ({ring:?}): {items:?}");
        }
        #[cfg(not(feature = "sqlite"))]
        for op in ["edit", "sql"] {
            assert!(refused_ops.contains(&op.to_owned()), "unwired {op} must be refused explicitly ({ring:?}): {refused_ops:?}");
        }
        // The final request declares only available tools: configured action
        // tools plus the sqlite host's wired archive handlers.
        let req = &rig.transport.requests()[0];
        let names: Vec<&str> = req
            .tools
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        for expected in ["tg", "click", "speak", "signal", "call", "reply", "text", "wait", "end", "renew", "any", "track", "program"] {
            assert!(names.contains(&expected), "{ring:?} missing {expected}: {names:?}");
        }
        for absent in [
            "dblclick", "move", "scroll", "hover", "fill", "press", "key_down",
            "key_up", "hold_key", "hold_button", "focus", "virtual_click",
            "display", "announce", "capture", "drag", "macro",
        ] {
            assert!(!names.contains(&absent), "{ring:?} advertised {absent}: {names:?}");
        }
        // The real macro handler is installed: Ring 0/1 see `define` (a Ring 1
        // with missing rights still reaches the publish refusal); Ring 2 is
        // never a publisher. `macro` stays absent until this Trigger holds a
        // usable live use grant (it holds none here).
        let is_reactor = ring == Ring::Reactor;
        assert_eq!(
            names.contains(&"define"),
            !is_reactor,
            "{ring:?} define advertisement: {names:?}"
        );
        #[cfg(feature = "sqlite")]
        for present in ["edit", "sql"] {
            assert!(names.contains(&present), "{ring:?} missing wired {present}: {names:?}");
        }
        #[cfg(not(feature = "sqlite"))]
        for absent in ["edit", "sql"] {
            assert!(!names.contains(&absent), "{ring:?} advertised unwired {absent}: {names:?}");
        }
        // Actions menu is exactly the Tail.
        let content = req.input[0]["content"].as_array().unwrap();
        assert_eq!(content[1]["text"], json!("Actions: [click, speak]"));
        let _ = (CRing::System, core_tool_names, Offer::Direct(Builtin::Click));
    }
    // With macro/archive capabilities declared by a host that wires them, the
    // same Tail request carries them; the host declaration is the switch.
    let (rig_ring, _) = (Ring::System, ());
    let mut rig = Rig::new(
        rig_ring,
        &["click", "speak"],
        true,
        vec![vec![
            call("c1", "macro", r#"{"id":"A"}"#),
            call("c2", "define", r#"{"target":"T2","code":"A","steps":[]}"#),
            call("c3", "edit", r#"[{"Keep":1}]"#),
            call("c4", "sql", r#"{"query":"SELECT 1"}"#),
            completed(),
        ]],
        Default::default(),
    );
    // Rig::new registered a wildcard caller. Park it on another channel so the
    // enabled declaration below is exercised by a single round: the caller is
    // not racing this round with an earlier async archive commit (that race
    // legitimately answers SQL with NotYetVisible, which is tested in
    // w6_context). With no unrelated pending commit the wired SQL tool must
    // reach the archive and return its Rows result deterministically.
    let mut parked = model_config(CRing::System, &["click", "speak"], true, RenewMode::Auto);
    parked.source.external = Some(ExternalSpec { channel: "caller-parked".into() });
    rig.host
        .kernel_mut()
        .replace_config(
            rig.caller,
            Arc::new(parked),
            hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("the original caller is parked on an unused channel");
    rig.host.enable_core_tools(["macro", "define", "edit", "sql"]);
    // New capability declarations affect prefixes registered afterwards.
    let mut enabled_cfg = model_config(
        hyperreactor_kernel::contract::config::Ring::Reactor,
        &["click", "speak"],
        true,
        RenewMode::Auto,
    );
    enabled_cfg.input.blocks[0].text = "enabled".into();
    enabled_cfg.source.external = Some(ExternalSpec { channel: "enabled".into() });
    let extra = rig
        .host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(enabled_cfg),
            rig.now,
        )
        .unwrap();
    let _ = extra;
    rig.host.deliver(
        Event::ExternalChannel { channel: "enabled".into() },
        rig.now,
    );
    rig.drive_until(|r| {
        r.transport
            .requests()
            .iter()
            .any(|q| serde_json::to_string(&q.input).unwrap().contains("enabled"))
    });
    let enabled = rig
        .transport
        .requests()
        .into_iter()
        .find(|q| serde_json::to_string(&q.input).unwrap().contains("enabled"))
        .expect("enabled request");
    let names: Vec<&str> = enabled
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    // The enabled Trigger is Ring 2 Reactor: it gets the wired archive tools
    // but is not offered the publisher tool `define`, and no use grant exists
    // so the `macro` invoker is not advertised either. Its script still asks
    // for macro/define: the real handler must refuse both below.
    for present in ["edit", "sql"] {
        assert!(names.contains(&present), "declared capability {present} missing: {names:?}");
    }
    for absent in ["macro", "define"] {
        assert!(!names.contains(&absent), "Ring 2 without a grant advertised {absent}: {names:?}");
    }
    assert!(
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
        "the enabled-capability round settled"
    );
    let aborted = rig.host.bus().snapshot(0).into_iter().filter(|e| e.kind == EventKind::RoundAborted).count();
    assert_eq!(aborted, 0, "enabled core tool arguments parse; no protocol abort: {:?}", rig.host.bus().snapshot(0).iter().map(|e| (e.kind.as_str(), e.data.clone())).collect::<Vec<_>>());
    let refused: Vec<(String, String)> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::Other("intent.refused".to_owned()))
        .filter_map(|e| Some((e.data["op"].as_str()?.to_owned(), e.data["reason"].as_str()?.to_owned())))
        .collect();
    // The real macro handler refuses these calls: no grant, and a Reactor may
    // not publish. With W6's sqlite archive, edit and sql are real handlers
    // and must succeed instead; with no archive feature their enabled
    // declarations are refused at the archive handler gate.
    for op in ["macro", "define"] {
        let hit = refused.iter().find(|(name, _)| name == op);
        assert!(hit.is_some(), "enabled {op} call reaches its handler gate: {refused:?}");
        let reason = &hit.unwrap().1;
        assert!(
            reason.contains("not wired") || reason.contains("archive") || reason.contains("macro") || reason.contains("context"),
            "enabled {op} refused by a real handler, not by parsing: {reason}"
        );
    }
    #[cfg(feature = "sqlite")]
    {
        // The enabled edit call is parsed and reaches the real archive editor;
        // its Keep(1) on the empty initial prefix is rejected structurally.
        // sql is fully handled and returns its Rows tool result.
        let edit = refused.iter().find(|(name, _)| name == "edit").expect("wired edit reaches archive validation");
        assert!(
            edit.1.contains("rejected:") && edit.1.contains("source items"),
            "wired enabled edit must be rejected by archive validation, not as unwired: {}",
            edit.1
        );
        assert!(
            !edit.1.contains("not wired") && !edit.1.contains("no context archive") && !edit.1.contains("not authorized"),
            "wired enabled edit must not be refused as missing handler or rights: {}",
            edit.1
        );
        assert!(refused.iter().all(|(name, _)| name != "sql"), "wired enabled sql must succeed instead of being refused: {refused:?}");
        let archive_events = rig.host.archive_mut().drain_events();
        assert!(archive_events.is_empty(), "the invalid edit published no node: {archive_events:?}");
        assert!(rig.drive_until(|r| r.host.archive().writes_ready()), "wired enabled archive writes settle");
        let head = rig.host.archive().head(Some(extra)).expect("archived enabled round");
        let archive = rig.host.harness_mut().archive_mut().unwrap();
        let items: Vec<String> = archive.load(head).unwrap().items().map(|item| item.to_string()).collect();
        let rows = archive.load(head).unwrap().items().any(|item| {
            item["output"].as_str().is_some_and(|out| out.contains("\"state\":\"Rows\""))
        });
        assert!(rows, "wired enabled sql returns rows: {items:?}");
    }
    #[cfg(not(feature = "sqlite"))]
    for op in ["edit", "sql"] {
        let hit = refused.iter().find(|(name, _)| name == op);
        assert!(hit.is_some(), "enabled {op} call reaches its handler gate: {refused:?}");
        let reason = &hit.unwrap().1;
        assert!(
            reason.contains("not wired") || reason.contains("archive") || reason.contains("macro") || reason.contains("context"),
            "enabled {op} refused by the unwired handler, not by parsing/permissions: {reason}"
        );
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn w2_5_wired_edit_and_sql_handlers_change_the_archive_and_return_rows() {
    use hyperreactor_kernel::archive_host::ArchiveEvent;
    let mut rig = Rig::new(
        Ring::System,
        &["click", "speak"],
        true,
        vec![
            vec![Step::Event(TransportEvent::TextDelta("alpha".to_owned())), completed()],
            vec![
                call("e1", "edit", r#"[{"Keep":1},{"Edit":[1,"winner-edit"]}]"#),
                call("s1", "sql", r#"{"query":"SELECT 1 AS value"}"#),
                completed(),
            ],
        ],
        Default::default(),
    );
    rig.fire_and_settle();
    assert!(
        rig.drive_until(|r| r.transport.requests().len() >= 1 && r.host.archive().writes_ready()),
        "the baseline round settles and becomes visible"
    );
    rig.deliver();
    assert!(
        rig.drive_until(|r| r.transport.requests().len() >= 2 && r.host.archive().writes_ready()),
        "the wired edit/sql round settles and becomes visible"
    );
    assert_eq!(rig.transport.requests().len(), 2, "baseline and one wired edit/sql round");
    let events = rig.host.archive_mut().drain_events();
    assert_eq!(events.len(), 1, "the wired edit published exactly one node: {events:?}");
    let ArchiveEvent::Edited { node, source, .. } = &events[0];
    let (edited_node, source) = (*node, *source);
    let head = rig.host.archive().head(Some(rig.caller)).expect("committed edited branch");
    assert_ne!(head, source, "the commit hangs under the published edit node");
    let refused: Vec<String> = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("intent.refused".to_owned()))
        .filter_map(|event| event.data["op"].as_str().map(str::to_owned))
        .collect();
    assert!(refused.iter().all(|op| op != "edit" && op != "sql"), "wired handlers are not refused: {refused:?}");
    let archive = rig.host.harness_mut().archive_mut().unwrap();
    let node = archive.node(edited_node).unwrap().unwrap();
    assert_eq!(node.edited_from, Some(source), "edit CAS base is the baseline head");
    assert_eq!(archive.node(head).unwrap().unwrap().parent, Some(edited_node), "commit parent is the edit node");
    let items: Vec<String> = archive.load(head).unwrap().items().map(|item| item.to_string()).collect();
    assert!(items.iter().any(|item| item.contains("winner-edit")), "the replacement text is in the new branch: {items:?}");
    assert!(items.iter().all(|item| !item.contains("alpha")), "the replaced baseline text is gone: {items:?}");
    let rows = archive
        .load(head)
        .unwrap()
        .items()
        .any(|item| item["output"].as_str().is_some_and(|out| out.contains("\"state\":\"Rows\"")));
    assert!(rows, "the wired sql tool returns its Rows result in the committed branch: {items:?}");
}
