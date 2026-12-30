//! Stateless harness shared by the recovery_process scenarios.
//!
//! Every item here is pure data or a pure function: there is no
//! process-wide mutable state, environment variable, lock, or fixed path.
//! Stateless scenario builders live here; raw-receipt assertions and worker
//! bodies stay in each scenario module.
use super::*;
use hyperreactor_kernel::{
    adapter::{Caps, Device, DeviceMessage, DeviceRequest, Ticket},
    checkpoint::DeviceRecord,
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Streams(pub Mutex<Vec<EventSink>>);
impl ModelTransport for Streams {
    fn stream_into(&self, _: ModelRequest, _: CancelToken, sink: EventSink) {
        self.0.lock().unwrap().push(sink);
    }
}

#[track_caller]
pub fn until(h: &mut Host, now: u64, f: impl Fn(&Host) -> bool) {
    let caller = std::panic::Location::caller();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f(h) {
        assert!(
            Instant::now() < deadline,
            "until timeout at {caller}; events: {:?}",
            h.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>()
        );
        h.step(now);
        std::thread::yield_now();
    }
}

#[track_caller]
pub fn wait_until(h: &mut Host, mut now: u64, f: impl Fn(&Host) -> bool, what: &str) {
    let caller = std::panic::Location::caller();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f(h) {
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {what} at {caller}; events={:?}",
            h.bus().snapshot(0).iter().map(|e| (e.kind.to_string(), e.round)).collect::<Vec<_>>()
        );
        h.step(now);
        now = now.saturating_add(1_000);
        std::thread::yield_now();
    }
}

pub fn deliver_flow(h: &mut Host, now: u64) {
    assert_eq!(h.deliver(Event::ExternalChannel { channel: "flow".into() }, now), 1);
}

pub fn click_tool(sink: &EventSink, id: &str, x: u32, y: u32) {
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: id.into(),
        name: "click".into(),
        arguments: format!(r#"{{"x":{x},"y":{y}}}"#),
    }));
}

pub fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hr-combined-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    dir
}

/// The fresh-delivery script a recovered Host must consume.
///
/// Every variant starts with the same click-only turn: a `fresh-click`
/// FunctionArgsDone at `{"x":31,"y":41}`, then `Completed`. Later turns are
/// listed explicitly so each scenario's script and its order stay visible.
#[derive(Clone, Copy)]
pub enum FreshTransport {
    /// One click turn: `fresh-click`, then `Completed`.
    ClickOnly,
    /// A click turn, a `press_twice` macro turn, then one empty `Completed` turn.
    ClickThenMacroPressTwice,
    /// A click turn, a `press` macro turn, then one empty `Completed` turn.
    ClickThenMacroPress,
    /// A click turn, a `press_wait_press` macro turn with a
    /// `fresh-macro-step` text delta, then one empty `Completed` turn.
    ClickThenMacroPressWaitPress,
    /// A click turn, a `press_then_wait` macro turn with a
    /// `fresh-macro-step` text delta, then one empty `Completed` turn.
    ClickThenMacroPressThenWait,
}

pub fn fresh_transport(script: FreshTransport) -> Arc<ScriptedTransport> {
    match script {
        FreshTransport::ClickOnly => Arc::new(ScriptedTransport::new(vec![vec![
            Step::Event(TransportEvent::FunctionArgsDone {
                call_id: "fresh-click".into(),
                name: "click".into(),
                arguments: r#"{"x":31,"y":41}"#.into(),
            }),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]])),
        FreshTransport::ClickThenMacroPressTwice => Arc::new(ScriptedTransport::new(vec![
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
        ])),
        FreshTransport::ClickThenMacroPress => Arc::new(ScriptedTransport::new(vec![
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
                    arguments: r#"{"id":"press","args":[]}"#.into(),
                }),
                Step::Event(TransportEvent::Completed { usage: None }),
            ],
            vec![Step::Event(TransportEvent::Completed { usage: None })],
        ])),
        FreshTransport::ClickThenMacroPressWaitPress => Arc::new(ScriptedTransport::new(vec![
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
        ])),
        FreshTransport::ClickThenMacroPressThenWait => Arc::new(ScriptedTransport::new(vec![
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
        ])),
    }
}

/// How the worker subprocess is expected to end at the window under test.
#[derive(Clone, Copy)]
pub enum ChildExit {
    /// Exit code 74: the worker checkpointed and left the hard-kill window itself.
    HardKillWindow,
    /// Exit code 73: the worker exited inside the macro send.
    InsideMacroSend,
    /// Exit code 73: the worker exited inside the model send.
    InsideModelSend,
    /// Exit code 73: the worker exited inside the Program send.
    InsideProgramSend,
}

impl ChildExit {
    fn code(self) -> i32 {
        match self {
            ChildExit::HardKillWindow => 74,
            ChildExit::InsideMacroSend | ChildExit::InsideModelSend | ChildExit::InsideProgramSend => 73,
        }
    }

    fn expectation(self) -> &'static str {
        match self {
            ChildExit::HardKillWindow => "reach the hard-kill window",
            ChildExit::InsideMacroSend => "exit inside the macro send",
            ChildExit::InsideModelSend => "exit inside the model send",
            ChildExit::InsideProgramSend => "exit inside the Program send",
        }
    }
}

#[track_caller]
pub fn spawn_child(worker: &str, env_key: &str, dir: &Path, expected: ChildExit) {
    let caller = std::panic::Location::caller();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", worker, "--nocapture"])
        .env(env_key, dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {worker} child at {caller}: {e}"));
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("{worker} worker timeout at {caller}: {}", String::from_utf8_lossy(&out.stderr));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if status.code() != Some(expected.code()) {
        let out = child.wait_with_output().unwrap();
        panic!(
            "{worker} worker did not {} at {caller}: {status}: {}",
            expected.expectation(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(dir.join("state.json.lock").exists(), "hard-killed child leaves its owner lock marker");
}

/// Which effect-id relation a recovered receipt must preserve.
#[derive(Clone, Copy)]
pub enum EffectIdCheck {
    /// `rec.effect_id == 1`.
    FixedOne,
    /// `json!(rec.effect_id) == raw["effect_id"]`.
    Raw,
}

/// Which invocation-attribution assertion a recovered receipt must satisfy.
///
/// `RawStaysNone` and `MustBeNone` cover the invocation shapes used by the
/// model and Program scenarios; one shared assertion expresses every
/// attribution shape in the suite.
#[derive(Clone, Copy)]
pub enum InvocationCheck {
    /// `json!(rec.invocation) == raw["invocation"]`, as a macro invocation.
    RawMacro,
    /// `json!(rec.invocation) == raw["invocation"]`, expected to stay null.
    RawStaysNone,
    /// `rec.invocation == None`.
    MustBeNone,
}

/// Whether the recovered receipt `round` is compared with the raw record.
#[derive(Clone, Copy)]
pub enum RoundCheck {
    Raw,
    Unchecked,
}

pub fn assert_receipt_attribution(rec: &DeviceRecord, raw: &serde_json::Value, effect: EffectIdCheck, invocation: InvocationCheck, round: RoundCheck) {
    assert_eq!(json!(rec.id), raw["id"], "action_id unchanged by recovery");
    assert_eq!(rec.ticket, raw["ticket"].as_u64());
    assert_eq!(json!(rec.trigger), raw["trigger"], "trigger attribution preserved");
    match effect {
        EffectIdCheck::FixedOne => assert_eq!(rec.effect_id, 1),
        EffectIdCheck::Raw => assert_eq!(json!(rec.effect_id), raw["effect_id"], "effect id preserved"),
    }
    match invocation {
        InvocationCheck::RawMacro => assert_eq!(json!(rec.invocation), raw["invocation"], "macro invocation id preserved"),
        InvocationCheck::RawStaysNone => assert_eq!(json!(rec.invocation), raw["invocation"], "invocation stays None"),
        InvocationCheck::MustBeNone => assert_eq!(rec.invocation, None),
    }
    if let RoundCheck::Raw = round {
        assert_eq!(json!(rec.round), raw["round"], "round preserved");
    }
}

/// The hard-kill model Trigger that invokes the shared Macro runner.
pub fn macro_trigger() -> TriggerConfig {
    let mut c = llm_flow_trigger(&["macro"], "invoke macro");
    c.source.external = Some(ExternalSpec {
        channel: "macro-go".into(),
    });
    c
}

/// The click Program Trigger used by the Program recovery scenarios.
pub fn click_program_trigger() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: "go".into(),
    });
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef {
        id: 90,
        version: None,
        function: "run".into(),
    });
    c.limits.max_fires = Some(8);
    c.limits.expires_at_us = Some(NOW + 500_000_000);
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

/// Limits shared by the click Program registry builders.
pub fn program_limits() -> Limits {
    Limits {
        concurrency: 2.try_into().unwrap(),
        pending_per_trigger: 4.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

/// Definition of the press_twice macro: two clicks, then true.
pub fn press_twice_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press_twice");
    def["returns"] = json!("bool");
    def["required_rights"] = json!(["hid"]);
    def["effects"] =
        json!({"actions":["click"],"resources":["hid"],"max_effects":2,"allow_high_risk":false});
    def["budget"]["max_effects"] = json!(2);
    def["steps"] = json!([
        {"id":"press1","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
        {"id":"press2","after":["press1"],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":12,"y":22},"resources":["hid"],"high_risk":false}},
        {"id":"done","after":["press2"],"rights":[],"body":{"kind":"return","value":true}}
    ]);
    def
}

/// Definition of the press_wait_press macro: click, model step, click.
pub fn press_wait_press_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press_wait_press");
    def["returns"] = json!("text");
    def["required_rights"] = json!(["hid", "inference"]);
    def["effects"] =
        json!({"actions":["click"],"resources":["hid"],"max_effects":2,"allow_high_risk":false});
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

/// Definition of the press macro: one click, then true.
pub fn press_macro_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press");
    def["returns"] = json!("bool");
    def["required_rights"] = json!(["hid"]);
    def["effects"] =
        json!({"actions":["click"],"resources":["hid"],"max_effects":1,"allow_high_risk":false});
    def["budget"]["max_effects"] = json!(1);
    def["steps"] = json!([
        {"id":"press","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
        {"id":"done","after":["press"],"rights":[],"body":{"kind":"return","value":true}}
    ]);
    def
}

/// Definition of the press_then_wait macro: click, then a waiting model step.
pub fn press_then_wait_def() -> serde_json::Value {
    let mut def = macro_model_def();
    def["id"] = json!("press_then_wait");
    def["returns"] = json!("text");
    def["required_rights"] = json!(["hid", "inference"]);
    def["effects"] =
        json!({"actions":["click"],"resources":["hid"],"max_effects":1,"allow_high_risk":false});
    def["budget"]["max_effects"] = json!(1);
    def["steps"] = json!([
        {"id":"press","after":[],"rights":["hid"],"body":{"kind":"effect","op":"click","args":{"x":11,"y":21},"resources":["hid"],"high_risk":false}},
        {"id":"ask","after":["press"],"rights":["inference"],"output":{"name":"answer","ty":"text"},"body":{"kind":"model","prompt":"wait for model","effort":"low","tools":[],"inputs":[]}},
        {"id":"done","after":["ask"],"rights":[],"body":{"kind":"return","value":{"$step":"ask"}}}
    ]);
    def
}

/// The published macro a scripted macro_call asks the model to invoke.
#[derive(Clone, Copy)]
pub enum MacroCallId {
    PressTwice,
    PressWaitPress,
    Press,
    PressThenWait,
}

/// Send the FunctionArgsDone that invokes the selected published macro.
pub fn macro_call(sink: &EventSink, id: &str, macro_id: MacroCallId) {
    let arguments = match macro_id {
        MacroCallId::PressTwice => r#"{"id":"press_twice","args":[]}"#,
        MacroCallId::PressWaitPress => r#"{"id":"press_wait_press","args":[]}"#,
        MacroCallId::Press => r#"{"id":"press","args":[]}"#,
        MacroCallId::PressThenWait => r#"{"id":"press_then_wait","args":[]}"#,
    };
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: id.into(),
        name: "macro".into(),
        arguments: arguments.into(),
    }));
}

/// Registry for the single-click Program round at (31, 42).
pub fn click_registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 })
            .map_err(|error| format!("{error:?}"))?;
        Ok(())
    });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(90, program_limits()).entry(EntrySpec {
        name: "run".into(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
    registry
}

/// Registry for the two-click Program round at (31, 42) then (32, 43).
pub fn two_click_registry() -> ProgramRegistry {
    let body = Arc::new(|ctx: &mut ProgramCtx| -> Result<(), String> {
        ctx.act(Action::Click { x: 31, y: 42 })
            .map_err(|error| format!("{error:?}"))?;
        ctx.act(Action::Click { x: 32, y: 43 })
            .map_err(|error| format!("{error:?}"))?;
        Ok(())
    });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(90, program_limits()).entry(EntrySpec {
        name: "run".into(),
        access: Access::Concurrent(1.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }));
    registry
}

/// Device wrapper that exits the worker inside the `send` that reaches the
/// `at`-th recorded action, before the Host receives a ticket.
pub struct CutAt {
    pub device: Arc<RecordingDevice>,
    pub at: usize,
}
impl Device for CutAt {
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
