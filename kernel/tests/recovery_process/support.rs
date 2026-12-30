//! Stateless harness shared by the recovery_process scenarios.
//!
//! Every item here is a pure function or a per-test value: there is no
//! process-wide mutable state, environment variable, lock, or fixed path.
//! Scenario builders, raw-receipt assertions, and worker bodies stay in each
//! scenario module.
use super::*;
use hyperreactor_kernel::{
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
