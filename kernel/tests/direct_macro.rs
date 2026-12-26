//! Direct macro Trigger targets: formal host-config registration and scheduling.
//!
//! A Trigger whose `target.kind` is `macro` names a published macro by its
//! canonical decimal id and optional pinned version. When the scheduler emits
//! its round, the host invokes that macro through the same MacroRunner, grant
//! store, approval gate, budgets and step host that a model `macro` intent uses.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    adapter::ActOp,
    contract::{
        Status, TriggerConfig,
        config::{ProgramRef, RenewMode, SignalSpec, SourceKind, TargetKind},
        perm::Level,
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::{HostConfig, Resolved},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{ActScript, RecordingDevice, RecordingOutput, scene},
    },
    macros::{CancelReason, InvocationId, MacroDef, Outcome as MacroOutcome, Principal},
    obs::{EventKind, ObsEvent},
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    security::{Mode as SecurityMode, Policy as SecurityPolicy, Rule},
    transport::{ModelRequest, TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::{Event, Target},
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NOW: u64 = 1_000_000;
const MS: u64 = 1_000;
const LATE: u64 = 60_000_000_000;

fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, SecurityMode::Off);
    }
    policy
}

fn answer(call_id: &str, name: &str, arguments: &str) -> Step {
    Step::Event(TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    })
}

fn done() -> Step {
    Step::Event(TransportEvent::Completed { usage: None })
}

fn text_delta(text: &str) -> Step {
    Step::Event(TransportEvent::TextDelta(text.to_owned()))
}

fn all_rights() -> Value {
    json!(["fire", "renew", "commit", "inference", "hid", "tts", "hud", "view", "signal", "run", "condition", "frequency", "message", "capture"])
}

fn publisher(slot: u8, ring: &str, channel: &str) -> Value {
    json!({
        "slot": slot,
        "ring": ring,
        "owner": "host",
        "rights": all_rights(),
        "source": {"kind": "external", "external": {"channel": channel}},
        "limits": {"max_fires": 50, "expires_at_us": LATE},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Coordinate and publish the fast macros."}], "tools": {"core": true, "tail": []}},
        "lifecycle": {"renew_mode": "auto"},
    })
}

fn direct_trigger(slot: Option<u8>, id: u64, version: Option<u64>, channel: &str, renew_mode: &str, max_fires: u32, rights: Value) -> Value {
    let mut trigger = json!({
        "ring": "reactor",
        "owner": "T1",
        "rights": rights,
        "source": {"kind": "external", "external": {"channel": channel}},
        "limits": {"max_fires": max_fires, "expires_at_us": LATE},
        "target": {"kind": "macro", "macro": {"id": id, "version": version}},
        "lifecycle": {"renew_mode": renew_mode},
    });
    if let Some(slot) = slot {
        trigger["slot"] = json!(slot);
    }
    trigger
}

fn host_config(triggers: Vec<Value>) -> String {
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 16},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": triggers,
    })
    .to_string()
}

fn direct_only(id: u64, version: Option<u64>, renew_mode: &str, max_fires: u32) -> String {
    host_config(vec![direct_trigger(None, id, version, "r2", renew_mode, max_fires, all_rights())])
}

fn direct_only_without_model(id: u64, version: Option<u64>, renew_mode: &str, max_fires: u32) -> String {
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 16},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "triggers": [direct_trigger(None, id, version, "r2", renew_mode, max_fires, all_rights())],
    })
    .to_string()
}

struct Rig {
    host: Host,
    device: Arc<RecordingDevice>,
    transport: ScriptedTransport,
    handles: HashMap<String, Handle>,
    now: u64,
}

impl Rig {
    fn start(config_text: &str, scripts: Vec<Vec<Step>>) -> Self {
        Self::start_with_programs(config_text, scripts, ProgramRegistry::new())
    }

    fn start_without_model(config_text: &str) -> Self {
        Self::build(config_text, Vec::new(), ProgramRegistry::new(), false)
    }

    fn start_with_programs(config_text: &str, scripts: Vec<Vec<Step>>, programs: ProgramRegistry) -> Self {
        Self::build(config_text, scripts, programs, true)
    }

    fn build(config_text: &str, scripts: Vec<Vec<Step>>, programs: ProgramRegistry, with_model: bool) -> Self {
        let (mut config, resolved): (HostConfig, Resolved) = HostConfig::check(config_text, NOW)
            .unwrap_or_else(|errors| panic!("configuration refused: {errors:#?}"));
        config.security.policy = open_policy();
        let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
        let output = Arc::new(RecordingOutput::new());
        let transport = ScriptedTransport::new(scripts);
        let mut deps = HostDeps::new(device.clone());
        deps.output = output;
        deps.model = if with_model { Some(Arc::new(transport.clone())) } else { None };
        deps.programs = programs;
        deps.clock = Arc::new(ManualClock::new(NOW));
        let host = Host::new(config, deps);
        let mut rig = Self {
            host,
            device,
            transport,
            handles: HashMap::new(),
            now: NOW,
        };
        rig.observe();
        for trigger in &resolved.triggers {
            let handle = rig
                .host
                .register(trigger.slot, trigger.ring, trigger.rights, trigger.config.clone(), rig.now)
                .unwrap_or_else(|error| panic!("register {}: {error:?}", trigger.id));
            rig.handles.insert(trigger.id.clone(), handle);
        }
        for trigger in &resolved.triggers {
            for grant in &trigger.grants {
                let holder = *rig
                    .handles
                    .get(&grant.holder)
                    .unwrap_or_else(|| panic!("unknown grant holder {}", grant.holder));
                let target = *rig
                    .handles
                    .get(&grant.target)
                    .unwrap_or_else(|| panic!("unknown grant target {}", grant.target));
                rig.host
                    .allow_root(holder, target, &grant.op)
                    .unwrap_or_else(|error| panic!("grant {} `{}`: {error}", trigger.id, grant.op));
            }
        }
        rig
    }

    fn handle(&self, label: &str) -> Handle {
        *self
            .handles
            .get(label)
            .unwrap_or_else(|| panic!("unknown Trigger {label}"))
    }

    fn step(&mut self) {
        self.host.step(self.now);
        self.now += MS;
    }

    fn until(&mut self, mut done: impl FnMut(&Self) -> bool) -> bool {
        for _ in 0..4_000 {
            self.step();
            if done(self) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        false
    }

    fn observe(&mut self) {
        assert!(self.until(|rig| rig.host.scene().observed), "the host observed the scene");
    }

    fn settle(&mut self) {
        assert!(
            self.until(|rig| rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()),
            "the round did not end: states={:?} events={:?}",
            self.handles.iter().map(|(label, h)| (label, self.host.kernel().state(*h).map(|s| (s.status(), s.inflight(), s.fires())))).collect::<Vec<_>>(),
            self.host
                .bus()
                .snapshot(0)
                .into_iter()
                .map(|e| (e.kind.as_str().to_owned(), e.data))
                .collect::<Vec<_>>()
        );
        // Let the scheduler pick up an immediately startable Grace or retry pass.
        for _ in 0..3 {
            self.step();
            if !self.host.rounds().is_empty() || !self.host.llm_rounds().is_empty() {
                assert!(
                    self.until(|rig| rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()),
                    "a follow-up round did not end"
                );
            }
        }
    }

    fn start_delivery(&mut self, channel: &str) -> usize {
        let started = self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
        self.now += MS;
        started
    }

    fn try_deliver(&mut self, channel: &str) -> usize {
        let started = self.start_delivery(channel);
        if started > 0 {
            self.settle();
        }
        started
    }

    fn wait_for_held_act(&mut self, count: usize) {
        assert!(
            self.until(|rig| rig.device.held() >= count),
            "the scripted device held {count} act(s); events={:?}",
            self.events("macro.finished").len()
        );
    }

    fn wait_for_macro_finished(&mut self, count: usize) {
        assert!(
            self.until(|rig| rig.events("macro.finished").len() >= count),
            "the macro finished event did not arrive: events={:?}",
            self.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
        );
    }

    fn deliver(&mut self, channel: &str) {
        let started = self.try_deliver(channel);
        assert_eq!(started, 1, "delivery on `{channel}` started {started} rounds");
    }

    fn register_manual(&mut self, label: &str, slot: usize, ring: Ring, rights: Rights, config: hyperreactor_kernel::contract::TriggerConfig) {
        let handle = self
            .host
            .register(slot, ring, rights, Arc::new(config), self.now)
            .unwrap_or_else(|error| panic!("manual register {label}: {error:?}"));
        self.handles.insert(label.to_owned(), handle);
    }

    fn events(&self, name: &str) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::Other(name.to_owned()))
            .collect()
    }

    fn events_of(&self, kind: EventKind) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn acts(&self) -> Vec<hyperreactor_kernel::adapter::ActRequest> {
        self.device.acts()
    }
}

fn macro_def(
    id: &str,
    version: u32,
    params: Value,
    returns: &str,
    steps: Value,
    rights: Value,
    effects: Value,
) -> Value {
    json!({
        "id": id,
        "version": version,
        "name": id,
        "description": "direct macro test",
        "owner": "T1",
        "ring": "supervisor",
        "params": params,
        "returns": returns,
        "steps": steps,
        "effects": effects,
        "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
        "budget": {"max_model_rounds": 2, "max_program_calls": 2, "max_effects": 2, "max_wall_ms": 5000, "max_steps": 8},
        "lifetime": {},
        "required_rights": rights,
    })
}

fn click_effects() -> Value {
    json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false})
}

fn click_def(id: &str, version: u32, x: i64, y: i64) -> Value {
    macro_def(
        id,
        version,
        json!([]),
        "bool",
        json!([
            {"id": "c", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": x, "y": y}, "resources": ["hid"], "high_risk": false}},
            {"id": "done", "after": ["c"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        click_effects(),
    )
}

fn parameter_click_def(id: &str, version: u32, required: bool) -> Value {
    let params = if required {
        json!([
            {"name": "x", "ty": "int", "required": true},
            {"name": "y", "ty": "int", "required": true}
        ])
    } else {
        json!([
            {"name": "x", "ty": "int", "required": false, "default": 33},
            {"name": "y", "ty": "int", "required": false, "default": 44}
        ])
    };
    macro_def(
        id,
        version,
        params,
        "bool",
        json!([
            {"id": "c", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": {"$param": "x"}, "y": {"$param": "y"}}, "resources": ["hid"], "high_risk": false}},
            {"id": "done", "after": ["c"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        click_effects(),
    )
}

fn publish(rig: &mut Rig, def: &Value, grants: &[Handle]) {
    let id = def["id"].as_str().unwrap().to_owned();
    let version = def["version"].as_u64().unwrap() as u32;
    let parsed: MacroDef = serde_json::from_value(def.clone()).expect("a valid MacroDef fixture");
    rig.host
        .macro_runner_mut()
        .publish_approved(parsed, rig.now)
        .unwrap_or_else(|error| panic!("publish {id} v{version}: {error}"));
    for holder in grants {
        rig.host
            .macro_runner_mut()
            .grant(None, Principal::Trigger(*holder), &id, version, Level::Use, rig.now)
            .unwrap_or_else(|error| panic!("grant {id} v{version}: {error}"));
    }
}

fn define_args(def: Value, bind: Option<(&str, &str)>, grants: &[&str]) -> String {
    let mut request = serde_json::Map::new();
    request.insert("macro".into(), def);
    if let Some((target, code)) = bind {
        request.insert("bind".into(), json!({"target": target, "code": code}));
    }
    if !grants.is_empty() {
        request.insert("grant".into(), json!(grants));
    }
    Value::Object(request).to_string()
}

#[test]
fn ring1_publishes_and_grants_then_direct_macro_round_clicks_without_a_model_round() {
    let define = define_args(click_def("7", 1, 30, 40), None, &["T2"]);
    let scripts = vec![vec![answer("d1", "define", &define), done()]];
    let mut rig = Rig::start(
        &host_config(vec![
            publisher(0, "supervisor", "r1"),
            direct_trigger(Some(1), 7, None, "r2", "once", 1, all_rights()),
        ]),
        scripts,
    );
    let t2 = rig.handle("T2");
    rig.deliver("r1");
    let published = rig.events("macro.published");
    assert_eq!(published.len(), 1, "Ring 1 published: {:?}", rig.events("intent.refused"));
    assert_eq!(published[0].data["id"], "7");
    assert_eq!(published[0].data["version"], 1);
    assert_eq!(published[0].data["grants"], json!(["T2"]));
    assert!(
        rig.host
            .macro_runner()
            .grants()
            .list(Principal::Trigger(t2), "7", 1)
            .iter()
            .any(|grant| grant.level == Level::Use),
        "T2 holds the version-pinned use grant"
    );
    assert_eq!(rig.transport.requests().len(), 1, "only Ring 1 asked a model");
    assert!(rig.acts().is_empty());

    rig.deliver("r2");
    let requests: Vec<ModelRequest> = rig.transport.requests();
    assert_eq!(requests.len(), 1, "the direct macro target created no model round: {}", requests.len());
    assert_eq!(rig.host.macro_model_requests(), 0);
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the direct macro clicked once; events={:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)));
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "{:?}", rig.events("macro.refused"));
    assert_eq!(finished[0].data["kind"], "returned");
    assert_eq!(finished[0].data["value"], true);
    assert_eq!(finished[0].data["id"], "7");
    assert_eq!(finished[0].data["version"], 1);
    assert_eq!(finished[0].data["direct"], true);
    assert_eq!(finished[0].data["counters"]["effects"], 1);
    assert_eq!(finished[0].data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "direct macro emits its own authoritative effect totals");
    let result = rig.host.last_macro_result(t2).expect("last_macro_result recorded");
    assert_eq!(result["kind"], "returned");
    assert_eq!(result["value"], true);
    assert_eq!(result["version"], 1);
    let started = rig.events_of(EventKind::RoundStarted);
    let direct_round = started
        .iter()
        .find(|event| event.trigger == Some(t2))
        .expect("the direct macro round started");
    assert_eq!(direct_round.data["target"], "macro");
    assert_eq!(
        rig.events_of(EventKind::RoundFinished)
            .iter()
            .filter(|event| event.trigger == Some(t2))
            .count(),
        1,
        "the direct macro round reported its own finish"
    );
    assert_eq!(rig.host.kernel().state(t2).unwrap().status(), Status::Exhausted);
    assert!(rig.events("macro.refused").is_empty());
}

#[test]
fn direct_macro_latest_follows_unretired_versions_and_never_falls_back_from_a_pinned_or_revoked_one() {
    let mut rig = Rig::start(&direct_only(7, None, "auto", 20), vec![]);
    let t1 = rig.handle("T1");
    publish(&mut rig, &click_def("7", 1, 11, 12), &[t1]);
    publish(&mut rig, &click_def("7", 2, 21, 22), &[t1]);
    // Latest unretired while no version was retired yet.
    rig.deliver("r2");
    assert_eq!(rig.acts().last().unwrap().at.map(|p| (p.x, p.y)), Some((21.0, 22.0)));
    assert_eq!(rig.events("macro.finished").last().unwrap().data["version"], 2);
    // Revoking only the latest version's use grant refuses that version: the still-granted older version is not used as a fallback.
    let grant_v2 = rig.host.macro_runner().grants().list(Principal::Trigger(t1), "7", 2)[0].id;
    rig.host.macro_runner_mut().revoke(None, grant_v2).unwrap();
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1, "latest v2 with a revoked grant is refused, not replaced by v1");
    let refused = rig.events("macro.refused");
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].data["version"], 2);
    assert_eq!(refused[0].data["kind"], "refused");
    assert!(refused[0].data["reason"].as_str().unwrap().contains("no live use grant on macro 7 v2"));
    assert_eq!(rig.host.last_macro_result(t1).unwrap()["kind"], "refused");
    assert_eq!(rig.events("macro.finished").len(), 1);
    // Retiring the latest falls back to the still-unretired older version.
    rig.host.macro_runner_mut().retire(None, "7", 2, rig.now).unwrap();
    rig.deliver("r2");
    assert_eq!(rig.acts().last().unwrap().at.map(|p| (p.x, p.y)), Some((11.0, 12.0)));
    assert_eq!(rig.events("macro.finished").last().unwrap().data["version"], 1);
    assert_eq!(rig.acts().len(), 2);
    // With every version retired the start is refused explicitly: no click and no silent fallback.
    rig.host.macro_runner_mut().retire(None, "7", 1, rig.now).unwrap();
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 2, "no effect after every version retired");
    let refused = rig.events("macro.refused");
    assert_eq!(refused.len(), 2, "each refused start has an explicit event: {refused:?}");
    assert_eq!(refused[1].data["kind"], "refused");
    assert_eq!(refused[1].data["direct"], true);
    assert!(refused[1].data["reason"].as_str().unwrap().contains("no unretired version"));
    assert_eq!(rig.host.last_macro_result(t1).unwrap()["kind"], "refused");
}

#[test]
fn direct_macro_runs_without_any_model_configuration() {
    let mut rig = Rig::start_without_model(&direct_only_without_model(40, None, "auto", 20));
    assert!(!rig.host.model_configured(), "this formal config has no model at all");
    let h = rig.handle("T1");
    publish(&mut rig, &click_def("40", 1, 14, 15), &[h]);
    rig.deliver("r2");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "{finished:?}");
    assert_eq!(finished[0].data["kind"], "returned");
    assert_eq!(finished[0].data["direct"], true);
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((14.0, 15.0)));
    assert!(rig.transport.requests().is_empty(), "no model round or request was forced");
    assert_eq!(rig.host.llm_rounds().len(), 0);
    assert_eq!(rig.host.model_counters(), (0, 0));
    assert_eq!(rig.host.last_macro_result(h).unwrap()["kind"], "returned");
}

#[test]
fn direct_macro_explicit_version_is_pinned_and_wrong_version_or_retired_does_not_use_latest() {
    let mut rig = Rig::start(&direct_only(8, Some(1), "auto", 20), vec![]);
    let t1 = rig.handle("T1");
    publish(&mut rig, &click_def("8", 1, 1, 2), &[t1]);
    publish(&mut rig, &click_def("8", 2, 3, 4), &[t1]);
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((1.0, 2.0)), "pinned v1, not latest v2");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.last().unwrap().data["version"], 1);
    // Retiring the pinned version must refuse, not silently execute the live v2.
    rig.host.macro_runner_mut().retire(None, "8", 1, rig.now).unwrap();
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1, "no fallback from retired pinned version");
    let refused = rig.events("macro.refused");
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].data["reason"].as_str().unwrap().contains("macro `8` v1 is retired"));
    assert_eq!(refused[0].data["requested_version"], 1);
    assert_eq!(refused[0].data["kind"], "refused");
    assert_eq!(rig.events_of(EventKind::RoundAborted).len(), 1);
    assert_eq!(rig.events("macro.invoked").len(), 1, "no new invocation started after retirement");

    // Explicitly asking for a version that was never published is refused the same way.
    let mut missing = Rig::start(&direct_only(8, Some(3), "auto", 20), vec![]);
    let h = missing.handle("T1");
    publish(&mut missing, &click_def("8", 1, 5, 6), &[h]);
    missing.deliver("r2");
    assert!(missing.acts().is_empty(), "wrong version selected no live version");
    let refused = missing.events("macro.refused");
    assert_eq!(refused.len(), 1);
    let reason = refused[0].data["reason"].as_str().unwrap();
    assert!(reason.contains("unknown macro `8` v3"), "{reason}");
    assert_eq!(refused[0].data["version"], Value::Null);
    assert_eq!(refused[0].data["requested_version"], 3);
    assert!(missing.events("macro.invoked").is_empty());
    assert!(missing.acts().is_empty());
}

#[test]
fn direct_macro_start_refusals_cover_unpublished_missing_use_grant_and_required_parameters() {
    // Unpublished: the registry has no version of id 9.
    let mut unpublished = Rig::start(&direct_only(9, None, "auto", 20), vec![]);
    let h = unpublished.handle("T1");
    unpublished.deliver("r2");
    assert!(unpublished.acts().is_empty());
    let refused = unpublished.events("macro.refused");
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].data["reason"].as_str().unwrap().contains("macro `9` has no published version"));
    assert!(unpublished.events("macro.invoked").is_empty());
    assert_eq!(unpublished.events_of(EventKind::RoundAborted).len(), 1);
    assert_eq!(unpublished.host.last_macro_result(h).unwrap()["kind"], "refused");

    // Published but no use grant to the direct macro Trigger: refused; then granting makes it run.
    let mut ungranted = Rig::start(&direct_only(10, None, "auto", 20), vec![]);
    let g = ungranted.handle("T1");
    publish(&mut ungranted, &click_def("10", 1, 10, 20), &[]);
    ungranted.deliver("r2");
    assert!(ungranted.acts().is_empty());
    let refused = ungranted.events("macro.refused");
    assert_eq!(refused.len(), 1);
    let reason = refused[0].data["reason"].as_str().unwrap();
    assert!(reason.contains("no live use grant on macro 10 v1"), "{reason}");
    assert_eq!(refused[0].data["outcome"], "NotGranted { id: \"10\", version: 1 }");
    assert!(ungranted.events("macro.invoked").is_empty());
    assert!(ungranted.acts().is_empty());
    ungranted.host.macro_runner_mut().grant(None, Principal::Trigger(g), "10", 1, Level::Use, ungranted.now).unwrap();
    ungranted.deliver("r2");
    assert_eq!(ungranted.acts().len(), 1, "a live use grant lets the next round invoke");
    assert_eq!(ungranted.events("macro.finished").len(), 1);

    // A direct target has no argument carrier: a macro with required parameters is refused before any invocation.
    let mut args = Rig::start(&direct_only(11, None, "auto", 20), vec![]);
    let a = args.handle("T1");
    publish(&mut args, &parameter_click_def("11", 1, true), &[a]);
    args.deliver("r2");
    assert!(args.acts().is_empty());
    let refused = args.events("macro.refused");
    assert_eq!(refused.len(), 1);
    let reason = refused[0].data["reason"].as_str().unwrap();
    assert!(reason.contains("bad arguments"), "{reason}");
    assert!(reason.contains("missing required parameter `x`"), "{reason}");
    assert!(args.events("macro.invoked").is_empty(), "no invocation existed");
    assert!(args.events("macro.finished").is_empty());
    // Optional parameters with defaults are valid with the empty argument map.
    let mut defaults = Rig::start(&direct_only(12, None, "auto", 20), vec![]);
    let d = defaults.handle("T1");
    publish(&mut defaults, &parameter_click_def("12", 1, false), &[d]);
    defaults.deliver("r2");
    assert_eq!(defaults.acts().len(), 1);
    assert_eq!(defaults.acts()[0].at.map(|p| (p.x, p.y)), Some((33.0, 44.0)));
}

#[test]
fn direct_macro_rights_need_run_in_config_and_revoking_run_stops_future_rounds() {
    let no_run = host_config(vec![direct_trigger(
        None,
        13,
        None,
        "r2",
        "auto",
        20,
        json!(["fire", "renew", "commit", "hid", "view", "signal"]),
    )]);
    let errors = HostConfig::check(&no_run, NOW).expect_err("a macro target without run is invalid");
    let text = format!("{errors:?}");
    assert!(text.contains("triggers[0].rights"), "{text}");
    assert!(text.contains("run"), "{text}");

    let mut rig = Rig::start(&direct_only(13, None, "auto", 20), vec![]);
    let h = rig.handle("T1");
    publish(&mut rig, &click_def("13", 1, 2, 3), &[h]);
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert!(rig.host.kernel_mut().revoke(None, h, Rights::RUN, |_, _, _| true));
    assert_eq!(rig.try_deliver("r2"), 0, "a Trigger without RUN starts no new direct macro round");
    assert_eq!(rig.acts().len(), 1, "no click after RUN was revoked");
    assert_eq!(rig.events("macro.invoked").len(), 1);
}

#[test]
fn direct_macro_lifecycles_auto_once_and_explicit_grace_stay_on_the_kernel_scheduler() {
    // auto renew: every delivery starts its own invocation until max_fires ends the instance.
    let mut auto = Rig::start(&direct_only(20, None, "auto", 2), vec![]);
    let h = auto.handle("T1");
    publish(&mut auto, &click_def("20", 1, 4, 5), &[h]);
    auto.deliver("r2");
    assert_eq!(auto.events("macro.finished").len(), 1);
    assert_eq!(auto.events("macro.invoked").len(), 1);
    assert_eq!(auto.host.kernel().state(h).unwrap().status(), Status::Running);
    auto.deliver("r2");
    assert_eq!(auto.events("macro.finished").len(), 2);
    assert_eq!(auto.events("macro.invoked").len(), 2);
    assert_eq!(auto.acts().len(), 2);
    assert_eq!(auto.host.kernel().state(h).unwrap().status(), Status::Exhausted);
    assert_eq!(
        auto.events_of(EventKind::RoundStarted).iter().filter(|e| e.trigger == Some(h)).count(),
        2
    );

    // once ends after its first returned round, without a Grace invocation.
    let mut once = Rig::start(&direct_only(21, None, "once", 10), vec![]);
    let h = once.handle("T1");
    publish(&mut once, &click_def("21", 1, 6, 7), &[h]);
    once.deliver("r2");
    assert_eq!(once.events("macro.finished").len(), 1);
    assert_eq!(once.events("macro.invoked").len(), 1);
    assert_eq!(once.acts().len(), 1);
    assert_eq!(once.try_deliver("r2"), 0, "once starts no second or Grace round");
    assert_eq!(once.events("macro.finished").len(), 1);
    assert_eq!(once.acts().len(), 1);

    // explicit renew_mode (the default): a normal completion schedules one Grace round;
    // that direct macro Grace round runs and silently stops the instance.
    let mut grace = Rig::start(&direct_only(22, None, "explicit", 10), vec![]);
    let h = grace.handle("T1");
    publish(&mut grace, &click_def("22", 1, 8, 9), &[h]);
    grace.deliver("r2");
    assert_eq!(grace.events("macro.finished").len(), 2, "normal round plus one Grace reply");
    assert_eq!(grace.events("macro.invoked").len(), 2);
    assert_eq!(grace.acts().len(), 2);
    let finished = grace.events("macro.finished");
    assert!(finished.iter().all(|e| e.data["kind"] == "returned" && e.data["value"] == true));
    assert_ne!(finished[0].data["caller_round"], finished[1].data["caller_round"]);
    assert_ne!(finished[0].data["invocation"], finished[1].data["invocation"]);
    let outcomes: Vec<String> = grace
        .events_of(EventKind::RoundFinished)
        .iter()
        .filter(|e| e.trigger == Some(h))
        .map(|e| e.data["outcome"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(outcomes, vec!["ScheduleGrace".to_owned(), "Stopped".to_owned()]);
    assert_eq!(grace.events("macro.refused").len(), 0);
    assert_eq!(grace.try_deliver("r2"), 0, "the instance stopped after its Grace round");
    assert_eq!(grace.acts().len(), 2);
}

#[test]
fn direct_macro_failure_and_unknown_effect_abort_the_round_once_and_never_replay() {
    // A rejected device effect fails the macro and aborts its direct round; no retry happens.
    let mut rejected = Rig::start(&direct_only(23, None, "auto", 20), vec![]);
    let h = rejected.handle("T1");
    publish(&mut rejected, &click_def("23", 1, 5, 6), &[h]);
    rejected.device.script([ActScript::rejected("the device said no")]);
    rejected.deliver("r2");
    assert_eq!(rejected.acts().len(), 1);
    let finished = rejected.events("macro.finished");
    assert_eq!(finished.len(), 1, "{finished:?}");
    assert_eq!(finished[0].data["kind"], "failed");
    let steps = finished[0].data["steps"].to_string();
    assert!(steps.contains("the device said no"), "the merged host preserves the concrete device rejection reason: {}", finished[0].data);
    assert!(steps.contains("Rejected"), "the rejected receipt stays a rejected step: {}", finished[0].data);
    assert!(!steps.contains("the device ended the effect as Failed"), "the old masked failure text must not replace the concrete rejection: {steps}");
    assert!(finished[0].data.get("uncertain").is_none(), "an ordinary rejection is not an uncertain receipt: {}", finished[0].data);
    assert!(finished[0].data["device_end_us"].is_u64(), "rejected effect terminal time is recorded: {}", finished[0].data);
    assert_eq!(finished[0].data["drained"], true);
    assert_eq!(rejected.host.last_macro_result(h).unwrap()["kind"], "failed");
    let aborted = rejected.events_of(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert!(aborted[0].data["reason"].as_str().unwrap().contains("direct macro failed"));
    rejected.step();
    rejected.step();
    assert_eq!(rejected.acts().len(), 1, "the failed effect is never replayed");
    assert_eq!(rejected.events("macro.invoked").len(), 1);
    assert_eq!(rejected.events("macro.finished").len(), 1);
    assert_eq!(rejected.host.last_macro_result(h).unwrap()["kind"], "failed");
    // A later scheduled delivery is a fresh invocation and can succeed.
    rejected.deliver("r2");
    assert_eq!(rejected.acts().len(), 2);
    assert_eq!(rejected.events("macro.finished").len(), 2);
    assert_eq!(rejected.events("macro.finished")[1].data["kind"], "returned");

    // An uncertain device outcome aborts the direct round, records Unknown and never replays.
    let mut unknown = Rig::start(&direct_only(24, None, "auto", 20), vec![]);
    let h = unknown.handle("T1");
    publish(&mut unknown, &click_def("24", 1, 7, 8), &[h]);
    unknown.device.script([ActScript::uncertain("the device lost the receipt")]);
    unknown.deliver("r2");
    assert_eq!(unknown.acts().len(), 1, "one attempt reached the device");
    let finished = unknown.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "failed", "{}", finished[0].data);
    assert!(!unknown.events_of(EventKind::EffectUncertain).is_empty(), "the uncertain receipt is observable");
    assert!(finished[0].data["steps"].to_string().contains("Failed"), "{}", finished[0].data);
    assert_eq!(finished[0].data["uncertain"], true, "the unknown outcome is marked on the macro result: {}", finished[0].data);
    assert_eq!(unknown.host.last_macro_result(h).unwrap()["uncertain"], true);
    assert_eq!(unknown.host.last_macro_result(h).unwrap()["kind"], "failed");
    let aborted = unknown.events_of(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert!(aborted[0].data["reason"].as_str().unwrap().contains("direct macro failed"));
    unknown.step();
    unknown.step();
    assert_eq!(unknown.acts().len(), 1, "an unknown outcome is not replayed");
    assert_eq!(unknown.events("macro.invoked").len(), 1);
    assert_eq!(unknown.events("macro.finished").len(), 1);
    assert!(unknown.events("macro.refused").is_empty());
}

fn step_programs() -> (ProgramRegistry, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ProgramRegistry::new();
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let scan_log = log.clone();
    let scan = Arc::new(move |ctx: &mut ProgramCtx| {
        scan_log.lock().unwrap().push(format!(
            "program:scan:{}",
            ctx.args().map(|value| value.to_string()).unwrap_or_default()
        ));
        ctx.reply(json!({"program": "scan", "ok": true}));
        Ok(())
    });
    registry.install(ProgramSpec::new(41, limits.clone()).entry(EntrySpec {
        name: "scan".to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(4).unwrap()),
        default: ProgramPolicy::Parallel,
        rights: Rights::ALL,
        body: Body::Thread(scan),
    }));
    let signal_log = log.clone();
    let receive = Arc::new(move |ctx: &mut ProgramCtx| {
        signal_log.lock().unwrap().push(format!(
            "program:signal:{}",
            ctx.args().map(|value| value.to_string()).unwrap_or_default()
        ));
        Ok(())
    });
    registry.install(ProgramSpec::new(42, limits).entry(EntrySpec {
        name: "receive".to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(4).unwrap()),
        default: ProgramPolicy::Parallel,
        rights: Rights::ALL,
        body: Body::Thread(receive),
    }));
    (registry, log)
}

fn steps_macro_def(id: &str, version: u32) -> Value {
    macro_def(
        id,
        version,
        json!([]),
        "text",
        json!([
            {"id": "prog", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "41", "function": "scan", "args": [1, 2]}},
            {"id": "sig", "after": ["prog"], "rights": ["signal"], "body": {"kind": "signal", "route": "T2", "payload": {"go": true}}},
            {"id": "ask", "after": ["sig"], "rights": ["inference"], "output": {"name": "answer", "ty": "text"}, "body": {"kind": "model", "prompt": "answer briefly", "effort": "low", "tools": [], "inputs": []}},
            {"id": "ret", "after": ["ask"], "rights": [], "body": {"kind": "return", "value": {"$step": "ask"}}}
        ]),
        json!(["run", "signal", "inference"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
    )
}

fn high_risk_def(id: &str, version: u32) -> Value {
    macro_def(
        id,
        version,
        json!([]),
        "bool",
        json!([
            {"id": "fill", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": "fill_at", "args": {"x": 10, "y": 20, "text": "typed"}, "resources": ["hid"], "high_risk": true}},
            {"id": "ret", "after": ["fill"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        json!({"actions": ["fill_at"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": true}),
    )
}

#[test]
fn direct_macro_program_signal_and_model_steps_use_the_existing_macro_runner() {
    let (programs, log) = step_programs();
    let scripts = vec![vec![text_delta("macro-thought"), done()]];
    // The caller stays alive after the macro returns so its signal-call grant on
    // the receiver remains live for the adopted child program round.
    let config = host_config(vec![direct_trigger(Some(0), 30, None, "r2", "auto", 20, all_rights())]);
    let mut rig = Rig::start_with_programs(&config, scripts, programs);
    let t2 = rig.handle("T1");
    publish(&mut rig, &steps_macro_def("30", 1), &[t2]);

    // T3 is a signal-subscribed program Trigger; T2 needs a contract signal grant to it.
    let mut t3_config = TriggerConfig::default();
    t3_config.source.kind = SourceKind::Signal;
    t3_config.source.signal = Some(SignalSpec { name: "*".to_owned() });
    t3_config.target.kind = TargetKind::Program;
    t3_config.target.program = Some(ProgramRef { id: 42, version: None, function: "receive".to_owned() });
    t3_config.limits.max_fires = Some(20);
    t3_config.limits.expires_at_us = Some(LATE);
    t3_config.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("T3", 1, Ring::Reactor, Rights::ALL, t3_config);
    let mut t4_config = TriggerConfig::default();
    t4_config.source.kind = SourceKind::Signal;
    t4_config.source.signal = Some(SignalSpec { name: "*".to_owned() });
    t4_config.target.kind = TargetKind::Program;
    t4_config.target.program = Some(ProgramRef { id: 41, version: None, function: "scan".to_owned() });
    t4_config.limits.max_fires = Some(20);
    t4_config.limits.expires_at_us = Some(LATE);
    t4_config.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("T4", 2, Ring::Reactor, Rights::ALL, t4_config);
    let t3 = rig.handle("T3");
    rig.host.allow_root(t2, t3, "signal").expect("T2 may signal T3");
    assert!(rig.host.harness().has(t2, t3, "signal"), "T2 holds the signal grant on T3");
    assert!(rig.host.kernel().permits(t2, Rights::SIGNAL), "T2 holds the SIGNAL bit");

    rig.deliver("r2");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "events={:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    assert_eq!(finished[0].data["kind"], "returned", "{}", finished[0].data);
    assert_eq!(finished[0].data["value"], "macro-thought");
    assert_eq!(finished[0].data["direct"], true);
    assert_eq!(finished[0].data["counters"]["programs"], 1);
    assert_eq!(finished[0].data["counters"]["model_rounds"], 1);
    assert_eq!(finished[0].data["counters"]["steps"], 4);
    let log = log.lock().unwrap().clone();
    assert!(log.iter().any(|line| line.contains("program:scan")), "program step ran: {log:?}");
    assert!(log.iter().any(|line| line.contains("program:signal")), "signal step reached T3: {log:?}");

    assert_eq!(rig.transport.requests().len(), 1, "only the macro-internal model step asked a model");
    assert_eq!(rig.host.macro_model_requests(), 1);
    let requests: Vec<ModelRequest> = rig.transport.requests();
    assert_eq!(requests[0].effort.as_deref(), Some("low"));
    assert!(format!("{:?}", requests[0].input).contains("answer briefly"));
    let model_events = rig.events("macro.model.request");
    assert_eq!(model_events.len(), 1);
    assert_eq!(model_events[0].data["step"], "ask");
    assert!(rig.events("macro.refused").is_empty());
    assert_eq!(rig.host.last_macro_result(t2).unwrap()["value"], "macro-thought");
    assert!(rig.acts().is_empty(), "no direct device effect was declared");
}

#[test]
fn direct_macro_grant_and_run_revocation_cancel_in_flight_and_refuse_later_rounds() {
    // Use-grant revocation while a click waits for its device receipt.
    let mut grant = Rig::start(&direct_only(25, None, "auto", 20), vec![]);
    let h = grant.handle("T1");
    publish(&mut grant, &click_def("25", 1, 9, 10), &[h]);
    grant.device.hold_acts(true);
    grant.device.script([ActScript::uncertain("cancelled grant invocation lost its receipt")]);
    assert_eq!(grant.start_delivery("r2"), 1);
    grant.wait_for_held_act(1);
    assert_eq!(grant.acts().len(), 1);
    assert!(grant.events("macro.finished").is_empty());
    let grant_id = grant.host.macro_runner().grants().list(Principal::Trigger(h), "25", 1)[0].id;
    grant.host.macro_runner_mut().revoke(None, grant_id).unwrap();
    // T8: the runner decides Cancelled while the accepted click is still held
    // at the device; macro.finished must wait for that unique receipt.
    let inv = *grant.host.macro_runner().invocations().last().expect("the in-flight invocation exists");
    wait_for_cancelled_outcome(&mut grant, inv, "GrantRevoked");
    assert!(grant.events("macro.finished").is_empty(), "T8: accepted held device effect keeps macro.finished back until drained");
    assert_eq!(grant.acts().len(), 1);
    assert!(grant.events_of(EventKind::RoundAborted).is_empty(), "the direct round aborts only after the cancelled invocation drains");
    let drained = release_held_unknown_and_wait_drained(&mut grant, 0, 1, 1, "GrantRevoked", h, 1);
    assert_eq!(drained.data["kind"], "cancelled");
    assert_eq!(drained.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":0,"uncertain":1}), "unknown late receipt is counted once in own totals even though invocation stayed cancelled");
    assert_eq!(grant.acts().len(), 1, "the cancelled effect is not replayed");
    // A later delivery is refused explicitly: the revoked grant does not fall back to another version.
    let next = grant.try_deliver("r2");
    assert_eq!(next, 1, "later delivery after grant cancellation started {next}; events={:?} state={:?}", grant.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.trigger.map(|h| h.slot()), e.data)).collect::<Vec<_>>(), grant.host.kernel().state(h).map(|s| (s.status(), s.inflight())));
    assert_eq!(grant.events("macro.finished").len(), 1, "a refused start emits macro.refused/round.aborted, not another macro.finished");
    let refused = grant.events("macro.refused");
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].data["kind"], "refused");
    assert!(refused[0].data["outcome"].as_str().unwrap().contains("NotGranted"));
    assert_eq!(grant.acts().len(), 1);
    assert_eq!(grant.host.last_macro_result(h).unwrap()["kind"], "refused");

    // RUN-bit revocation while a direct macro click waits for its receipt.
    let mut run = Rig::start(&direct_only(26, None, "auto", 20), vec![]);
    let h = run.handle("T1");
    publish(&mut run, &click_def("26", 1, 11, 12), &[h]);
    run.device.hold_acts(true);
    assert_eq!(run.start_delivery("r2"), 1);
    run.wait_for_held_act(1);
    assert!(run.host.kernel_mut().revoke(None, h, Rights::RUN, |_, _, _| true));
    let inv = *run.host.macro_runner().invocations().last().expect("the in-flight invocation exists");
    wait_for_cancelled_outcome(&mut run, inv, "CallerCancelled");
    assert!(run.events("macro.finished").is_empty(), "T8: the accepted held click keeps the cancelled macro draining");
    assert!(run.events_of(EventKind::RoundAborted).is_empty());
    // The synthetic device answers the held RUN-cancelled act with its default applied receipt:
    // a late success is recorded once but must not turn the decided Cancelled into Returned.
    let drained = release_held_applied_and_wait_drained(&mut run, 0, 1, 1, "CallerCancelled", h, 1);
    assert_eq!(drained.data["kind"], "cancelled");
    assert_eq!(drained.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "late applied against RUN cancellation appears once");
    assert!(drained.data["steps"][0]["status"].as_str().unwrap().contains("Done(Object"), "late applied receipt is recorded on the draining step: {}", drained.data);
    assert_eq!(run.acts().len(), 1, "revoking RUN does not replay the in-flight act");
    assert_eq!(run.try_deliver("r2"), 0, "the revoked Trigger no longer starts direct macro rounds");
    assert_eq!(run.acts().len(), 1);
    assert_eq!(run.events("macro.finished").len(), 1);
}

#[test]
fn direct_macro_high_risk_requires_live_approval_and_refuses_or_cancels_after_withdrawal() {
    let define_v1 = define_args(high_risk_def("31", 1), None, &["T2"]);
    let define_v2 = define_args(high_risk_def("31", 2), None, &["T2"]);
    let scripts = vec![
        vec![answer("d1", "define", &define_v1), done()],
        vec![answer("d2", "define", &define_v2), done()],
    ];
    let config = host_config(vec![
        publisher(0, "system", "r0"),
        direct_trigger(Some(1), 31, None, "r2", "auto", 20, all_rights()),
    ]);
    let mut rig = Rig::start(&config, scripts);
    let t1 = rig.handle("T1");
    let t2 = rig.handle("T2");
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), true));
    rig.deliver("r0");
    let published = rig.events("macro.published");
    assert_eq!(published.len(), 1, "Ring 0 approved the high-risk publication; refused={:?}", rig.events("intent.refused"));
    assert_eq!(published[0].data["id"], "31");
    assert_eq!(published[0].data["grants"], json!(["T2"]));
    assert!(rig.host.macro_runner().get("31", 1).is_some());

    // Live approval: the direct target executes the high-risk fill once.
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.acts()[0].op, ActOp::Fill);
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert_eq!(rig.host.last_macro_result(t2).unwrap()["kind"], "returned");

    // Withdraw approval: new direct starts are refused explicitly, never executed.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), false));
    assert!(rig.host.macro_runner().get("31", 1).unwrap().is_approval_revoked());
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1, "revoked approval executes nothing");
    let refused = rig.events("macro.refused");
    assert_eq!(refused.len(), 1);
    let outcome = refused[0].data["outcome"].as_str().unwrap();
    assert!(outcome.contains("ApprovalRevoked"), "{outcome}");
    assert_eq!(refused[0].data["kind"], "refused");
    assert_eq!(rig.host.last_macro_result(t2).unwrap()["kind"], "refused");
    assert_eq!(rig.events("macro.invoked").len(), 1);

    // Re-add the approver and publish fresh v2; withdraw approval while v2 is in flight.
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), true));
    rig.device.hold_acts(true);
    // Fresh v2 is published and granted by the Ring 0 model through the same define path.
    rig.deliver("r0");
    let published = rig.events("macro.published");
    assert_eq!(published.len(), 2, "Ring 0 published approved v2; refused={:?}", rig.events("intent.refused"));
    assert_eq!(published[1].data["version"], 2);
    assert_eq!(published[1].data["grants"], json!(["T2"]));
    assert_eq!(rig.start_delivery("r2"), 1);
    rig.wait_for_held_act(1);
    assert_eq!(rig.acts().len(), 2, "v2 sent its first fill once");
    let before = rig.events("macro.invoked").len();
    assert_eq!(before, 2);
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), false));
    // T8: v2 is cancelled while its accepted high-risk fill is still held;
    // only the earlier v1 returned result may already be finalized.
    let inv = *rig.host.macro_runner().invocations().last().expect("v2 invocation exists");
    wait_for_cancelled_outcome(&mut rig, inv, "ApprovalRevoked");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "T8: cancelled v2 macro.finished waits for its accepted held device receipt; only v1 returned is finished: {finished:?}");
    assert_eq!(finished[0].data["kind"], "returned");
    assert_eq!(finished[0].data["version"], 1);
    assert_eq!(rig.events_of(EventKind::EffectUncertain).len(), 0);
    assert_eq!(rig.acts().len(), 2, "the accepted v2 fill was dispatched once and is held; no replay");
    assert_eq!(rig.events_of(EventKind::RoundAborted).len(), 1, "only the earlier refused start aborted; the cancelled v2 direct round closes after drain");
    // Default synthetic device answer is applied: a late success is recorded on the
    // draining v2 step but the already-decided Cancelled(ApprovalRevoked) stays cancelled.
    let drained = release_held_applied_and_wait_drained(&mut rig, 1, 2, 2, "ApprovalRevoked", t2, 2);
    assert!(drained.data["steps"][0]["status"].as_str().unwrap().contains("Done(Object"), "late applied v2 receipt is recorded on its draining step: {}", drained.data);
    assert_eq!(drained.data["version"], 2);
    assert_eq!(drained.data["id"], "31");
    assert_eq!(rig.acts().len(), 2, "the cancelled v2 effect is not replayed");
    // Future starts refuse the revoked latest version rather than falling back to v1.
    let next = rig.try_deliver("r2");
    assert_eq!(next, 1, "later delivery after approval cancellation started {next}; events={:?} state={:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.trigger.map(|h| h.slot()), e.data)).collect::<Vec<_>>(), rig.host.kernel().state(t2).map(|s| (s.status(), s.inflight())));
    let refused = rig.events("macro.refused");
    assert_eq!(refused.len(), 2);
    assert_eq!(refused[1].data["version"], 2);
    assert!(refused[1].data["outcome"].as_str().unwrap().contains("ApprovalRevoked"), "{}", refused[1].data);
    assert_eq!(rig.acts().len(), 2);
    assert_eq!(rig.host.last_macro_result(t2).unwrap()["kind"], "refused");
}

#[test]
fn ring1_model_can_discover_and_edit_a_direct_macro_target_through_tg_set() {
    let mut t1 = publisher(0, "supervisor", "r1");
    t1["input"]["tools"]["tail"] = json!(["tg"]);
    t1["root_grants"] = json!([{"holder": "self", "target": "T2", "right": "write"}]);
    let config = host_config(vec![
        t1,
        direct_trigger(Some(1), 999, None, "r2", "auto", 20, all_rights()),
    ]);
    let command = "set T2 {\"target\":{\"kind\":\"macro\",\"macro\":{\"id\":7,\"version\":1}}}".to_owned();
    let scripts = vec![vec![answer("c1", "tg", &json!({"cmd": command}).to_string()), done()]];
    let mut rig = Rig::start(&config, scripts);
    let t2 = rig.handle("T2");
    assert_eq!(rig.host.kernel().target(t2), Some(Target::Macro { id: 999, version: None }));
    rig.deliver("r1");
    assert!(
        rig.events("intent.refused").is_empty(),
        "Ring 1 tg set refused: {:?} events={:?}",
        rig.events("intent.refused"),
        rig.host.bus().snapshot(0).into_iter().filter(|e| e.trigger == Some(rig.handle("T1"))).map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
    );
    assert_eq!(
        rig.host.kernel().target(t2),
        Some(Target::Macro { id: 7, version: Some(1) }),
        "the model edited target.kind=macro and target.macro fields are live kernel config"
    );
    publish(&mut rig, &click_def("7", 1, 55, 66), &[t2]);
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1, "the edited direct target runs");
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((55.0, 66.0)));
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert_eq!(rig.events("macro.finished")[0].data["id"], "7");
    assert_eq!(rig.events("macro.finished")[0].data["version"], 1);
}

#[test]
fn direct_macro_estop_cancels_the_in_flight_invocation_once_and_blocks_future_rounds() {
    let mut rig = Rig::start(&direct_only(50, None, "auto", 20), vec![]);
    let h = rig.handle("T1");
    publish(&mut rig, &click_def("50", 1, 1, 2), &[h]);
    rig.device.hold_acts(true);
    assert_eq!(rig.start_delivery("r2"), 1);
    rig.wait_for_held_act(1);
    assert_eq!(rig.acts().len(), 1);
    rig.host.estop("direct macro test emergency");
    rig.wait_for_macro_finished(1);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "cancelled", "{}", finished[0].data);
    assert!(finished[0].data["outcome"].as_str().unwrap().contains("Host"), "{}", finished[0].data);
    assert_eq!(rig.host.last_macro_result(h).unwrap()["kind"], "cancelled");
    assert_eq!(rig.events_of(EventKind::RoundAborted).len(), 1);
    assert_eq!(rig.acts().len(), 1, "the held act reached the device once and was not replayed");
    assert_eq!(rig.try_deliver("r2"), 0, "an estopped host starts no future direct macro round");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.events("macro.finished").len(), 1);
}

#[test]
fn direct_macro_uncertain_marker_is_per_invocation_for_concurrent_same_trigger() {
    // Regression for the shared-caller baseline bug: two concurrent invocations
    // of the SAME direct Trigger (max_inflight=4). A's device receipt is
    // uncertain; B's own receipt is applied. B must not inherit uncertain:true.
    let mut trigger = direct_trigger(Some(0), 67, None, "r2", "auto", 20, all_rights());
    trigger["schedule"] = json!({"max_inflight": 4});
    let mut rig = Rig::start_without_model(&host_config(vec![trigger]));
    let h = rig.handle("T1");
    publish(&mut rig, &click_def("67", 1, 5, 6), &[h]);
    rig.device.hold_acts(true);
    rig.device.script([ActScript::uncertain("first invocation lost its receipt")]);
    assert_eq!(rig.start_delivery("r2"), 1);
    assert_eq!(rig.start_delivery("r2"), 1, "two invocations are live under max_inflight=4");
    // HID receipts arrive on another thread. Do not advance the virtual clock
    // in a tight loop while that worker is still waiting for a timeslice.
    assert!(rig.until(|rig| rig.events("macro.invoked").len() >= 2 && rig.device.held() >= 1),
        "both invocations started and A is waiting on the device");
    let invoked = rig.events("macro.invoked");
    assert_eq!(invoked.len(), 2, "both invocations started: {:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    assert!(invoked.iter().all(|e| e.data["direct"] == true));
    for event in &invoked {
        assert_eq!(event.data["caller_round"], json!(event.round.expect("macro.invoked carries the round")));
    }
    assert_eq!(rig.events("macro.finished").len(), 0);
    // Release A's uncertain receipt; the hid lane serializes B's act next.
    rig.device.start_acts();
    assert!(rig.until(|rig| rig.acts().len() >= 2 && rig.device.held() >= 1),
        "B must reach the device and hold its own receipt after A releases");
    assert_eq!(rig.acts().len(), 2, "each invocation reached the device once");
    assert_eq!(rig.device.held(), 1, "B waits for its own applied receipt");
    rig.device.hold_acts(false);
    rig.device.start_acts();
    rig.wait_for_macro_finished(2);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 2, "both invocations finished: {:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    let a = finished.iter().find(|e| e.data["kind"] == "failed").expect("A failed on a truly uncertain receipt");
    let b = finished.iter().find(|e| e.data["kind"] == "returned").expect("B applied and returned");
    assert_ne!(a.data["caller_round"], b.data["caller_round"], "each direct invocation has its own scheduled round");
    assert_eq!(a.data["uncertain"], true, "A is marked uncertain");
    assert_eq!(a.data["direct"], true);
    assert!(b.data.get("uncertain").is_none(), "B's own receipt was applied; it must not inherit A's uncertain marker: {}", b.data);
    assert_eq!(b.data["value"], true);
    assert_eq!(b.data["direct"], true);
    // last_macro_result is the last-finished invocation (B), not a shared union.
    let latest = finished.last().unwrap();
    let last = rig.host.last_macro_result(h).expect("last_macro_result recorded");
    assert_eq!(last["invocation"], latest.data["invocation"]);
    assert_eq!(last["kind"], latest.data["kind"]);
    assert_eq!(last.get("uncertain"), latest.data.get("uncertain"));
    if latest.data["kind"] == "returned" {
        assert_eq!(last["kind"], "returned");
        assert!(last.get("uncertain").is_none(), "the last result is B and is not uncertain: {last}");
    }
}

#[test]
fn model_same_round_concurrent_macro_intents_have_independent_uncertain_markers_and_consistent_invoked_fields() {
    // A single ModelRound emits two macro intents in one request. Intent A's
    // device receipt is uncertain; intent B's own receipt is applied. Each
    // invocation carries its own marker and the model-path invoked event uses
    // the same direct/caller_round convention as the direct path.
    let scripts = vec![vec![
        answer("m1", "macro", r#"{"id":"A"}"#),
        answer("m2", "macro", r#"{"id":"A"}"#),
        done(),
    ]];
    let mut rig = Rig::start(&host_config(vec![publisher(0, "supervisor", "r1")]), scripts);
    let t1 = rig.handle("T1");
    publish(&mut rig, &click_def("A", 1, 5, 6), &[t1]);
    rig.device.hold_acts(true);
    rig.device.script([ActScript::uncertain("first macro intent lost its receipt")]);
    assert_eq!(rig.start_delivery("r1"), 1);
    for _ in 0..300 {
        rig.step();
        if rig.events("macro.invoked").len() >= 2 && rig.device.held() >= 1 {
            break;
        }
    }
    let invoked = rig.events("macro.invoked");
    assert_eq!(invoked.len(), 2, "both model macro intents started: {:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    for event in &invoked {
        assert_eq!(event.data["direct"], false, "model macro.invoked marks direct:false: {}", event.data);
        assert_eq!(event.data["caller_round"], json!(event.round.expect("model macro.invoked carries the round")));
    }
    assert_eq!(rig.events("macro.finished").len(), 0);
    // Release A's uncertain receipt; the same shared hid lane lets B dispatch.
    rig.device.start_acts();
    for _ in 0..200 {
        rig.step();
        if rig.acts().len() >= 2 {
            break;
        }
    }
    assert_eq!(rig.acts().len(), 2, "both macro intents each reached the device once");
    assert_eq!(rig.device.held(), 1, "B waits for its own applied receipt");
    rig.device.hold_acts(false);
    rig.device.start_acts();
    for _ in 0..400 {
        rig.step();
        if rig.events("macro.finished").len() >= 2 {
            break;
        }
    }
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 2, "both model macro invocations finished: {:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    let a = finished.iter().find(|e| e.data["kind"] == "failed").expect("A failed on a truly uncertain receipt");
    let b = finished.iter().find(|e| e.data["kind"] == "returned").expect("B applied and returned");
    assert_eq!(a.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":0,"rejected":0,"uncertain":1}), "model-invoked A has own uncertain total");
    assert_eq!(b.data["derived_effect_ledger"], json!({"queued":1,"dispatched":1,"applied":1,"rejected":0,"uncertain":0}), "model-invoked B has own applied total; same local id did not mix");
    assert_eq!(a.data["direct"], false);
    assert_eq!(b.data["direct"], false);
    assert_eq!(a.data["caller_round"], b.data["caller_round"], "both intents belong to the same ModelRound");
    assert_eq!(a.data["uncertain"], true, "A is marked uncertain");
    assert!(b.data.get("uncertain").is_none(), "B's own receipt was applied; it must not inherit A's uncertain marker: {}", b.data);
    assert_eq!(b.data["value"], true);
    // The ModelRound must finish normally with its receipts delivered.
    assert!(rig.until(|rig| rig.host.llm_rounds().is_empty()), "the model round did not finish after its macro receipts");
    let caller_round = a.data["caller_round"].as_u64().expect("caller round");
    let committed = rig.events_of(EventKind::RoundCommitted).into_iter().find(|event| event.round == Some(caller_round)).expect("caller model round committed");
    assert_eq!(committed.data["effect_ledger"], json!({"queued":0,"dispatched":0,"applied":0,"rejected":0,"uncertain":0}), "caller round direct-only ledger excludes both model-invoked macro-derived effects");
    assert_eq!(committed.data["effects"], 0, "legacy committed effects count remains direct-only");
    assert!(rig.events("macro.refused").is_empty());
}

// ===========================================================================
// R3 regressions: a cancelled invocation must withdraw its kernel-queued local
// effects that have not reached the device yet. Only a stream already handed
// to the device (bridge.pending) waits for one receipt and is collected once.
// ===========================================================================

fn concurrent_cancel_rig(id: u64, scripts: Vec<ActScript>) -> (Rig, Handle) {
    let mut trigger = direct_trigger(Some(0), id, None, "r2", "auto", 20, all_rights());
    trigger["schedule"] = json!({"max_inflight": 4});
    let mut rig = Rig::start_without_model(&host_config(vec![trigger]));
    let h = rig.handle("T1");
    publish(&mut rig, &click_def(&id.to_string(), 1, 5, 6), &[h]);
    rig.device.hold_acts(true);
    rig.device.script(scripts);
    (rig, h)
}

fn start_two_concurrent_invocations(rig: &mut Rig) {
    assert_eq!(rig.start_delivery("r2"), 1, "first direct invocation accepted");
    assert_eq!(rig.start_delivery("r2"), 1, "second direct invocation accepted concurrently");
    for _ in 0..100 {
        rig.step();
        if rig.events("macro.invoked").len() >= 2 && rig.device.held() >= 1 {
            break;
        }
    }
    assert_eq!(
        rig.events("macro.invoked").len(),
        2,
        "both invocations started: {:?}",
        rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
    );
    assert_eq!(rig.events("macro.finished").len(), 0, "no invocation finished before the receipt/cancel");
    assert_eq!(rig.acts().len(), 1, "only the first click is dispatched to the device");
    assert_eq!(rig.device.held(), 1, "first act awaits its receipt; second waits in the kernel hid lane");
}

/// Wait until the runner has decided this invocation's outcome as Cancelled
/// while its already-dispatched device effect is still held. T8 keeps
/// macro.finished back until the accepted effect reaches its terminal state.
fn wait_for_cancelled_outcome(rig: &mut Rig, id: InvocationId, expected_outcome: &str) {
    assert!(
        rig.until(|rig| matches!(rig.host.macro_runner().outcome(id), Some(MacroOutcome::Cancelled(_)))),
        "the runner did not decide Cancelled: events={:?}",
        rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
    );
    let outcome = format!("{:?}", rig.host.macro_runner().outcome(id));
    assert!(outcome.contains(expected_outcome), "runner outcome must name {expected_outcome}: {outcome}");
}

/// For the concurrent max_inflight cancellation tests: before the held first
/// receipt is released, only the withdrawn second invocation may finalize.
/// Its kernel-queued effect never reached the device (r3), and its own outcome
/// is cancelled with no uncertain marker. The first invocation must still be
/// draining, and last_macro_result must be only the finished second result.
fn assert_second_cancelled_before_unknown_receipt(rig: &mut Rig, h: Handle, expected_outcome: &str) {
    assert_eq!(rig.device.held(), 1, "the first, already-dispatched act is the only held act");
    rig.wait_for_macro_finished(1);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "macro.finished waits for the first invocation's accepted device effect; only the withdrawn second one finalized");
    let second = finished[0].clone();
    assert_eq!(second.data["invocation"], 2, "the second invocation is the one that finalized first: {}", second.data);
    assert_eq!(second.data["kind"], "cancelled", "{}", second.data);
    assert!(second.data["outcome"].as_str().unwrap().contains(expected_outcome), "{}", second.data);
    assert_eq!(second.data["direct"], true);
    assert_eq!(second.data["derived_effect_ledger"], json!({"queued":1,"dispatched":0,"applied":0,"rejected":1,"uncertain":0}), "withdrawn second invocation: accepted queued effect was never bridged, so dispatched=0 and its terminal is rejected");
    assert_eq!(second.data["drained"], true);
    assert!(second.data.get("uncertain").is_none(), "the withdrawn second effect never reached the device and must not be uncertain: {}", second.data);
    assert_eq!(rig.acts().len(), 1, "the second invocation's kernel-queued effect was withdrawn before dispatch");
    assert_eq!(rig.device.held(), 1, "the first act is still held awaiting its receipt");
    assert_eq!(rig.events("macro.invoked").len(), 2, "both invocations were invoked exactly once");
    assert_eq!(rig.events_of(EventKind::EffectUncertain).len(), 0, "no receipt settled yet");
    assert_eq!(rig.events_of(EventKind::RoundAborted).len(), 1, "only the withdrawn second invocation has finalized; the first direct round still drains its accepted device effect");
    let ids = rig.host.macro_runner().invocations();
    assert_eq!(ids.len(), 2, "both invocations are still retained while the first drains");
    assert!(matches!(rig.host.macro_runner().outcome(ids[0]), Some(MacroOutcome::Cancelled(_))), "the first invocation already has a Cancelled outcome; it is not returned by the late receipt");
    assert!(matches!(rig.host.macro_runner().outcome(ids[1]), Some(MacroOutcome::Cancelled(_))));
    let last = rig.host.last_macro_result(h).unwrap();
    assert_eq!(last["invocation"], 2, "before release last_macro_result is the finalized second invocation: {last}");
    assert_eq!(last["kind"], "cancelled");
    assert!(last.get("uncertain").is_none(), "the withdrawn second invocation is not uncertain: {last}");
}

/// Release the held first device receipt (scripted ActScript::uncertain) and
/// assert the accepted effect drains exactly once. T8 semantics: the
/// invocation was already decided Cancelled; its own late unknown receipt is
/// attributed to that invocation and marks uncertain:true without changing
/// outcome to returned. No sibling/new invocation may receive this receipt.
#[allow(clippy::too_many_arguments)]
fn release_held_and_wait_drained(
    rig: &mut Rig,
    finished_before: usize,
    finished_total: usize,
    expected_invocation: u64,
    expected_outcome: &str,
    h: Handle,
    expected_acts: usize,
    expected_uncertain: bool,
) -> ObsEvent {
    assert_eq!(rig.events("macro.finished").len(), finished_before, "macro.finished must wait for the accepted held receipt");
    assert_eq!(rig.events_of(EventKind::EffectUncertain).len(), 0, "no device receipt was invented before release");
    assert_eq!(rig.device.held(), 1, "exactly the already-dispatched first act is held");
    rig.device.hold_acts(false);
    rig.device.start_acts();
    rig.wait_for_macro_finished(finished_total);
    for _ in 0..20 {
        rig.step();
    }
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), finished_total, "{finished:?}");
    let drained = finished
        .iter()
        .find(|event| event.data["invocation"] == expected_invocation)
        .unwrap_or_else(|| panic!("the drained invocation {expected_invocation} has no macro.finished: {finished:?}"))
        .clone();
    assert_eq!(drained.data["kind"], "cancelled", "{}", drained.data);
    let outcome = drained.data["outcome"].as_str().unwrap_or_default();
    assert!(outcome.contains(expected_outcome), "the decided outcome remains {expected_outcome}, not a late success: {outcome}");
    assert!(!outcome.contains("Returned"), "late receipt must not turn Cancelled into Returned: {outcome}");
    assert_eq!(drained.data["value"], Value::Null, "a cancelled invocation never acquires a returned value: {}", drained.data);
    if expected_uncertain {
        assert_eq!(drained.data["uncertain"], true, "this cancelled invocation's own unknown receipt is recorded on its result: {}", drained.data);
    } else {
        assert!(drained.data.get("uncertain").is_none(), "a cancelled invocation whose late receipt was applied must not be marked uncertain: {}", drained.data);
    }
    assert_eq!(drained.data["drained"], true);
    let outcome_us = drained.data["outcome_us"].as_u64().expect("cancelled outcome instant");
    let device_end_us = drained.data["device_end_us"].as_u64().expect("late device terminal instant");
    let finished_us = drained.data["finished_us"].as_u64().expect("drain finish instant");
    assert!(outcome_us <= device_end_us, "outcome was decided before (or at) the late device terminal: {outcome_us} <= {device_end_us}");
    assert!(device_end_us <= finished_us, "finish is after the accepted effect drained: {device_end_us} <= {finished_us}");
    if expected_uncertain {
        let unknown = rig.events_of(EventKind::EffectUncertain);
        assert_eq!(unknown.len(), 1, "the already-dispatched receipt settled as unknown exactly once");
        assert_eq!(unknown[0].data["invocation"], expected_invocation, "the late unknown receipt belongs to its original invocation");
        assert!(unknown[0].seq < drained.seq, "the late receipt is recorded before the drained macro.finished");
    } else {
        assert!(rig.events_of(EventKind::EffectUncertain).is_empty(), "an applied late receipt is not uncertain");
        let applied: Vec<ObsEvent> = rig
            .events_of(EventKind::EffectApplied)
            .into_iter()
            .filter(|event| event.data["invocation"] == expected_invocation)
            .collect();
        assert_eq!(applied.len(), 1, "the already-dispatched applied receipt is attributed to the original invocation exactly once");
        assert!(applied[0].seq < drained.seq, "the late applied receipt is recorded before the drained macro.finished");
    }
    assert_eq!(rig.acts().len(), expected_acts, "no cancelled/unstarted effect was dispatched after hid was freed; events={:?}", rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>());
    assert_eq!(rig.events("macro.invoked").len(), finished_total.max(expected_acts), "no new invocation was started");
    assert_eq!(rig.events_of(EventKind::RoundAborted).len(), finished_total, "every cancelled direct round aborted only after its accepted work drained");
    assert_eq!(rig.host.kernel().state(h).map_or(0, |s| s.inflight()), 0, "the drained pending stream released its in-flight slot");
    let last = rig.host.last_macro_result(h).unwrap();
    assert_eq!(last["invocation"], expected_invocation, "last_macro_result is the invocation that finished last: {last}");
    assert_eq!(last["kind"], "cancelled");
    if expected_uncertain {
        assert_eq!(last["uncertain"], true);
    } else {
        assert!(last.get("uncertain").is_none());
    }
    drained
}

fn release_held_unknown_and_wait_drained(
    rig: &mut Rig,
    finished_before: usize,
    finished_total: usize,
    expected_invocation: u64,
    expected_outcome: &str,
    h: Handle,
    expected_acts: usize,
) -> ObsEvent {
    release_held_and_wait_drained(rig, finished_before, finished_total, expected_invocation, expected_outcome, h, expected_acts, true)
}

fn release_held_applied_and_wait_drained(
    rig: &mut Rig,
    finished_before: usize,
    finished_total: usize,
    expected_invocation: u64,
    expected_outcome: &str,
    h: Handle,
    expected_acts: usize,
) -> ObsEvent {
    release_held_and_wait_drained(rig, finished_before, finished_total, expected_invocation, expected_outcome, h, expected_acts, false)
}

#[test]
fn cancelled_concurrent_direct_invocations_withdraw_the_kernel_queued_second_click_on_grant_revoke() {
    let (mut rig, h) = concurrent_cancel_rig(72, vec![ActScript::uncertain("revoked invocation later received unknown")]);
    start_two_concurrent_invocations(&mut rig);
    let grant_id = rig.host.macro_runner().grants().list(Principal::Trigger(h), "72", 1)[0].id;
    rig.host.macro_runner_mut().revoke(None, grant_id).unwrap();
    // T8: the withdrawn second invocation (never dispatched) finalizes cancelled
    // now; the first invocation's accepted held receipt keeps it draining, so
    // macro.finished for invocation 1 must wait for the release below.
    assert_second_cancelled_before_unknown_receipt(&mut rig, h, "GrantRevoked");
    release_held_unknown_and_wait_drained(&mut rig, 1, 2, 1, "GrantRevoked", h, 1);
    // The slot and the next fresh invocation are clean after the tracked first receipt is collected.
    rig.host.macro_runner_mut().grant(None, Principal::Trigger(h), "72", 1, Level::Use, rig.now).unwrap();
    rig.deliver("r2");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 3, "{finished:?}");
    let fresh = finished.last().unwrap();
    assert_eq!(fresh.data["kind"], "returned");
    assert_eq!(fresh.data["value"], true);
    assert!(fresh.data.get("uncertain").is_none(), "fresh invocation has no leaked marker: {}", fresh.data);
    assert_eq!(rig.acts().len(), 2, "fresh invocation dispatches exactly one new act");
    assert_eq!(rig.host.kernel().state(h).unwrap().inflight(), 0);
    let last = rig.host.last_macro_result(h).unwrap();
    assert_eq!(last["invocation"], fresh.data["invocation"], "last_macro_result advances to the fresh drained invocation");
    assert_eq!(last["kind"], "returned");
    assert!(last.get("uncertain").is_none(), "the fresh invocation has no uncertain marker from the old cancelled stream: {last}");
}

#[test]
fn cancelled_concurrent_direct_invocations_withdraw_the_kernel_queued_second_fill_on_approval_revoke() {
    let define = define_args(high_risk_def("73", 1), None, &["T2"]);
    let scripts = vec![vec![answer("d1", "define", &define), done()]];
    let mut trigger = direct_trigger(Some(1), 73, None, "r2", "auto", 20, all_rights());
    trigger["schedule"] = json!({"max_inflight": 4});
    let config = host_config(vec![publisher(0, "system", "r0"), trigger]);
    let mut rig = Rig::start(&config, scripts);
    let t1 = rig.handle("T1");
    let h = rig.handle("T2");
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), true));
    rig.deliver("r0");
    let published = rig.events("macro.published");
    assert_eq!(published.len(), 1, "Ring 0 published approved high-risk macro 73; refused={:?}", rig.events("intent.refused"));
    assert_eq!(published[0].data["id"], "73");
    assert_eq!(published[0].data["grants"], json!(["T2"]));
    rig.device.hold_acts(true);
    rig.device.script([ActScript::uncertain("approval revoked invocation later received unknown")]);
    start_two_concurrent_invocations(&mut rig);
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), false));
    assert_second_cancelled_before_unknown_receipt(&mut rig, h, "ApprovalRevoked");
    release_held_unknown_and_wait_drained(&mut rig, 1, 2, 1, "ApprovalRevoked", h, 1);
}

#[test]
fn cancelled_concurrent_direct_invocations_withdraw_the_kernel_queued_second_click_on_run_revoke() {
    let (mut rig, h) = concurrent_cancel_rig(74, vec![ActScript::uncertain("RUN-revoked invocation later received unknown")]);
    start_two_concurrent_invocations(&mut rig);
    assert!(rig.host.kernel_mut().revoke(None, h, Rights::RUN, |_, _, _| true), "RUN revocation stops the direct non-model instance");
    assert_second_cancelled_before_unknown_receipt(&mut rig, h, "CallerCancelled");
    release_held_unknown_and_wait_drained(&mut rig, 1, 2, 1, "CallerCancelled", h, 1);
    assert_eq!(rig.try_deliver("r2"), 0, "the RUN-revoked Trigger starts no future direct macro round");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.events("macro.finished").len(), 2, "a refused future delivery does not add a macro invocation result");
}

#[test]
fn cancelled_concurrent_direct_invocations_withdraw_the_kernel_queued_second_click_on_runner_cancel() {
    let (mut rig, h) = concurrent_cancel_rig(75, vec![ActScript::uncertain("explicitly cancelled invocation later received unknown")]);
    start_two_concurrent_invocations(&mut rig);
    let ids = rig.host.macro_runner().invocations();
    assert_eq!(ids.len(), 2, "two invocations are in flight");
    for id in ids {
        rig.host.macro_runner_mut().cancel(id, CancelReason::Host, rig.now).unwrap();
    }
    assert_second_cancelled_before_unknown_receipt(&mut rig, h, "Host");
    release_held_unknown_and_wait_drained(&mut rig, 1, 2, 1, "Host", h, 1);
}

#[test]
fn cancelled_concurrent_direct_invocations_withdraw_the_kernel_queued_second_click_on_estop() {
    let (mut rig, h) = concurrent_cancel_rig(76, vec![ActScript::uncertain("estopped invocation later received unknown")]);
    start_two_concurrent_invocations(&mut rig);
    rig.host.estop("direct macro concurrent cancellation test");
    rig.wait_for_macro_finished(2);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 2);
    assert!(finished.iter().all(|e| e.data["kind"] == "cancelled"), "{finished:?}");
    assert_eq!(rig.acts().len(), 1, "estop withdraws the queued second click; only the already-held first act remains");
    // estop may settle/clear its own held act; releasing whatever the synthetic device still holds must not dispatch a second act.
    rig.device.hold_acts(false);
    if rig.device.held() > 0 {
        rig.device.start_acts();
    }
    // Give the synthetic device pump time to deliver any receipt the estop
    // produced, then let the host settle the cancelled local stream once.
    assert!(
        rig.until(|rig| rig.host.kernel().state(h).map_or(true, |s| s.inflight() == 0)),
        "the estop-settled stream did not release its in-flight slot; events={:?}",
        rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
    );
    for _ in 0..20 {
        rig.step();
    }
    assert_eq!(
        rig.acts().len(),
        1,
        "after estop and freeing the hid resource the cancelled second click never dispatches; events={:?}",
        rig.host.bus().snapshot(0).into_iter().map(|e| (e.kind.as_str().to_owned(), e.data)).collect::<Vec<_>>()
    );
    assert_eq!(rig.events("macro.invoked").len(), 2, "estop creates no new invocation");
    assert_eq!(rig.events("macro.finished").len(), 2, "estop emits no extra macro result");
    assert_eq!(rig.host.kernel().state(h).map_or(0, |s| s.inflight()), 0, "the pending streams released their in-flight slots");
    assert_eq!(rig.try_deliver("r2"), 0, "an estopped host starts no future direct macro round");
    assert_eq!(rig.host.last_macro_result(h).unwrap()["kind"], "cancelled");
}

/// Production Host + macro runner partial named signal: one real Program
/// subscriber is admitted and one lacks its signal grant (refused). The
/// admitted child Turn must be adopted/spawned and settle; the macro reports
/// a truthful partial rejection without leaking active/inflight state or
/// starving the admitted subscriber on the next invocation.
#[test]
fn direct_macro_named_signal_partial_adopts_child_and_releases_every_slot() {
    let (programs, log) = step_programs();
    let config = host_config(vec![direct_trigger(Some(0), 31, None, "r2", "auto", 20, all_rights())]);
    let mut rig = Rig::start_with_programs(&config, vec![], programs);
    let caller = rig.handle("T1");
    let def = macro_def(
        "31",
        1,
        json!([]),
        "bool",
        json!([
            {"id": "tell", "after": [], "rights": ["signal"], "body": {"kind": "signal", "route": "orders", "payload": {"go": true}}},
            {"id": "ret", "after": ["tell"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
    );
    publish(&mut rig, &def, &[caller]);

    let mut subscriber = TriggerConfig::default();
    subscriber.source.kind = SourceKind::Signal;
    subscriber.source.signal = Some(SignalSpec { name: "orders".to_owned() });
    subscriber.target.kind = TargetKind::Program;
    subscriber.target.program = Some(ProgramRef { id: 42, version: None, function: "receive".to_owned() });
    subscriber.limits.max_fires = Some(20);
    subscriber.limits.expires_at_us = Some(LATE);
    subscriber.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("T2", 1, Ring::Reactor, Rights::ALL, subscriber.clone());
    // The second subscriber is real and matching but paused/disabled: its
    // per-subscriber gate refuses with `halted`, not an absent subscriber.
    let mut paused_subscriber = subscriber;
    paused_subscriber.lifecycle.enabled = false;
    rig.register_manual("T3", 2, Ring::Reactor, Rights::ALL, paused_subscriber);
    let admitted = rig.handle("T2");
    let refused = rig.handle("T3");
    // Program entries expose a callable target, so the caller needs the kernel
    // call grant for the admitted subscriber. The paused subscriber would
    // still refuse at its per-source halted gate even if the target is shared.
    let admitted_target = rig.host.kernel().target(admitted).expect("admitted subscriber target");
    assert!(rig.host.kernel_mut().set_call_grant(caller, admitted_target, true));

    for invocation in 0..2 {
        rig.deliver("r2");
        let finished = rig.events("macro.finished");
        assert_eq!(finished.len(), invocation + 1, "macro settled exactly once: {finished:?}");
        let result = finished.last().unwrap();
        assert_eq!(result.data["kind"], "failed", "partial is not reported as full success: {}", result.data);
        let steps = result.data["steps"].to_string();
        assert!(steps.contains("not fully delivered"), "partial detail is present: {steps}");
        assert!(steps.contains("halted"), "the refused subscriber keeps its concrete reason: {steps}");
        assert!(steps.contains("admitted") && steps.contains("refused"), "counts are present: {steps}");
        assert!(!steps.contains("no instance subscribes"), "all-refused/partial is never mislabeled no-subscriber: {steps}");
        let admitted_state = rig.host.kernel().state(admitted).expect("admitted subscriber state");
        assert_eq!(admitted_state.fires(), invocation as u64 + 1, "the admitted child really ran once per invocation");
        assert_eq!(admitted_state.inflight(), 0, "the adopted child settled; no orphan Turn holds active/charge");
        let refused_state = rig.host.kernel().state(refused).expect("refused subscriber state");
        assert_eq!(refused_state.fires(), 0, "the refused subscriber started no round");
        assert_eq!(refused_state.inflight(), 0, "refused attempt leaked no active/inflight state");
        assert!(
            rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty(),
            "macro and adopted child rounds all settled"
        );
        let child_starts = rig
            .events_of(EventKind::RoundStarted)
            .into_iter()
            .filter(|event| event.trigger == Some(admitted) && event.data["via"] == json!("signal"))
            .count();
        assert_eq!(child_starts, invocation + 1, "the admitted signal child spawned once each invocation");
    }
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log.iter().filter(|line| line.contains("program:signal:")).count(),
        2,
        "both adopted children executed and settled; the refused subscriber never ran: {log:?}"
    );
    assert_eq!(rig.host.last_macro_result(caller).unwrap()["kind"], "failed");
}
