//! T4: declarative `validity.guards` through the formal Host entry.
//!
//! Every case builds the real host, registers through `Host::register`, drives
//! a scripted model transport and records device requests. No case installs a
//! kernel guard by hand: the Host installs `guard_bindings` into the guarded
//! dispatch path on registration and before every device dispatch.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::{
        self, ActOp, Candidate, DeviceMessage, Event as AdapterEvent, EventKind as AdapterEventKind,
    },
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, GuardKind, GuardSpec, RenewMode, SourceKind,
            TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind, ObsEvent},
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    roi::Roi,
    tools::{Action, GuardVerdict, Status as CallStatus},
    tracking::{Method, Policy as TrackPolicy, Tracker},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
    vision::Icon,
};
use serde_json::json;
use std::num::NonZeroUsize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use std::time::Duration;

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 2_000_000;
const ACTIONS: &[&str] = &[
    "click",
    "dbl_click",
    "type",
    "press",
    "hold_key",
    "key_up",
    "hold_button",
    "move",
    "scroll",
    "hover",
    "focus",
    "virtual_click",
    "speak",
    "display",
    "announce",
    "capture",
    "scroll_at",
    "drag",
    "fill_at",
];

fn call(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

fn completed() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn click_at(x: i32, y: i32) -> Vec<Step> {
    vec![
        call("c1", "click", &format!(r#"{{"x":{x},"y":{y}}}"#)),
        completed(),
    ]
}

fn click_script() -> Vec<Step> {
    click_at(10, 20)
}

fn model_config() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.identity.ring = hyperreactor_kernel::contract::config::Ring::System;
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: "*".into(),
    });
    c.target.kind = TargetKind::Llm;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "perform the guarded action".into(),
        ..Default::default()
    }];
    c.input.tools.core = true;
    c.input.tools.tail = ACTIONS.iter().map(|s| (*s).to_owned()).collect();
    c.schedule.max_inflight = Some(8);
    c.limits.max_fires = Some(100);
    c.limits.expires_at_us = Some(1_000_000_000);
    c.lifecycle.renew_mode = RenewMode::Auto;
    c
}

fn program_guard(entry: &str, reference: &str) -> GuardSpec {
    GuardSpec {
        kind: GuardKind::Program,
        entry: entry.to_owned(),
        params: serde_json::from_value(json!({ "program": reference })).expect("object"),
    }
}

fn builtin_guard(entry: &str, params: serde_json::Value) -> GuardSpec {
    GuardSpec {
        kind: GuardKind::Builtin,
        entry: entry.to_owned(),
        params: params
            .as_object()
            .expect("params object")
            .clone()
            .into_iter()
            .collect(),
    }
}

struct GuardPrograms {
    count: Arc<AtomicUsize>,
    allow_flag: Arc<AtomicBool>,
}
impl GuardPrograms {
    fn new() -> Self {
        Self {
            count: Arc::new(AtomicUsize::new(0)),
            allow_flag: Arc::new(AtomicBool::new(true)),
        }
    }
}

fn limits(rights: Rights) -> ProgramLimits {
    ProgramLimits {
        concurrency: NonZeroUsize::new(4).expect("non-zero"),
        pending_per_trigger: NonZeroUsize::new(8).expect("non-zero"),
        default: ProgramPolicy::Ordered,
        rights,
    }
}

fn guard_entry(name: &str, rights: Rights, body: Body) -> EntrySpec {
    EntrySpec {
        name: name.to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(1).expect("non-zero")),
        default: ProgramPolicy::Ordered,
        rights,
        body,
    }
}

fn programs(state: &GuardPrograms) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    let count = Arc::clone(&state.count);
    let allow_flag = Arc::clone(&state.allow_flag);
    registry.install(
        ProgramSpec::new(17, limits(Rights::ALL))
            .entry(guard_entry(
                "allow",
                Rights::ALL,
                Body::Guard(Arc::new(|_action: &Action| GuardVerdict::Allow)),
            ))
            .entry(guard_entry(
                "deny",
                Rights::ALL,
                Body::Guard(Arc::new(|_action: &Action| {
                    GuardVerdict::Deny("target is no longer blue".to_owned())
                })),
            ))
            .entry(guard_entry(
                "timeout",
                Rights::ALL,
                Body::Guard(Arc::new(|_action: &Action| {
                    GuardVerdict::TimedOut("state check exceeded its budget".to_owned())
                })),
            ))
            .entry(guard_entry(
                "panic",
                Rights::ALL,
                Body::Guard(Arc::new(|_action: &Action| -> GuardVerdict {
                    panic!("the guard program exploded")
                })),
            ))
            .entry(guard_entry(
                "counted",
                Rights::ALL,
                Body::Guard(Arc::new(move |_action: &Action| {
                    count.fetch_add(1, SeqCst);
                    GuardVerdict::Allow
                })),
            ))
            .entry(guard_entry(
                "flag",
                Rights::ALL,
                Body::Guard(Arc::new(move |_action: &Action| {
                    if allow_flag.load(SeqCst) {
                        GuardVerdict::Allow
                    } else {
                        GuardVerdict::Deny(
                            "target state changed while the action waited".to_owned(),
                        )
                    }
                })),
            ))
            .entry(guard_entry(
                "limited",
                Rights::FIRE | Rights::RUN,
                Body::Guard(Arc::new(|_action: &Action| GuardVerdict::Allow)),
            ))
            .entry(guard_entry(
                "thread",
                Rights::ALL,
                Body::Thread(Arc::new(|_ctx: &mut ProgramCtx| Ok(()))),
            )),
    );
    registry.install(
        ProgramSpec::new(18, limits(Rights::ALL))
            .entry(guard_entry(
                "allow",
                Rights::ALL,
                Body::Guard(Arc::new(|_action: &Action| GuardVerdict::Allow)),
            ))
            .entry(guard_entry(
                "deny",
                Rights::ALL,
                Body::Guard(Arc::new(|_action: &Action| {
                    GuardVerdict::Deny("revision 18 requires a new check".to_owned())
                })),
            )),
    );
    registry
}

struct Rig {
    host: Host,
    device: Arc<RecordingDevice>,
    transport: Arc<ScriptedTransport>,
    now: u64,
}

impl Rig {
    fn new(scripts: Vec<Vec<Step>>, programs: ProgramRegistry) -> Self {
        let mut config = HostConfig::default();
        config.concurrency.slots = 8;
        config.tools.enabled = true;
        config.security.policy = open_policy();
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = Arc::new(ScriptedTransport::new(scripts));
        let mut host = Host::new(
            config,
            HostDeps {
                device: device.clone(),
                output,
                model: Some(transport.clone()),
                bus: EventBus::default(),
                programs,
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        let mut now = NOW;
        for _ in 0..2_000 {
            if host.scene().observed {
                break;
            }
            host.step(now);
            now += 1_000;
            std::thread::sleep(Duration::from_micros(200));
        }
        assert!(host.scene().observed, "the host observed its scene");
        Self {
            host,
            device,
            transport,
            now,
        }
    }

    fn register(&mut self, config: TriggerConfig) -> Handle {
        self.host
            .register(0, Ring::System, Rights::ALL, Arc::new(config), self.now)
            .expect("the guarded Trigger registers")
    }

    fn drive_until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..4_000 {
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

    fn until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..4_000 {
            self.now += 1_000;
            let now = self.now;
            self.host.step(now);
            if done(self) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        false
    }

    fn fire_and_settle(&mut self) {
        let before = self.transport.requests().len();
        assert!(self.host.deliver(Event::External, self.now) >= 1);
        assert!(
            self.drive_until(|rig| rig.transport.requests().len() > before),
            "the model round did not run"
        );
    }

    fn events(&self, kind: &EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| &event.kind == kind)
            .collect()
    }

    fn reasons(&self) -> Vec<String> {
        self.events(&EventKind::EffectRejected)
            .into_iter()
            .filter_map(|event| {
                event
                    .data
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .collect()
    }

    fn acts(&self) -> Vec<adapter::ActRequest> {
        self.device.acts()
    }

    fn check_denied(&self, acts_before: usize, needle: &str) -> Vec<String> {
        assert_eq!(
            self.acts().len(),
            acts_before,
            "a refused guard must send no device action"
        );
        if acts_before == 0 {
            assert!(
                self.events(&EventKind::EffectDispatched).is_empty(),
                "the bridge must not see a dispatched request for a vetoed action"
            );
        }
        let reasons = self.reasons();
        assert!(
            reasons.iter().any(|reason| reason.contains(needle)),
            "expected refusal reason containing {needle:?}, got {reasons:?}"
        );
        reasons
    }
}

#[test]
fn audit_unregistered_guard() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(vec![click_script()], programs(&state));
    let mut config = model_config();
    config.validity.guards = vec![program_guard("click", "P999.absent")];
    let handle = rig.register(config);
    assert_eq!(rig.host.kernel().guard_bindings(handle).len(), 1);
    rig.fire_and_settle();
    let reasons = rig.check_denied(0, "P999.absent");
    assert!(
        reasons
            .iter()
            .any(|reason| reason.contains("not installed")),
        "{reasons:?}"
    );
    assert_eq!(rig.events(&EventKind::EffectQueued).len(), 1);
    assert_eq!(rig.events(&EventKind::EffectApplied).len(), 0);
    println!("audit_unregistered_guard reasons: {reasons:?}");
}

#[test]
fn allowed_program_guard_reaches_the_device_and_every_negative_verdict_is_fail_closed() {
    // Positive control: the same Host/model/device path with a local Rust guard.
    let state = GuardPrograms::new();
    let mut rig = Rig::new(vec![click_script()], programs(&state));
    let mut config = model_config();
    config.validity.guards = vec![program_guard("click", "P17.allow")];
    rig.register(config);
    rig.fire_and_settle();
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "an authorized guard reaches the device once");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((10.0, 20.0)));
    assert_eq!(rig.events(&EventKind::EffectApplied).len(), 1);
    assert!(rig.reasons().is_empty());

    for (reference, needle) in [
        ("P17.deny", "target is no longer blue"),
        ("P17.timeout", "timed out: state check exceeded its budget"),
        ("P17.panic", "panicked while evaluating the action"),
        (
            "P17.absent",
            "guard program P17 has no action entry `absent`",
        ),
        ("P.bad", "invalid guard program reference"),
        ("17.allow", "invalid guard program reference `17.allow`"),
        ("P.allow", "invalid guard program reference `P.allow`"),
    ] {
        let state = GuardPrograms::new();
        let mut rig = Rig::new(vec![click_script()], programs(&state));
        let mut config = model_config();
        config.validity.guards = vec![program_guard("click", reference)];
        rig.register(config);
        rig.fire_and_settle();
        rig.check_denied(0, needle);
    }
}

#[test]
fn guard_program_permission_and_execution_kind_are_validated_before_action() {
    for (reference, needle) in [
        (
            "P17.limited",
            "not authorized to run guard entry P17.limited",
        ),
        ("P17.thread", "not a synchronous local Rust guard program"),
    ] {
        let state = GuardPrograms::new();
        let mut rig = Rig::new(vec![click_script()], programs(&state));
        let mut config = model_config();
        config.validity.guards = vec![program_guard("click", reference)];
        rig.register(config);
        rig.fire_and_settle();
        rig.check_denied(0, needle);
    }
}

#[test]
fn invalid_guard_params_or_entry_are_refused_without_registering_or_acting() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(Vec::new(), programs(&state));
    for spec in [
        GuardSpec {
            kind: GuardKind::Builtin,
            entry: "click".into(),
            params: serde_json::from_value(json!({ "target_visible": false })).expect("object"),
        },
        GuardSpec {
            kind: GuardKind::Builtin,
            entry: "not_an_entry".into(),
            params: serde_json::from_value(json!({ "target_visible": true })).expect("object"),
        },
    ] {
        let mut config = model_config();
        config.validity.guards = vec![spec];
        let error = rig
            .host
            .register(0, Ring::System, Rights::ALL, Arc::new(config), rig.now)
            .expect_err("contract validation refuses an invalid guard declaration");
        let text = format!("{error:?}");
        assert!(
            text.contains("Invalid") && text.contains("validity.guards"),
            "{text}"
        );
    }
    assert!(rig.transport.requests().is_empty());
    assert!(rig.acts().is_empty());
}

#[test]
fn wildcard_and_named_guards_on_the_same_entry_are_all_required() {
    let cases = [
        // (wildcard guard, named click guard, expect act, reason needle)
        (
            "P17.counted",
            "P17.deny",
            false,
            Some("target is no longer blue"),
        ),
        (
            "P17.deny",
            "P17.allow",
            false,
            Some("target is no longer blue"),
        ),
        ("P17.counted", "P17.allow", true, None),
    ];
    for (wildcard, named, expect_act, needle) in cases {
        let state = GuardPrograms::new();
        let count = Arc::clone(&state.count);
        let mut rig = Rig::new(vec![click_script()], programs(&state));
        let mut config = model_config();
        config.validity.guards = vec![program_guard("*", wildcard), program_guard("click", named)];
        rig.register(config);
        rig.fire_and_settle();
        if expect_act {
            assert_eq!(rig.acts().len(), 1, "both required guards allowed");
            assert!(rig.reasons().is_empty());
            assert_eq!(count.load(SeqCst), 1, "the wildcard guard really ran first");
        } else {
            let reasons = rig.check_denied(0, needle.expect("reason"));
            if wildcard == "P17.counted" {
                assert_eq!(
                    count.load(SeqCst),
                    1,
                    "the earlier allow cannot bypass the named veto"
                );
                assert!(
                    reasons
                        .iter()
                        .any(|r| r.contains("program guard `P17.deny`")),
                    "{reasons:?}"
                );
            }
        }
    }
}

#[test]
fn builtin_target_visible_checks_the_live_scene_and_refuses_hidden_or_offscreen_targets() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(
        vec![click_script(), click_script(), click_at(900, 20)],
        programs(&state),
    );
    let mut config = model_config();
    config.validity.guards = vec![builtin_guard("click", json!({ "target_visible": true }))];
    rig.register(config);
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "a visible target in the viewport is allowed"
    );
    // Hide the scene with an adapter scene event; the next click is rechecked.
    rig.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({ "visible": false }),
    }));
    assert!(rig.until(|rig| !rig.host.scene().visible && rig.host.scene().epoch == 2));
    rig.fire_and_settle();
    rig.check_denied(1, "not visible");
    // Make the scene visible again but move generated coordinates offscreen.
    rig.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(3),
        revision: Some(3),
        data: json!({ "visible": true, "foreground": true }),
    }));
    assert!(rig.until(|rig| rig.host.scene().visible && rig.host.scene().epoch == 3));
    rig.fire_and_settle();
    rig.check_denied(1, "outside the visible viewport");
}

#[test]
fn builtin_foreground_window_unchanged_rejects_a_new_window_epoch() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(vec![click_script(), click_script()], programs(&state));
    let mut config = model_config();
    config.validity.guards = vec![builtin_guard(
        "click",
        json!({ "foreground_window": "unchanged" }),
    )];
    rig.register(config);
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "the unchanged foreground window is allowed"
    );
    rig.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({ "foreground": true, "visible": true }),
    }));
    assert!(rig.until(|rig| rig.host.scene().foreground && rig.host.scene().epoch == 2));
    rig.fire_and_settle();
    let reasons = rig.check_denied(1, "foreground window changed");
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("builtin guard foreground_window=unchanged")),
        "{reasons:?}"
    );
    assert_eq!(rig.acts().len(), 1);
}

#[test]
fn a_guard_waits_for_the_reserved_resource_and_rechecks_state_changed_while_queued() {
    let state = GuardPrograms::new();
    let flag = Arc::clone(&state.allow_flag);
    let device = Arc::new(RecordingDevice::default());
    device.hold_acts(true);
    let transport = Arc::new(ScriptedTransport::new(vec![click_script(), click_script()]));
    let mut config = HostConfig::default();
    config.concurrency.slots = 8;
    config.tools.enabled = true;
    config.security.policy = open_policy();
    let mut host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(RecordingOutput::new()),
            model: Some(transport.clone()),
            bus: EventBus::default(),
            programs: programs(&state),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    for _ in 0..2_000 {
        if host.scene().observed {
            break;
        }
        host.step(now);
        now += 1_000;
        std::thread::sleep(Duration::from_micros(200));
    }
    assert!(host.scene().observed);
    let mut config = model_config();
    config.validity.guards = vec![program_guard("click", "P17.flag")];
    let handle = host
        .register(0, Ring::System, Rights::ALL, Arc::new(config), now)
        .unwrap();
    // Round 1: the guard allows, the device receives and holds the first click.
    assert!(host.deliver(Event::External, now) >= 1);
    for _ in 0..4_000 {
        now += 1_000;
        host.step(now);
        if device.acts().len() == 1 && !host.llm_rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!(
        device.acts().len(),
        1,
        "the first click is held on the device"
    );
    assert_eq!(
        host.kernel().status(host.llm_rounds()[0].stream, 1),
        Some(CallStatus::Running)
    );
    // Round 2: its click is queued behind the HID resource of the first.
    assert!(host.deliver(Event::External, now) >= 1);
    for _ in 0..4_000 {
        now += 1_000;
        host.step(now);
        if transport.requests().len() == 2
            && host
                .bus()
                .snapshot(0)
                .iter()
                .filter(|e| e.kind == EventKind::EffectQueued)
                .count()
                == 2
        {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    let queued = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::EffectQueued)
        .count();
    assert_eq!(queued, 2, "both clicks were accepted by the kernel queue");
    assert_eq!(
        device.acts().len(),
        1,
        "the second click has not acquired HID or reached the device"
    );
    // The world changes after the second action was queued but before it gets
    // its resource. Then let the first held request complete.
    flag.store(false, SeqCst);
    device.start_acts();
    for _ in 0..4_000 {
        now += 1_000;
        host.step(now);
        if host.rounds().is_empty() && host.llm_rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!(
        device.acts().len(),
        1,
        "the queued click is vetoed after the resource becomes free"
    );
    let rejected: Vec<ObsEvent> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::EffectRejected)
        .collect();
    assert_eq!(
        rejected.len(),
        1,
        "one observable rejection for the queued click: {rejected:?}"
    );
    let reason = rejected[0].data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("target state changed while the action waited"),
        "{reason}"
    );
    assert!(reason.contains("program guard `P17.flag`"), "{reason}");
    assert_eq!(
        host.bus()
            .snapshot(0)
            .iter()
            .filter(|e| e.kind == EventKind::EffectApplied)
            .count(),
        1
    );
    let _ = handle;
}

fn tg_steps(cmd: &str) -> Vec<Step> {
    let args = serde_json::to_string(&json!({ "cmd": cmd })).expect("arguments");
    vec![call("m1", "tg", &args), completed()]
}

fn refused_intents(rig: &Rig) -> Vec<String> {
    rig.events(&EventKind::Other("intent.refused".to_owned()))
        .into_iter()
        .filter_map(|event| {
            event
                .data
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .collect()
}

#[test]
fn tg_edit_replaces_the_generated_guard_and_program_revision_changes_take_effect() {
    let state = GuardPrograms::new();
    let scripts = vec![
        click_script(),
        tg_steps(
            r#"set T1 {"validity":{"guards":[{"kind":"program","entry":"click","params":{"program":"P17.allow"}}]}}"#,
        ),
        click_script(),
        tg_steps(
            r#"set T1 {"validity":{"guards":[{"kind":"program","entry":"click","params":{"program":"P18.deny"}}]}}"#,
        ),
        click_script(),
        tg_steps(r#"set T1 {"validity":{"guards":{"$remove":[0]}}}"#),
        click_script(),
    ];
    let mut rig = Rig::new(scripts, programs(&state));
    let mut config = model_config();
    config.validity.guards = vec![program_guard("click", "P17.deny")];
    let handle = rig.register(config);
    rig.host
        .harness_mut()
        .allow(handle, handle, "write:validity")
        .expect("the root grants its own Trigger the fresh edit right");
    // Creation bound the first declaration and the deny guard holds.
    rig.fire_and_settle();
    rig.check_denied(0, "P17.deny");
    assert!(
        refused_intents(&rig).is_empty(),
        "{:?}",
        refused_intents(&rig)
    );
    let v1 = rig.host.kernel().config_version(handle).expect("version");

    // First tg edit: P17.deny -> P17.allow. The edit is drain-class, takes
    // effect after this round drains, and the old deny callback must disappear.
    rig.fire_and_settle();
    assert!(
        refused_intents(&rig).is_empty(),
        "{:?}",
        refused_intents(&rig)
    );
    let v2 = rig.host.kernel().config_version(handle).expect("version");
    assert!(v2 > v1, "tg edit took effect: {v1} -> {v2}");
    let bindings = rig.host.kernel().guard_bindings(handle);
    assert_eq!(bindings.len(), 1);
    assert_eq!(
        bindings[0].1.params.get("program").and_then(|v| v.as_str()),
        Some("P17.allow")
    );
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "the edited allow guard lets the click through"
    );
    assert_eq!(rig.events(&EventKind::EffectApplied).len(), 1);

    // Second edit changes the program revision P17 -> P18 on the same entry.
    // A stale installed callback from the previous configuration must not run.
    rig.fire_and_settle();
    assert!(
        refused_intents(&rig).is_empty(),
        "{:?}",
        refused_intents(&rig)
    );
    let v3 = rig.host.kernel().config_version(handle).expect("version");
    assert!(v3 > v2, "program revision edit took effect: {v2} -> {v3}");
    let bindings = rig.host.kernel().guard_bindings(handle);
    assert_eq!(
        bindings[0].1.params.get("program").and_then(|v| v.as_str()),
        Some("P18.deny")
    );
    rig.fire_and_settle();
    let reasons = rig.check_denied(1, "P18.deny");
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("revision 18 requires a new check")),
        "{reasons:?}"
    );

    // A further edit removes the declaration; the old deny callback is cleared
    // rather than left installed forever.
    rig.fire_and_settle();
    assert!(
        refused_intents(&rig).is_empty(),
        "{:?}",
        refused_intents(&rig)
    );
    assert!(rig.host.kernel().guard_bindings(handle).is_empty());
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        2,
        "with no declaration the click is unguarded again"
    );
    assert_eq!(rig.events(&EventKind::EffectApplied).len(), 2);
}

#[test]
fn pause_and_resume_keep_the_declared_guard_installed_and_live() {
    let state = GuardPrograms::new();
    let flag = Arc::clone(&state.allow_flag);
    let mut rig = Rig::new(
        vec![click_script(), click_script(), click_script()],
        programs(&state),
    );
    let mut config = model_config();
    config.validity.guards = vec![program_guard("click", "P17.flag")];
    let handle = rig.register(config);
    rig.fire_and_settle();
    assert_eq!(rig.acts().len(), 1);
    let current = rig.host.kernel().config(handle).expect("config").clone();
    let mut paused = (*current).clone();
    paused.lifecycle.enabled = false;
    rig.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(paused),
            ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("pause");
    rig.now += 1_000;
    rig.host.step(rig.now);
    assert_eq!(
        rig.host
            .kernel()
            .state(handle)
            .expect("state")
            .status()
            .as_str(),
        "paused"
    );
    let requests = rig.transport.requests().len();
    assert_eq!(
        rig.host.deliver(Event::External, rig.now),
        0,
        "a paused Trigger starts no round"
    );
    assert_eq!(rig.transport.requests().len(), requests);
    // Resume and let the program guard deny the next action, then allow one.
    let current = rig.host.kernel().config(handle).expect("config").clone();
    let mut resumed = (*current).clone();
    resumed.lifecycle.enabled = true;
    rig.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(resumed),
            ConfigVersion::new(3).unwrap(),
            rig.now,
        )
        .expect("resume");
    rig.now += 1_000;
    rig.host.step(rig.now);
    flag.store(false, SeqCst);
    rig.fire_and_settle();
    rig.check_denied(1, "target state changed while the action waited");
    flag.store(true, SeqCst);
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        2,
        "after resume the guard is still installed and can allow"
    );
    assert_eq!(rig.host.kernel().guard_bindings(handle).len(), 1);
}

#[test]
fn revoked_action_right_cannot_be_bypassed_by_an_allow_guard() {
    let state = GuardPrograms::new();
    let script = vec![
        call("a1", "tg", r#"{"cmd":"revoke T1 hid"}"#),
        call("a2", "click", r#"{"x":10,"y":20,"after":[1]}"#),
        completed(),
    ];
    let mut rig = Rig::new(vec![script], programs(&state));
    let mut config = model_config();
    config.validity.guards = vec![program_guard("click", "P17.allow")];
    let handle = rig.register(config);
    rig.host
        .harness_mut()
        .allow(handle, handle, "hid")
        .expect("the root grants the capability the Trigger revokes on its own stream");
    rig.fire_and_settle();
    let reasons = rig.check_denied(0, "permission was withdrawn");
    assert!(
        rig.events(&EventKind::EffectQueued).len() >= 1,
        "the click was queued: {reasons:?}"
    );
    assert!(!rig.host.kernel().permits(handle, Rights::HID));
    assert_eq!(
        rig.host.kernel().guard_bindings(handle).len(),
        1,
        "the declaration remains, the right does not"
    );
}

fn grant_to_self(rig: &mut Rig, handle: Handle, right: &str) {
    rig.host
        .harness_mut()
        .allow(handle, handle, right)
        .unwrap_or_else(|error| panic!("the root grants `{right}` to its Trigger: {error:?}"));
}

fn llm_targeted(rig: &Rig, handle: Handle) -> bool {
    rig.host
        .kernel()
        .config(handle)
        .is_some_and(|config| config.target.kind == TargetKind::Llm)
}

#[test]
fn tg_copy_installs_the_inherited_declared_guard_on_the_child() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(vec![tg_steps("copy T1"), click_script()], programs(&state));
    let mut config = model_config();
    config.lifecycle.renew_mode = RenewMode::Once;
    config.limits.max_fires = Some(1);
    config.validity.guards = vec![program_guard("click", "P17.flag")];
    let source = rig.register(config);
    for right in ["read", "new", "copy"] {
        grant_to_self(&mut rig, source, right);
    }
    let before: Vec<Handle> = rig
        .host
        .live_handles()
        .into_iter()
        .filter(|handle| llm_targeted(&rig, *handle))
        .collect();
    rig.fire_and_settle();
    assert!(
        refused_intents(&rig).is_empty(),
        "{:?}",
        refused_intents(&rig)
    );
    let live = rig.host.live_handles();
    let created: Vec<Handle> = live
        .iter()
        .copied()
        .filter(|handle| !before.contains(handle) && llm_targeted(&rig, *handle))
        .collect();
    assert_eq!(
        created.len(),
        1,
        "copy T1 produced exactly one newly live LLM generation: before={before:?}, live={live:?}, created={created:?}"
    );
    let child = created[0];
    assert_ne!(child, source);
    assert_eq!(rig.host.kernel().guard_bindings(child).len(), 1);
    assert!(
        rig.host.kernel().declared_guards_current(child),
        "the copied Trigger has the guard installed by the Host"
    );
    assert_eq!(
        rig.acts().len(),
        0,
        "the copy round itself performs no click"
    );
    // A tg-created child starts with base capabilities only (copy clears old
    // authorization), so its click cannot acquire HID. Its inherited guard is
    // still installed and current for the generation, ready for any action
    // right the host grants later.
    assert!(!rig.host.kernel().permits(child, Rights::HID));
    let before = rig.transport.requests().len();
    assert!(rig.host.deliver(Event::External, rig.now) >= 1);
    assert!(rig.drive_until(|rig| rig.transport.requests().len() > before));
    rig.check_denied(0, "permission was withdrawn");
}

#[test]
fn tg_reincarnate_installs_the_inherited_guard_on_the_new_generation() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(
        vec![
            tg_steps(r#"reincarnate T1 {"limits":{"max_fires":10}}"#),
            click_script(),
        ],
        programs(&state),
    );
    let mut config = model_config();
    config.limits.max_fires = Some(1);
    config.validity.guards = vec![program_guard("click", "P17.flag")];
    let old = rig.register(config);
    for right in ["reincarnate", "write:limits"] {
        grant_to_self(&mut rig, old, right);
    }
    rig.fire_and_settle();
    assert!(
        refused_intents(&rig).is_empty(),
        "{:?}",
        refused_intents(&rig)
    );
    let live = rig.host.live_handles();
    let successors: Vec<Handle> = live
        .iter()
        .copied()
        .filter(|handle| {
            handle.slot() == old.slot() && *handle != old && llm_targeted(&rig, *handle)
        })
        .collect();
    assert_eq!(
        successors.len(),
        1,
        "reincarnate produced exactly one live LLM generation in slot {}: old={old:?}, live={live:?}, successors={successors:?}",
        old.slot()
    );
    let new = successors[0];
    assert_ne!(new, old);
    assert_eq!(rig.host.kernel().guard_bindings(new).len(), 1);
    assert!(
        rig.host.kernel().declared_guards_current(new),
        "the reincarnated instance starts with its guard installed by the Host"
    );
    assert_eq!(rig.acts().len(), 0);
    assert!(!rig.host.kernel().permits(new, Rights::HID));
    let before = rig.transport.requests().len();
    assert!(rig.host.deliver(Event::External, rig.now) >= 1);
    assert!(rig.drive_until(|rig| rig.transport.requests().len() > before));
    rig.check_denied(0, "permission was withdrawn");
}

fn seed_candidates(rig: &mut Rig, generation: u64, epoch: u64, x: i32, y: i32, captured_us: u64) {
    let items = vec![Candidate {
        object_id: 1,
        kind: "button".to_owned(),
        label: "Go".to_owned(),
        x,
        y,
        w: 40,
        h: 20,
        selected: false,
        generation,
    }];
    rig.host.tools_mut().set_candidates(
        &items,
        hyperreactor_kernel::targets::Scene {
            namespace: 0,
            epoch,
        },
        captured_us,
        1.0,
    );
}

fn setup_track(rig: &mut Rig) -> Tracker {
    let track_handle = rig.host.tool_handle("track").expect("the track Trigger");
    let bounds = Roi::new(0, 0, 64, 48).unwrap();
    let pool = rig.host.tools_mut().view(bounds).expect("the view pool");
    let mut pixels = vec![0u8; 64 * 48 * 4];
    for y in 8..16 {
        for x in 8..16 {
            let at = (y * 64 + x) * 4;
            pixels[at] = 255;
            pixels[at + 1] = 0;
            pixels[at + 2] = 0;
            pixels[at + 3] = 255;
        }
    }
    {
        let mut guard = pool.lock().unwrap();
        guard
            .try_publish(rig.now, |dst| {
                dst.copy_from_slice(&pixels);
                Ok(())
            })
            .unwrap();
    }
    let frame = pool.lock().unwrap().latest().unwrap();
    let icon = Arc::new(
        Icon::bgra(
            8,
            8,
            {
                let mut p = vec![0u8; 8 * 8 * 4];
                for px in p.as_chunks_mut::<4>().0 {
                    px.copy_from_slice(&[255, 0, 0, 255]);
                }
                p
            },
            8,
        )
        .unwrap(),
    );
    let tracker = Tracker::start(
        track_handle,
        icon,
        bounds,
        &frame,
        (12, 12),
        TrackPolicy {
            speed_px_s: 1_000,
            max_gap_us: 1_000_000,
            max_age_us: 1_000_000,
            max_error_px: 2,
        },
        Method::LastPosition,
        None,
    )
    .unwrap();
    rig.host
        .tools_mut()
        .bind_track("object:1:last_position", tracker.reference());
    tracker
}

fn tool_script(mode: &str) -> Vec<Step> {
    match mode {
        "direct" => click_script(),
        "any" => vec![call("c1", "any", r#"{"ids":[1],"count":1}"#), completed()],
        "track" => vec![call("c1", "track", r#"{"id":1}"#), completed()],
        other => panic!("unknown action mode {other}"),
    }
}

fn prepare_tool_observation(rig: &mut Rig, mode: &str) -> Option<Tracker> {
    match mode {
        "any" => {
            let captured_us = rig.now;
            seed_candidates(rig, 1, 1, 100, 100, captured_us);
            None
        }
        "track" => Some(setup_track(rig)),
        _ => None,
    }
}

#[test]
fn selector_receipts_report_device_rejection_in_the_next_request() {
    for mode in ["any", "track"] {
        check_selector_receipt(mode, "rejected");
    }
}

#[test]
fn selector_receipts_distinguish_uncertain_effects_without_replay() {
    for mode in ["any", "track"] {
        check_selector_receipt(mode, "uncertain");
    }
}

#[test]
fn selector_receipts_keep_the_success_payload_and_release_dependents() {
    for mode in ["any", "track"] {
        check_selector_receipt(mode, "applied");
    }
}

#[test]
fn selector_receipts_hide_device_state_after_signal_revocation_or_before_dispatch() {
    for mode in ["any", "track"] {
        check_selector_receipt(mode, "revoked");
        check_selector_receipt(mode, "guard");
    }
}

fn check_selector_receipt(mode: &str, expected: &str) {
    use hyperreactor_kernel::host::testing::ActScript;
    let mut script = tool_script(mode);
    script.insert(1, call("follow", "click", r#"{"x":17,"y":23,"after":[1]}"#));
    let state = GuardPrograms::new();
    let mut rig = Rig::new(vec![script, vec![completed()]], programs(&state));
    let _tracker = prepare_tool_observation(&mut rig, mode);
    let mut config = model_config();
    if expected == "guard" {
        config.validity.guards = vec![program_guard("click", "P17.deny")];
    }
    config.schedule.max_inflight = Some(1);
    config.context.follow = true;
    let caller = rig.register(config);
    rig.device.script([match expected {
        "applied" => ActScript::applied(),
        "rejected" => ActScript::rejected("private device detail"),
        "uncertain" | "revoked" | "guard" => ActScript::uncertain("private device detail"),
        _ => unreachable!(),
    }]);
    if expected == "revoked" {
        rig.device.hold_acts(true);
        assert!(rig.host.deliver(Event::External, rig.now) >= 1);
        assert!(rig.until(|r| r.acts().len() == 1));
        assert!(
            rig.host
                .kernel_mut()
                .revoke(None, caller, Rights::SIGNAL, |_, _, _| true)
        );
        rig.device.start_acts();
        assert!(rig.drive_until(|_| true));
        assert_eq!(rig.events(&EventKind::EffectUncertain).len(), 1);
    } else {
        rig.fire_and_settle();
    }
    rig.fire_and_settle();
    let applied = expected == "applied";
    assert_eq!(
        rig.acts().len(),
        if applied {
            2
        } else if expected == "guard" {
            0
        } else {
            1
        },
        "{mode} {expected}"
    );
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2);
    let input = &requests[1].input;
    let receipt = |id: &str| {
        let items: Vec<_> = input.iter().filter(|item| item["call_id"] == id).collect();
        assert_eq!(items.len(), 2, "{mode} {expected} {id}: {items:?}");
        assert_eq!(items[0]["type"], "function_call");
        assert_eq!(items[1]["type"], "function_call_output");
        serde_json::from_str::<serde_json::Value>(items[1]["output"].as_str().unwrap()).unwrap()
    };
    let result = receipt("c1");
    let follow = receipt("follow");
    let committed = rig.events(&EventKind::RoundCommitted);
    let first = committed
        .iter()
        .find(|e| e.trigger == Some(caller))
        .unwrap();
    assert_eq!(first.data["effect_ledger"]["queued"], u64::from(applied));
    if applied {
        assert_eq!(follow["status"], "applied");
        assert!(result.get("error").is_none());
        if mode == "any" {
            assert_eq!(result["count"], 1);
        } else {
            assert!(result["track"].is_string());
        }
    } else {
        assert!(follow["error"].is_string(), "{mode} {follow}");
        if matches!(expected, "revoked" | "guard") {
            assert!(result.get("status").is_none(), "{mode} {result}");
        } else {
            assert_eq!(result["status"], expected, "{mode} {result}");
        }
        assert!(result["error"].is_string(), "{mode} {result}");
        assert!(
            !serde_json::to_string(input)
                .unwrap()
                .contains("private device detail")
        );
    }
}

#[test]
fn declared_caller_guards_cover_direct_any_and_track_allow_deny_and_absent() {
    for mode in ["direct", "any", "track"] {
        for (reference, expect_act, needle) in [
            ("P17.allow", true, None),
            ("P17.deny", false, Some("target is no longer blue")),
            (
                "P999.absent",
                false,
                Some("guard program P999 (revision 999) is not installed in this host"),
            ),
        ] {
            let state = GuardPrograms::new();
            let mut rig = Rig::new(vec![tool_script(mode)], programs(&state));
            let _tracker = prepare_tool_observation(&mut rig, mode);
            let mut config = model_config();
            config.validity.guards = vec![program_guard("click", reference)];
            rig.register(config);
            rig.fire_and_settle();
            assert!(
                rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
                "{mode} {reference}: the delegated action and its round settle"
            );
            if expect_act {
                let acts = rig.acts();
                assert_eq!(
                    acts.len(),
                    1,
                    "{mode} {reference}: allow guard reaches the device once"
                );
                assert_eq!(acts[0].op, ActOp::Click);
                if mode == "any" {
                    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((120.0, 110.0)));
                }
                assert!(
                    rig.reasons().is_empty(),
                    "{mode} {reference}: {:?}",
                    rig.reasons()
                );
                assert_eq!(rig.events(&EventKind::EffectApplied).len(), 1);
            } else {
                let observed = rig.reasons();
                assert!(
                    !observed.is_empty(),
                    "{mode} {reference}: no effect.rejected; events={:?} acts={:?}",
                    rig.host
                        .bus()
                        .snapshot(0)
                        .iter()
                        .map(|e| (e.kind.as_str(), e.data.clone()))
                        .collect::<Vec<_>>(),
                    rig.acts()
                );
                let reasons = rig.check_denied(0, needle.expect("negative reason"));
                assert!(
                    reasons.iter().any(|reason| reason.contains(reference)),
                    "{mode} {reference}: refusal names the declared guard: {reasons:?}"
                );
                if mode == "direct" {
                    assert_eq!(rig.events(&EventKind::EffectQueued).len(), 1);
                } else {
                    // HostResult::Stream tool actions expose their launch via
                    // program.started; the terminal rejection is effect.rejected.
                    assert_eq!(rig.events(&EventKind::ProgramStarted).len(), 1);
                    assert!(rig.events(&EventKind::ProgramFinished).len() == 1);
                }
                assert_eq!(rig.events(&EventKind::EffectApplied).len(), 0);
            }
        }
    }
}

#[test]
fn delegated_any_and_track_guards_recheck_after_resource_wait_on_state_and_revocation() {
    for mode in ["any", "track"] {
        for transition in ["state", "revoke"] {
            let state = GuardPrograms::new();
            let flag = Arc::clone(&state.allow_flag);
            // Round 1 is a direct click that acquires and holds HID on the
            // device. Round 2 delegates to any/track and waits for that HID.
            let mut rig = Rig::new(vec![click_script(), tool_script(mode)], programs(&state));
            let _tracker = prepare_tool_observation(&mut rig, mode);
            rig.device.hold_acts(true);
            let mut config = model_config();
            config.validity.guards = vec![program_guard("click", "P17.flag")];
            let caller = rig.register(config);
            assert!(rig.host.deliver(Event::External, rig.now) >= 1);
            assert!(
                rig.until(|r| r.acts().len() == 1 && r.events(&EventKind::EffectQueued).len() >= 1),
                "{mode}/{transition}: first direct click is held while holding HID"
            );
            assert!(rig.host.deliver(Event::External, rig.now) >= 1);
            // HostResult::Stream tool actions do not emit effect.queued; the
            // tool program starting is the observable that the delegated body
            // ran and created its local kernel action while HID is still held.
            let queued = rig.until(|r| {
                r.transport.requests().len() >= 2
                    && r.events(&EventKind::ProgramStarted).len() >= 1
                    && r.events(&EventKind::ProgramFinished).is_empty()
            });
            assert!(
                queued,
                "{mode}/{transition}: delegated action is waiting behind the held HID; requests={} started={} events={:?}",
                rig.transport.requests().len(),
                rig.events(&EventKind::ProgramStarted).len(),
                rig.host
                    .bus()
                    .snapshot(0)
                    .iter()
                    .map(|e| (e.kind.as_str(), e.data.clone()))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                rig.acts().len(),
                1,
                "{mode}/{transition}: delegated action has not acquired HID yet"
            );
            match transition {
                "state" => flag.store(false, SeqCst),
                "revoke" => assert!(
                    rig.host
                        .kernel_mut()
                        .revoke(None, caller, Rights::HID, |_, _, _| true),
                    "{mode}: the caller's HID right is withdrawn while the delegated action waits"
                ),
                _ => unreachable!(),
            }
            rig.device.start_acts();
            assert!(
                rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
                "{mode}/{transition}: both rounds settle after the held click completes"
            );
            assert_eq!(
                rig.acts().len(),
                1,
                "{mode}/{transition}: final caller guard vetoed the queued delegated click"
            );
            let reasons = rig.reasons();
            let needle = if transition == "state" {
                "target state changed while the action waited"
            } else {
                "delegating caller no longer holds the view and hid rights"
            };
            assert!(
                reasons.iter().any(|reason| reason.contains(needle)),
                "{mode}/{transition}: expected {needle:?}, got {reasons:?}"
            );
            assert!(
                reasons
                    .iter()
                    .any(|reason| reason.contains("program guard `P17.flag`")
                        || transition == "revoke"),
                "{mode}/{transition}: delegated verdict names the caller guard: {reasons:?}"
            );
            assert_eq!(rig.events(&EventKind::EffectRejected).len(), 1);
            assert_eq!(rig.events(&EventKind::EffectApplied).len(), 1);
            let _ = flag.load(SeqCst);
        }
    }
}

#[test]
fn target_visible_checks_both_ends_of_an_object_drag_before_dispatch() {
    for (source_x, drop_x, drop_y, refusal) in [
        (100, 20, 30, None),
        (100, 900, 30, Some("outside the visible viewport")),
        (100, 20, -1, Some("outside the visible viewport")),
        (900, 20, 30, Some("not a visible target")),
    ] {
        let mut rig = Rig::new(vec![], ProgramRegistry::default());
        let now = rig.now;
        seed_candidates(&mut rig, 2, 1, source_x, 100, now);
        let mut config = model_config();
        config.validity.guards = vec![builtin_guard("drag", json!({"target_visible": true}))];
        let caller = rig.register(config);
        let kernel = rig.host.kernel_mut();
        let turn = kernel.trigger(caller, Event::External, now, || true).unwrap();
        let stream = kernel.open_stream(turn, now).unwrap();
        let command = json!({"action": {"drag_object": {
            "object": 1, "to_x": drop_x, "to_y": drop_y
        }}});
        kernel.tool_chunk(stream, 1, command.to_string().as_bytes(), true, now).unwrap();
        assert!(rig.until(|r| !matches!(
            r.host.kernel().status(stream, 1), Some(CallStatus::Waiting | CallStatus::Running)
        )));
        if let Some(reason) = refusal {
            // A later adapter geometry rejection is not a declared guard veto.
            assert_eq!(rig.host.kernel().status(stream, 1), Some(CallStatus::ConditionFailed));
            assert!(rig.host.kernel().guard_refusal(stream, 1)
                .is_some_and(|message| message.contains(reason)), "{:?}", rig.reasons());
            assert!(rig.acts().is_empty());
            assert!(rig.events(&EventKind::EffectDispatched).is_empty());
        } else {
            assert_eq!(rig.host.kernel().status(stream, 1), Some(CallStatus::Success));
            assert!(rig.reasons().is_empty(), "{:?}", rig.reasons());
            let acts = rig.acts();
            assert_eq!(acts.len(), 1);
            assert_eq!(acts[0].object_id, Some(1));
            assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((20.0, 30.0)));
        }
    }
}

#[test]
fn builtin_target_visible_separates_object_generation_from_scene_epoch_and_checks_age() {
    // Positive: object generation 2 in scene epoch 1 is a visible target.
    let state = GuardPrograms::new();
    let mut rig = Rig::new(
        vec![vec![call("c1", "click", r#"{"id":1}"#), completed()]],
        programs(&state),
    );
    let captured_us = rig.now;
    seed_candidates(&mut rig, 2, 1, 100, 100, captured_us);
    let mut config = model_config();
    config.validity.guards = vec![builtin_guard("click", json!({ "target_visible": true }))];
    rig.register(config);
    rig.fire_and_settle();
    assert!(
        rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
        "object guard round settles"
    );
    let acts = rig.acts();
    assert_eq!(
        acts.len(),
        1,
        "object generation 2 is independent of scene epoch 1: reasons={:?}",
        rig.reasons()
    );
    assert_eq!(acts[0].object_id, Some(1));
    assert!(rig.reasons().is_empty());

    // Negative matrix: old snapshot, future snapshot, wrong scene epoch, and
    // object no longer present / outside the visible viewport each fail closed.
    let cases: [(&str, u64, i32, i32, u64, &str); 4] = [
        (
            "old",
            1,
            100,
            100,
            NOW.saturating_sub(2_000_001),
            "too old to prove object 1 visible",
        ),
        (
            "future",
            1,
            100,
            100,
            NOW.saturating_add(10_000_000),
            "is in the future of host time",
        ),
        (
            "wrong-scene-epoch",
            2,
            100,
            100,
            NOW,
            "belongs to scene epoch 2",
        ),
        (
            "outside",
            1,
            900,
            100,
            NOW,
            "is not a visible target in the current candidate snapshot",
        ),
    ];
    for (label, epoch, x, y, captured_us, needle) in cases {
        let state = GuardPrograms::new();
        let mut rig = Rig::new(
            vec![vec![call("c1", "click", r#"{"id":1}"#), completed()]],
            programs(&state),
        );
        seed_candidates(&mut rig, 2, epoch, x, y, captured_us);
        let mut config = model_config();
        config.validity.guards = vec![builtin_guard("click", json!({ "target_visible": true }))];
        rig.register(config);
        rig.fire_and_settle();
        assert!(
            rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
            "{label}: guarded round settles"
        );
        rig.check_denied(0, needle);
    }
}

#[test]
fn tool_trigger_guards_and_delegating_caller_guards_are_both_mandatory() {
    for mode in ["any", "track"] {
        for (tool_reference, caller_reference, expect_act, needle) in [
            ("P17.allow", "P17.allow", true, None),
            (
                "P17.deny",
                "P17.allow",
                false,
                Some("target is no longer blue"),
            ),
            (
                "P17.allow",
                "P17.deny",
                false,
                Some("target is no longer blue"),
            ),
        ] {
            let state = GuardPrograms::new();
            let mut rig = Rig::new(vec![tool_script(mode)], programs(&state));
            let _tracker = prepare_tool_observation(&mut rig, mode);
            // The host's tool Trigger normally has no declarations; install a
            // real declared guard on it too so the source and the delegating
            // caller both have mandatory final checks on the same action.
            let tool = rig
                .host
                .tool_handle(mode)
                .expect("the internal tool Trigger");
            let mut tool_config = (**rig
                .host
                .kernel()
                .config(tool)
                .expect("available tool config"))
            .clone();
            tool_config.validity.guards = vec![program_guard("click", tool_reference)];
            rig.host
                .kernel_mut()
                .replace_config(
                    tool,
                    Arc::new(tool_config),
                    ConfigVersion::new(2).unwrap(),
                    rig.now,
                )
                .expect("tool Trigger guard declaration accepted");
            let mut caller_config = model_config();
            caller_config.validity.guards = vec![program_guard("click", caller_reference)];
            rig.register(caller_config);
            rig.fire_and_settle();
            assert!(
                rig.drive_until(|r| r.host.rounds().is_empty() && r.host.llm_rounds().is_empty()),
                "{mode} tool={tool_reference} caller={caller_reference}: rounds settle"
            );
            if expect_act {
                assert_eq!(
                    rig.acts().len(),
                    1,
                    "{mode}: both mandatory guards allowed one click"
                );
                assert!(rig.reasons().is_empty());
                assert_eq!(rig.events(&EventKind::EffectApplied).len(), 1);
            } else {
                let reasons = rig.check_denied(0, needle.expect("negative reason"));
                assert!(
                    reasons
                        .iter()
                        .any(|reason| reason.contains("program guard `P17.deny`")),
                    "{mode} tool={tool_reference} caller={caller_reference}: {reasons:?}"
                );
                assert_eq!(rig.events(&EventKind::EffectApplied).len(), 0);
            }
        }
    }
}

#[test]
fn both_builtin_conditions_in_one_guard_must_both_hold() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(
        vec![click_script(), click_at(900, 20), click_script()],
        programs(&state),
    );
    let mut config = model_config();
    config.validity.guards = vec![builtin_guard(
        "click",
        json!({ "foreground_window": "unchanged", "target_visible": true }),
    )];
    rig.register(config);
    rig.fire_and_settle();
    assert_eq!(rig.acts().len(), 1, "both builtin conditions hold");

    // The foreground window is unchanged, but the target is offscreen.
    rig.fire_and_settle();
    rig.check_denied(1, "outside the visible viewport");

    // The target is visible again, but the foreground window moved epochs.
    rig.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({ "foreground": true, "visible": true }),
    }));
    assert!(rig.until(|rig| rig.host.scene().epoch == 2));
    rig.fire_and_settle();
    rig.check_denied(1, "foreground window changed");
}

#[test]
fn unrelated_hot_edits_keep_the_foreground_baseline_and_guard_changes_rebuild_it() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(
        vec![click_script(), click_script(), click_script()],
        programs(&state),
    );
    let mut config = model_config();
    config.validity.guards = vec![builtin_guard(
        "click",
        json!({ "foreground_window": "unchanged" }),
    )];
    let handle = rig.register(config);
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "the initial window matches the baseline"
    );

    rig.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({ "foreground": true, "visible": true }),
    }));
    assert!(rig.until(|rig| rig.host.scene().epoch == 2));

    // An unrelated hot edit leaves the declared guard list equal, so the
    // baseline stays on the original window and the moved epoch is refused.
    let current = rig.host.kernel().config(handle).expect("config").clone();
    let mut hot = (*current).clone();
    hot.limits.max_fires = Some(120);
    rig.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(hot),
            ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("hot edit");
    rig.now += 1_000;
    rig.host.step(rig.now);
    rig.fire_and_settle();
    rig.check_denied(1, "foreground window changed");

    // Changing the declaration itself rebuilds the baseline on the current
    // window, so the same action is allowed again.
    let current = rig.host.kernel().config(handle).expect("config").clone();
    let mut changed = (*current).clone();
    changed.validity.guards = vec![builtin_guard(
        "*",
        json!({ "foreground_window": "unchanged" }),
    )];
    rig.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(changed),
            ConfigVersion::new(3).unwrap(),
            rig.now,
        )
        .expect("guard declaration change");
    rig.now += 1_000;
    rig.host.step(rig.now);
    rig.fire_and_settle();
    assert_eq!(rig.acts().len(), 2, "the rebuilt baseline allows the click");
}

#[test]
fn pause_and_resume_keep_the_foreground_baseline_across_a_window_change() {
    let state = GuardPrograms::new();
    let mut rig = Rig::new(vec![click_script(), click_script()], programs(&state));
    let mut config = model_config();
    config.validity.guards = vec![builtin_guard(
        "click",
        json!({ "foreground_window": "unchanged" }),
    )];
    let handle = rig.register(config);
    rig.fire_and_settle();
    assert_eq!(
        rig.acts().len(),
        1,
        "the initial window matches the baseline"
    );

    let current = rig.host.kernel().config(handle).expect("config").clone();
    let mut paused = (*current).clone();
    paused.lifecycle.enabled = false;
    rig.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(paused),
            ConfigVersion::new(2).unwrap(),
            rig.now,
        )
        .expect("pause");
    rig.now += 1_000;
    rig.host.step(rig.now);
    assert_eq!(
        rig.host
            .kernel()
            .state(handle)
            .expect("state")
            .status()
            .as_str(),
        "paused"
    );

    rig.device.push(DeviceMessage::Event(AdapterEvent {
        kind: AdapterEventKind::Scene,
        epoch: Some(2),
        revision: Some(2),
        data: json!({ "foreground": true, "visible": true }),
    }));
    assert!(rig.until(|rig| rig.host.scene().epoch == 2));

    let current = rig.host.kernel().config(handle).expect("config").clone();
    let mut resumed = (*current).clone();
    resumed.lifecycle.enabled = true;
    rig.host
        .kernel_mut()
        .replace_config(
            handle,
            Arc::new(resumed),
            ConfigVersion::new(3).unwrap(),
            rig.now,
        )
        .expect("resume");
    rig.now += 1_000;
    rig.host.step(rig.now);
    rig.fire_and_settle();
    rig.check_denied(1, "foreground window changed");
}
