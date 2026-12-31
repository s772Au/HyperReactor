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
    macros::{Cancel, CancelReason, InvocationId, MacroDef, Outcome as MacroOutcome, Principal},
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
    output: Arc<RecordingOutput>,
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
        deps.output = output.clone();
        deps.model = if with_model { Some(Arc::new(transport.clone())) } else { None };
        deps.programs = programs;
        deps.clock = Arc::new(ManualClock::new(NOW));
        let host = Host::new(config, deps);
        let mut rig = Self {
            host,
            device,
            output,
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

    // A running act cannot be withdrawn. Leave its reply outstanding so
    // the test can deliver the real device outcome after cancellation.
    fn start_held_act(&self) {
        let tickets = self.device.held_tickets();
        assert_eq!(tickets.len(), 1);
        assert!(self.device.start_held(tickets[0]));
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

fn entry_rig(
    via_macro: bool,
    function: Option<&str>,
    allow_scan: bool,
    first: (&str, &str),
) -> (Rig, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut spec = ProgramSpec::new(41, ProgramLimits {
        concurrency: NonZeroUsize::new(4).unwrap(),
        pending_per_trigger: NonZeroUsize::new(8).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    });
    for name in ["preview", "scan"] {
        let log = log.clone();
        spec = spec.entry(EntrySpec {
            name: name.into(),
            access: Access::Concurrent(NonZeroUsize::new(1).unwrap()),
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                log.lock().unwrap().push(ctx.function().to_owned());
                ctx.reply(json!(ctx.function()));
                Ok(())
            })),
        });
    }
    let mut programs = ProgramRegistry::new();
    assert!(programs.install(spec));
    let mut rig = if via_macro {
        let config = direct_only(83, None, "auto", 5);
        let mut rig = Rig::start_with_programs(&config, vec![], programs);
        let def = macro_def("83", 1, json!([]), "text", json!([
            {"id":"invoke","after":[],"rights":["run","signal"],"output":{"name":"entry","ty":"text"},
             "body":{"kind":"program","program":"41","function":function,"args":[1]}},
            {"id":"ret","after":["invoke"],"rights":[],"body":{"kind":"return","value":{"$step":"invoke"}}}
        ]), json!(["run","signal"]), json!({"actions":[],"resources":[],"max_effects":0,"allow_high_risk":false}));
        let caller = rig.handle("T1");
        publish(&mut rig, &def, &[caller]);
        rig
    } else {
        let config = host_config(vec![publisher(0, "supervisor", "r2")]);
        let mut args = json!({"program":"41","args":[1]});
        if let Some(name) = function {
            args["function"] = json!(name);
        }
        Rig::start_with_programs(&config, vec![vec![answer("p1", "program", &args.to_string()), done()]], programs)
    };
    let caller = rig.handle("T1");
    for (slot, label, (name, signal)) in [(1, "first", first), (2, "scan", ("scan", "*"))] {
        let mut target = TriggerConfig::default();
        target.source.kind = SourceKind::Signal;
        target.source.signal = Some(SignalSpec { name: signal.into() });
        target.source.call_only = (signal == "*").then_some(true);
        target.target.kind = TargetKind::Program;
        target.target.program = Some(ProgramRef {
            id: 41, version: (slot == 2).then_some(1), function: name.into(),
        });
        target.limits.expires_at_us = Some(LATE);
        target.lifecycle.renew_mode = RenewMode::Auto;
        rig.register_manual(label, slot, Ring::Reactor, Rights::ALL, target);
        if !via_macro && (slot == 1 || allow_scan) {
            rig.host.allow_root(caller, rig.handle(label), "signal").unwrap();
        }
    }
    (rig, log)
}

#[test]
fn model_program_selects_the_requested_entry_before_authorizing_the_trigger() {
    for (function, allow, expected) in [("scan", true, true), ("scan", false, false), ("missing", true, false)] {
        let (mut rig, log) = entry_rig(false, Some(function), allow, ("preview", "*"));
        rig.deliver("r2");
        let requests = rig.transport.requests();
        assert!(requests[0].tools.as_ref().unwrap().iter().any(|tool| tool["name"] == "program"));
        let actual = log.lock().unwrap().clone();
        assert_eq!(actual, if expected { vec!["scan"] } else { vec![] }, "{function} allow={allow}");
        assert_eq!(rig.events("intent.refused").len(), usize::from(!expected));
        assert_eq!(rig.host.kernel().state(rig.handle("first")).unwrap().fires(), 0);
        assert_eq!(rig.host.kernel().state(rig.handle("scan")).unwrap().fires(), u64::from(expected));
    }
}

#[test]
fn macro_program_selects_the_requested_entry_and_returns_its_real_reply() {
    for function in ["scan", "missing"] {
        let (mut rig, log) = entry_rig(true, Some(function), true, ("preview", "*"));
        rig.deliver("r2");
        let actual = log.lock().unwrap().clone();
        let ok = function == "scan";
        assert_eq!(actual, if ok { vec!["scan"] } else { vec![] }, "{function}");
        assert!(rig.transport.requests().is_empty());
        let finished = rig.events("macro.finished");
        assert_eq!(finished.len(), 1);
        if ok {
            assert_eq!(finished[0].data["value"], "scan");
        } else {
            assert_eq!(finished[0].data["kind"], "failed");
        }
        assert_eq!(rig.host.kernel().state(rig.handle("first")).unwrap().fires(), 0);
    }
}

#[test]
fn routed_model_and_macro_entries_require_a_separate_grant_for_later_sends() {
    for via_macro in [false, true] {
        let (mut rig, log) = entry_rig(via_macro, Some("scan"), true, ("preview", "*"));
        rig.deliver("r2");
        assert_eq!(*log.lock().unwrap(), ["scan"]);
        assert_no_standing_entry(&mut rig, "scan");
    }
}

fn assert_no_standing_entry(rig: &mut Rig, label: &str) {
    let source = rig.handle("T1");
    let target = rig.handle(label);
    let kernel = rig.host.kernel_mut();
    let turn = kernel.trigger(source, Event::ExternalChannel { channel: "r2".into() }, rig.now, || true).unwrap();
    let report = kernel.signal_with_report(&turn, target, None, rig.now, |_, _| true, || true).unwrap();
    assert_eq!(report.admitted(), 0);
    assert_eq!(report.attempts[0].reason.as_deref(), Some("grant_missing"));
    kernel.fail(turn);
}

#[test]
fn routed_model_and_macro_entries_cannot_restore_a_revoked_function() {
    for via_macro in [false, true] {
        let (mut rig, log) = entry_rig(via_macro, Some("scan"), true, ("preview", "*"));
        let caller = rig.handle("T1");
        let entry = rig.host.kernel().target(rig.handle("scan")).unwrap();
        assert!(rig.host.kernel_mut().set_call_grant(caller, entry, false));
        rig.deliver("r2");
        assert!(log.lock().unwrap().is_empty());
        assert!(rig.events_of(EventKind::ProgramEnqueued).is_empty());
        if via_macro {
            assert_eq!(rig.events("macro.finished")[0].data["kind"], "failed");
        } else {
            assert_eq!(rig.events("intent.refused").len(), 1);
        }
    }
}

#[test]
fn program_selects_only_unique_handle_addressed_endpoints() {
    // A named broadcast subscription is not a candidate for a call, even
    // when it runs the same entry and occupies the lower slot.
    for (via_macro, function, first, ok) in [
        (false, None, ("scan", "wake"), true),
        (false, None, ("preview", "*"), false),
        (false, Some("scan"), ("scan", "*"), false),
        (true, Some("scan"), ("scan", "*"), false),
        (true, Some("scan"), ("scan", "wake"), true),
    ] {
        let (mut rig, log) = entry_rig(via_macro, function, true, first);
        rig.deliver("r2");
        assert_eq!(rig.host.kernel().state(rig.handle("first")).unwrap().fires(), 0);
        assert_eq!(rig.host.kernel().state(rig.handle("scan")).unwrap().fires(), u64::from(ok));
        let queued = rig.events_of(EventKind::ProgramEnqueued);
        let started = rig.events_of(EventKind::ProgramStarted);
        assert_eq!(queued.len(), usize::from(ok));
        assert_eq!(started.len(), usize::from(ok));
        if ok {
            assert_eq!(queued[0].data["function"], "scan");
            assert_eq!(started[0].data["function"], "scan");
            assert_eq!(started[0].trigger, Some(rig.handle("scan")));
            assert_eq!(*log.lock().unwrap(), ["scan"]);
        } else {
            assert!(log.lock().unwrap().is_empty());
            if via_macro {
                assert_eq!(rig.events("macro.finished")[0].data["kind"], "failed");
            } else {
                assert_eq!(rig.events("intent.refused").len(), 1);
            }
        }
    }
}

#[test]
fn program_selects_no_sibling_when_the_requested_entry_pin_is_stale() {
    for via_macro in [false, true] {
        let (mut rig, log) = entry_rig(via_macro, Some("scan"), true, ("preview", "*"));
        assert!(rig.host.kernel_mut().set_program_version(41, 2));
        assert!(rig.host.kernel().target(rig.handle("scan")).is_none());
        assert!(rig.host.kernel().target(rig.handle("first")).is_some());
        rig.deliver("r2");
        assert!(log.lock().unwrap().is_empty());
        assert!(rig.events_of(EventKind::ProgramEnqueued).is_empty());
        assert!(rig.events_of(EventKind::ProgramStarted).is_empty());
        assert_eq!(rig.host.kernel().state(rig.handle("first")).unwrap().fires(), 0);
    }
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

fn hold_def(op: &str, text: &str) -> Value {
    macro_def(
        "41",
        1,
        json!([]),
        "bool",
        json!([
            {"id": "down", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": op, "args": {"text": text}, "resources": ["hid"], "high_risk": true}},
            {"id": "ret", "after": ["down"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        json!({"actions": [op], "resources": ["hid"], "max_effects": 1, "allow_high_risk": true}),
    )
}

#[test]
fn macro_input_cleanup_follows_direct_round_and_keeps_the_real_effect_receipt() {
    use hyperreactor_kernel::adapter::{DeviceRequest, MouseButton, ReleaseRequest};
    for (op, text, expected) in [
        ("hold_key", "Shift", ReleaseRequest::keys(&["Shift"])),
        ("key_down", "Shift", ReleaseRequest::keys(&["Shift"])),
        (
            "hold_button",
            "left",
            ReleaseRequest::buttons(&[MouseButton::Left]),
        ),
    ] {
        for (answer, event, success, cleanup) in [
            (ActScript::applied(), EventKind::EffectApplied, true, true),
            (
                ActScript::rejected("busy"),
                EventKind::EffectRejected,
                false,
                false,
            ),
            (
                ActScript::uncertain("interrupted"),
                EventKind::EffectUncertain,
                false,
                true,
            ),
        ] {
            let mut rig = Rig::start_without_model(&direct_only_without_model(41, None, "auto", 5));
            let source = rig.handle("T1");
            publish(&mut rig, &hold_def(op, text), &[source]);
            rig.device.script([answer]);
            rig.deliver("r2");
            let finished = rig.events("macro.finished");
            assert_eq!(finished.len(), 1, "{op}");
            assert_eq!(
                finished[0].data["kind"] == "returned",
                success,
                "{op}: {finished:?}"
            );
            assert_eq!(rig.acts().len(), 1, "{op}");
            let effects = rig.events_of(event);
            assert_eq!(effects.len(), 1, "{op}");
            assert!(finished[0].round.is_some());
            assert_eq!(effects[0].data["parent_round"], json!(finished[0].round));
            assert_eq!(
                effects[0].data["invocation"],
                finished[0].data["invocation"]
            );
            assert_eq!(finished[0].data["derived_effect_ledger"]["queued"], 1);
            let releases: Vec<_> = rig
                .device
                .requests()
                .into_iter()
                .filter_map(|(_, request, _)| match request {
                    DeviceRequest::Release(release) => Some(release),
                    _ => None,
                })
                .collect();
            assert_eq!(
                releases,
                vec![expected.clone(); usize::from(cleanup)],
                "{op}"
            );
            if cleanup {
                assert!(rig.until(|r| !r.events("input.released").is_empty()));
                let receipts = rig.events("input.released");
                assert_eq!(receipts.len(), 1);
                assert_eq!(receipts[0].round, finished[0].round);
            }
            assert!(rig.transport.requests().is_empty());
        }
    }
}

#[test]
fn macro_input_cleanup_does_not_repeat_an_explicit_lift() {
    use hyperreactor_kernel::adapter::DeviceRequest;
    for (down, up, text) in [
        ("hold_key", "key_up", "Shift"),
        ("hold_button", "button_up", "left"),
    ] {
        let mut rig = Rig::start_without_model(&direct_only_without_model(41, None, "auto", 5));
        let source = rig.handle("T1");
        let mut def = hold_def(down, text);
        def["effects"]["actions"] = json!([down, up]);
        def["effects"]["max_effects"] = json!(2);
        def["steps"][1]["after"] = json!(["lift"]);
        def["steps"].as_array_mut().unwrap().insert(
            1,
            json!({
                "id": "lift", "after": ["down"], "rights": ["hid"],
                "body": {"kind": "effect", "op": up, "args": {"text": text},
                    "resources": ["hid"], "high_risk": true}
            }),
        );
        publish(&mut rig, &def, &[source]);
        rig.deliver("r2");
        let finished = rig.events("macro.finished");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].data["kind"], "returned", "{up}: {finished:?}");
        assert_eq!(finished[0].data["derived_effect_ledger"]["applied"], 2);
        assert!(rig.events("input.released").is_empty());
        let releases = rig
            .device
            .requests()
            .into_iter()
            .filter(|(_, request, _)| matches!(request, DeviceRequest::Release(_)))
            .count();
        // Only button_up itself uses the release request on the wire.
        assert_eq!(releases, usize::from(up == "button_up"));
    }
}

#[test]
fn macro_input_cleanup_model_call_uses_the_invoking_round() {
    use hyperreactor_kernel::adapter::{DeviceRequest, ReleaseRequest};
    let mut rig = Rig::start(
        &host_config(vec![publisher(0, "supervisor", "run")]),
        vec![vec![answer("m1", "macro", r#"{"id":"41"}"#), done()]],
    );
    let h = rig.handle("T1");
    publish(&mut rig, &hold_def("hold_key", "Shift"), &[h]);
    rig.deliver("run");
    let invoked = rig.events("macro.invoked");
    assert_eq!(
        invoked.len(),
        1,
        "refusals: {:?}",
        rig.events("intent.refused")
    );
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "returned");
    assert_eq!(rig.acts().len(), 1);
    assert!(rig.until(|r| !r.events("input.released").is_empty()));
    let releases = rig.events("input.released");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].round, invoked[0].round);
    assert!(
        rig.device
            .requests()
            .iter()
            .any(|(_, request, _)| matches!(request,
                DeviceRequest::Release(r) if *r == ReleaseRequest::keys(&["Shift"])
            ))
    );
}

#[test]
fn macro_input_cleanup_after_run_revocation_keeps_the_late_receipt() {
    let mut rig = Rig::start_without_model(&direct_only_without_model(41, None, "auto", 5));
    let source = rig.handle("T1");
    publish(&mut rig, &hold_def("hold_button", "left"), &[source]);
    rig.device.hold_acts(true);
    assert_eq!(rig.start_delivery("r2"), 1);
    rig.wait_for_held_act(1);
    let ticket = rig.device.held_tickets()[0];
    assert!(rig.device.start_held(ticket));
    assert!(
        rig.host
            .kernel_mut()
            .revoke(None, source, Rights::RUN, |_, _, _| true)
    );
    let id = *rig.host.macro_runner().invocations().last().unwrap();
    wait_for_cancelled_outcome(&mut rig, id, "CallerCancelled");
    assert!(rig.events("macro.finished").is_empty());
    assert!(rig.device.answer_held(ticket, ActScript::applied()));
    rig.settle();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "cancelled");
    assert_eq!(finished[0].data["derived_effect_ledger"]["applied"], 1);
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.events_of(EventKind::EffectApplied).len(), 1);
    assert!(rig.until(|r| !r.events("input.released").is_empty()));
    let releases = rig.events("input.released");
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].round, finished[0].round);
    assert_eq!(releases[0].data["requested"]["buttons"], json!(["left"]));
    assert_eq!(releases[0].data["requested"]["keys"], json!([]));
    assert_eq!(rig.try_deliver("r2"), 0);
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
    assert_no_standing_entry(&mut rig, "T3");
    assert_no_standing_entry(&mut rig, "T4");
}

#[test]
fn macro_cancel_withdraws_an_unstarted_device_act_once_and_drains_the_rejection() {
    for cause in ["grant", "run", "retire", "runner", "timeout"] {
        let mut rig = Rig::start_without_model(&direct_only_without_model(41, None, "auto", 5));
        let source = rig.handle("T1");
        let mut def = hold_def("hold_key", "Shift");
        def["budget"]["max_wall_ms"] = json!(200);
        publish(&mut rig, &def, &[source]);
        rig.device.hold_acts(true);
        assert_eq!(rig.start_delivery("r2"), 1);
        rig.wait_for_held_act(1);
        let ticket = rig.device.held_tickets()[0];
        let id = *rig.host.macro_runner().invocations().last().unwrap();
        match cause {
            "timeout" => rig.now += 250 * MS,
            "grant" => {
                let grant =
                    rig.host
                        .macro_runner()
                        .grants()
                        .list(Principal::Trigger(source), "41", 1)[0]
                        .id;
                rig.host.macro_runner_mut().revoke(None, grant).unwrap();
            }
            "run" => assert!(
                rig.host
                    .kernel_mut()
                    .revoke(None, source, Rights::RUN, |_, _, _| true)
            ),
            "retire" => {
                rig.host
                    .macro_runner_mut()
                    .retire(None, "41", 1, rig.now)
                    .unwrap();
            }
            _ => {
                rig.host
                    .macro_runner_mut()
                    .cancel(id, CancelReason::Host, rig.now)
                    .unwrap();
            }
        }
        assert!(rig.until(|r| r.host.macro_runner().outcome(id).is_some()));
        assert_eq!(rig.device.cancels(), vec![vec![ticket]], "{cause}");
        assert_eq!(rig.device.held(), 0, "{cause}");
        rig.device.start_acts();
        rig.settle();
        let finished = rig.events("macro.finished");
        assert_eq!(finished.len(), 1);
        if cause == "timeout" {
            assert_eq!(finished[0].data["kind"], "failed");
            assert!(
                finished[0].data["outcome"]
                    .as_str()
                    .unwrap()
                    .contains("Timeout")
            );
        } else {
            assert_eq!(finished[0].data["kind"], "cancelled");
        }
        assert_eq!(
            finished[0].data["derived_effect_ledger"],
            json!({
                "queued":1, "dispatched":1, "applied":0, "rejected":1, "uncertain":0
            })
        );
        assert_eq!(rig.device.cancels(), vec![vec![ticket]]);
        assert_eq!(rig.events_of(EventKind::EffectRejected).len(), 1);
        assert!(rig.events_of(EventKind::EffectApplied).is_empty());
        assert!(rig.events("input.released").is_empty());
        assert_eq!(rig.acts().len(), 1);
        assert_eq!(rig.host.kernel().state(source).unwrap().inflight(), 0);
    }
}

#[test]
fn macro_cancel_withdraws_only_the_selected_rounds_pending_ticket() {
    let (mut rig, h) = concurrent_cancel_rig(77, vec![]);
    assert_eq!(rig.start_delivery("r2"), 1);
    rig.wait_for_held_act(1);
    let ticket = rig.device.held_tickets()[0];
    let first = rig.host.rounds().iter().next().unwrap().id;
    assert_eq!(rig.start_delivery("r2"), 1);
    assert!(rig.until(|r| r.events("macro.invoked").len() == 2));
    hyperreactor_kernel::host::macro_host::cancel_round(&mut rig.host, first, "stop", rig.now);
    assert_eq!(rig.device.cancels(), vec![vec![ticket]]);
    rig.device.hold_acts(false);
    rig.device.start_acts();
    rig.settle();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 2);
    for event in finished {
        if event.round == Some(first.get()) {
            assert_eq!(event.data["kind"], "cancelled");
            assert_eq!(event.data["derived_effect_ledger"]["rejected"], 1);
        } else {
            assert_eq!(event.data["kind"], "returned");
            assert_eq!(event.data["derived_effect_ledger"]["applied"], 1);
        }
    }
    assert_eq!(rig.device.cancels(), vec![vec![ticket]]);
    assert_eq!(rig.events_of(EventKind::EffectApplied).len(), 1);
    assert_eq!(rig.events_of(EventKind::EffectRejected).len(), 1);
    assert_eq!(rig.host.kernel().state(h).unwrap().inflight(), 0);
}

#[test]
fn macro_cancel_withdraws_a_queued_sibling_when_settlement_fails_the_invocation() {
    let mut rig = Rig::start_without_model(&direct_only_without_model(78, None, "auto", 5));
    let h = rig.handle("T1");
    let mut def = click_def("78", 1, 8, 9);
    let mut sibling = def["steps"][0].clone();
    sibling["id"] = json!("peer");
    def["steps"][1]["after"] = json!(["c", "peer"]);
    def["steps"].as_array_mut().unwrap().insert(1, sibling);
    def["effects"]["max_effects"] = json!(2);
    publish(&mut rig, &def, &[h]);
    rig.device.script([ActScript::rejected("first failed")]);
    rig.deliver("r2");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "failed");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(
        finished[0].data["derived_effect_ledger"],
        json!({
            "queued": 2, "dispatched": 1, "applied": 0, "rejected": 2, "uncertain": 0
        })
    );
    assert_eq!(rig.host.kernel().state(h).unwrap().inflight(), 0);
}

#[test]
fn macro_cancel_withdraws_only_the_failed_invocations_siblings_in_one_model_round() {
    let scripts = vec![vec![
        answer("a", "macro", r#"{"id":"A"}"#),
        answer("b", "macro", r#"{"id":"B"}"#),
        done(),
    ]];
    let mut rig = Rig::start(
        &host_config(vec![publisher(0, "supervisor", "run")]),
        scripts,
    );
    let source = rig.handle("T1");
    let mut def = click_def("A", 1, 10, 40);
    let mut invalid = def["steps"][0].clone();
    invalid["id"] = json!("invalid");
    invalid["body"]["args"]["x"] = json!(20000);
    let mut peer = def["steps"][0].clone();
    peer["id"] = json!("peer");
    peer["body"]["args"]["x"] = json!(50);
    def["steps"][1]["after"] = json!(["c", "invalid", "peer"]);
    def["steps"].as_array_mut().unwrap().insert(1, peer);
    def["steps"].as_array_mut().unwrap().insert(1, invalid);
    def["effects"]["max_effects"] = json!(3);
    def["budget"]["max_effects"] = json!(3);
    publish(&mut rig, &def, &[source]);
    publish(&mut rig, &click_def("B", 1, 75, 80), &[source]);
    // The transport can publish the two intents on separate host steps.
    // Keep the pointer busy until both invocations have actually queued.
    rig.device.hold_acts(true);
    assert_eq!(rig.start_delivery("run"), 1);
    assert!(rig.until(|r| {
        r.device.held() == 1
            && r.events_of(EventKind::EffectQueued)
                .iter()
                .filter(|event| event.data.get("invocation").is_some())
                .count()
                == 4
    }));
    rig.device.hold_acts(false);
    rig.device.start_acts();
    rig.settle();
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0].round, finished[1].round);
    let failed = finished
        .iter()
        .find(|event| event.data["kind"] == "failed")
        .unwrap();
    let ok = finished
        .iter()
        .find(|event| event.data["kind"] == "returned")
        .unwrap();
    assert_eq!(failed.data["derived_effect_ledger"]["rejected"], 2);
    assert_eq!(ok.data["derived_effect_ledger"]["applied"], 1);
    assert_eq!(rig.acts().len(), 2);
    assert_eq!(rig.acts()[0].at.map(|point| point.x), Some(10.0));
    assert_eq!(rig.acts()[1].at.map(|point| point.x), Some(75.0));
    let sent = rig.events_of(EventKind::EffectDispatched);
    assert!(
        sent.iter().any(
            |event| event.data["invocation"] == ok.data["invocation"] && event.seq < failed.seq
        ),
        "unrelated invocation dispatch order: {:?}",
        rig.host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|event| event.data.get("invocation").is_some())
            .map(|event| (
                event.seq,
                event.kind.as_str(),
                event.data["invocation"].clone()
            ))
            .collect::<Vec<_>>()
    );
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
    grant.start_held_act();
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
    run.start_held_act();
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
    // Keep unrelated entries in the registry so approval withdrawal proves it
    // only cancels high-risk versions published by the withdrawn approver.
    publish(&mut rig, &click_def("host-safe", 1, 1, 2), &[]);
    let host_high: MacroDef = serde_json::from_value(high_risk_def("host-high", 1)).unwrap();
    rig.host
        .macro_runner_mut()
        .publish_approved(host_high, rig.now)
        .expect("host high-risk publication is trusted");
    let host_safe_token = rig.host.macro_runner().get("host-safe", 1).unwrap().token();
    let host_high_token = rig.host.macro_runner().get("host-high", 1).unwrap().token();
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
    assert!(!Cancel::cancelled(&host_safe_token), "low-risk entries from another publisher stay live");
    assert!(!Cancel::cancelled(&host_high_token), "high-risk entries from another publisher stay live");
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
    rig.start_held_act();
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
    rig.start_held_act();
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

#[test]
fn tainted_program_relays_through_macro_cannot_call_or_signal_after_deadline() {
    use hyperreactor_kernel::{
        contract::config::ExternalSpec,
        media::frame::StoredFrame,
        roi::Roi,
        tools::Action,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    let gate = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    // Worker progress is observed through atomics, never by polling the log
    // mutex: the log is an assertion record, not a cross-thread wake-up.
    let wait_entered = Arc::new(AtomicUsize::new(0));
    let log_progress = Arc::new(AtomicUsize::new(0));
    let target_status = Arc::new(Mutex::new(Vec::<String>::new()));
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let mut programs = ProgramRegistry::new();
    let parent_log = log.clone();
    let parent_progress = log_progress.clone();
    let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        if ctx.latest_frame().is_none() {
            return Err("the tainted Program could not read the fresh latest frame".to_owned());
        }
        {
            let mut record = parent_log.lock().unwrap();
            record.push("parent:read".to_owned());
            parent_progress.fetch_add(1, Ordering::SeqCst);
        }
        let delivered = ctx.signal("relay-to-macro", json!({"go": true}))
            .map_err(|error| format!("{error:?}"))?;
        {
            let mut record = parent_log.lock().unwrap();
            record.push(format!("parent:signal:{delivered}"));
            parent_progress.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    });
    programs.install(ProgramSpec::new(70, limits.clone()).entry(EntrySpec {
        name: "run".to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(4).unwrap()),
        default: ProgramPolicy::Parallel,
        rights: Rights::ALL,
        body: Body::Thread(parent),
    }));
    let wait_log = log.clone();
    let wait_gate = gate.clone();
    let waiter_progress = log_progress.clone();
    let waiter_entered = wait_entered.clone();
    let waiter = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        {
            let mut record = wait_log.lock().unwrap();
            record.push("wait:enter".to_owned());
            // Publish while still holding the log guard. Seeing both entries
            // guarantees the assertion log already contains both real worker holds.
            waiter_progress.fetch_add(1, Ordering::SeqCst);
            waiter_entered.fetch_add(1, Ordering::SeqCst);
        }
        while !wait_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        {
            let mut record = wait_log.lock().unwrap();
            record.push(format!("wait:release:cancelled={}", ctx.cancelled()));
            waiter_progress.fetch_add(1, Ordering::SeqCst);
        }
        ctx.reply(json!({"held": true}));
        Ok(())
    });
    programs.install(ProgramSpec::new(71, limits.clone()).entry(EntrySpec {
        name: "hold".to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(8).unwrap()),
        default: ProgramPolicy::Parallel,
        rights: Rights::ALL,
        body: Body::Thread(waiter),
    }));
    let target_log = log.clone();
    let target_results = target_status.clone();
    let target = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        target_log.lock().unwrap().push("target:ran".to_owned());
        let status = match ctx.act(Action::Click { x: 12, y: 13 }) {
            Ok(status) => format!("{status:?}"),
            Err(error) => format!("{error:?}"),
        };
        target_results.lock().unwrap().push(format!("target:{status}"));
        let _ = ctx.reply(json!({"ok": true}));
        Ok(())
    });
    programs.install(ProgramSpec::new(41, limits).entry(EntrySpec {
        name: "target".to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(8).unwrap()),
        default: ProgramPolicy::Parallel,
        rights: Rights::ALL,
        body: Body::Thread(target),
    }));

    let mut macro_call = direct_trigger(Some(0), 30, None, "unused-call", "auto", 20, all_rights());
    macro_call["source"] = json!({"kind": "signal", "signal": {"name": "relay-to-macro"}});
    let mut macro_signal = direct_trigger(Some(1), 31, None, "unused-signal", "auto", 20, all_rights());
    macro_signal["source"] = json!({"kind": "signal", "signal": {"name": "relay-to-macro"}});
    let config = host_config(vec![macro_call, macro_signal]);
    let mut rig = Rig::start_with_programs(&config, vec![], programs);
    let macro_call_handle = rig.handle("T1");
    let macro_signal_handle = rig.handle("T2");
    let empty_effects = json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false});
    let call_def = macro_def(
        "30", 1, json!([]), "bool",
        json!([
            {"id": "hold", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "71", "function": "hold", "args": []}},
            {"id": "relay", "after": ["hold"], "rights": ["run", "signal"], "body": {"kind": "program", "program": "41", "function": "target", "args": []}},
            {"id": "ret", "after": ["relay"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["run", "signal"]), empty_effects.clone(),
    );
    let signal_def = macro_def(
        "31", 1, json!([]), "bool",
        json!([
            {"id": "hold", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "71", "function": "hold", "args": []}},
            {"id": "relay", "after": ["hold"], "rights": ["signal"], "body": {"kind": "signal", "route": "orders", "payload": {"go": true}}},
            {"id": "ret", "after": ["relay"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["run", "signal"]), empty_effects,
    );
    publish(&mut rig, &call_def, &[macro_call_handle]);
    publish(&mut rig, &signal_def, &[macro_signal_handle]);

    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Program;
    parent_cfg.target.program = Some(ProgramRef { id: 70, version: None, function: "run".to_owned() });
    parent_cfg.limits.max_fires = Some(20);
    parent_cfg.limits.expires_at_us = Some(LATE);
    parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("P", 2, Ring::Reactor, Rights::ALL, parent_cfg);
    let mut wait_cfg = TriggerConfig::default();
    wait_cfg.source.kind = SourceKind::Signal;
    wait_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
    wait_cfg.source.call_only = Some(true);
    wait_cfg.target.kind = TargetKind::Program;
    wait_cfg.target.program = Some(ProgramRef { id: 71, version: None, function: "hold".to_owned() });
    wait_cfg.limits.max_fires = Some(20);
    wait_cfg.limits.expires_at_us = Some(LATE);
    wait_cfg.lifecycle.renew_mode = RenewMode::Auto;
    // Both Macro invocations make their first host-routed call before either can finish.
    wait_cfg.schedule.max_inflight = Some(2);
    rig.register_manual("Wait", 3, Ring::Reactor, Rights::ALL, wait_cfg);
    let mut q_call_cfg = TriggerConfig::default();
    q_call_cfg.source.kind = SourceKind::Signal;
    q_call_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
    q_call_cfg.source.call_only = Some(true);
    q_call_cfg.target.kind = TargetKind::Program;
    q_call_cfg.target.program = Some(ProgramRef { id: 41, version: None, function: "target".to_owned() });
    q_call_cfg.limits.max_fires = Some(20);
    q_call_cfg.limits.expires_at_us = Some(LATE);
    q_call_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("QCall", 4, Ring::Reactor, Rights::ALL, q_call_cfg);
    let mut q_signal_cfg = TriggerConfig::default();
    q_signal_cfg.source.kind = SourceKind::Signal;
    q_signal_cfg.source.signal = Some(SignalSpec { name: "orders".to_owned() });
    q_signal_cfg.target.kind = TargetKind::Program;
    q_signal_cfg.target.program = Some(ProgramRef { id: 41, version: None, function: "target".to_owned() });
    q_signal_cfg.limits.max_fires = Some(20);
    q_signal_cfg.limits.expires_at_us = Some(LATE);
    q_signal_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("QSig", 5, Ring::Reactor, Rights::ALL, q_signal_cfg);
    let q_signal = rig.handle("QSig");
    let q_signal_target = rig.host.kernel().target(q_signal).expect("QSig has a callable Program target");
    assert!(rig.host.kernel_mut().set_call_grant(macro_signal_handle, q_signal_target, true), "the tainted Macro is authorized to reach the named Program subscriber, so a post-deadline refusal is genuinely on inherited evidence");

    let captured_us = rig.now;
    let fresh = Arc::new(StoredFrame {
        id: 1,
        width: 32,
        height: 32,
        pixels: vec![7; 32 * 32 * 4],
        encoded: false,
        captured_us,
        sequence: 1,
        scene: rig.host.scene().epoch,
        geometry: Roi::new(0, 0, 32, 32).unwrap(),
    });
    rig.host.frames().publish_in_scene(fresh, rig.host.scene().generation);
    assert_eq!(rig.start_delivery("go"), 1, "the tainted Program starts");
    let deadline = captured_us + 1_000 * MS;
    let wall = Instant::now() + Duration::from_secs(20);
    while wait_entered.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < wall, "both Macro first steps did not reach the holding Program");
        assert!(rig.now < deadline, "the first Macro relay must start before the inherited deadline");
        let seen = log_progress.load(Ordering::SeqCst);
        // Host pumps are needed to carry the parent's worker request into the
        // two Macro starts, so advance the injected clock one normal Rig tick.
        rig.step();
        // A tick woke real workers (parent read, signal fan-out, Pool long
        // threads). Give them bounded real time to publish atomic progress
        // before consuming another millisecond of the inherited validity window.
        // The grace is part of the original wall budget and stops as soon as a
        // worker makes progress; OS scheduling alone must not race the deadline.
        // Only atomics are polled here; the assertion log is locked after exit.
        let grace_until = (Instant::now() + Duration::from_millis(10)).min(wall);
        loop {
            if wait_entered.load(Ordering::SeqCst) >= 2
                || log_progress.load(Ordering::SeqCst) > seen
                || Instant::now() >= grace_until
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let before = log.lock().unwrap().clone();
    assert!(before.iter().any(|line| line == "parent:read"), "parent read frame evidence: {before:?}");
    assert!(before.iter().any(|line| line == "parent:signal:2"), "both Macro subscribers received the tainted Program signal: {before:?}");
    assert_eq!(before.iter().filter(|line| line.as_str() == "wait:enter").count(), 2, "Macro's inherited evidence reached its first Program call child: {before:?}");
    assert!(target_status.lock().unwrap().is_empty(), "the post-deadline target has not run yet");

    // Let both Macro invocations finish their first relay, then advance past the
    // parent's capture deadline before they execute their second relay steps.
    rig.now = deadline + 1;
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.events("macro.finished").len() < 2 {
        assert!(Instant::now() < wall, "the Macro invocations did not settle after the inherited deadline");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let after = log.lock().unwrap().clone();
    assert_eq!(after.iter().filter(|line| line.as_str() == "wait:release:cancelled=false").count(), 2, "the pre-deadline first-step children really ran and returned: {after:?}");
    assert!(!after.iter().any(|line| line == "target:ran"), "neither Macro call nor Macro signal reached the fresh target after D: {after:?}");
    assert!(target_status.lock().unwrap().is_empty(), "the fresh target recorded no action status: {:?}", target_status.lock().unwrap());
    assert_eq!(rig.host.kernel().state(q_signal).map_or(0, |state| state.fires()), 0, "the named signal subscriber never ran");
    assert!(rig.acts().is_empty(), "no post-deadline device click was dispatched");
    let finished = rig.events("macro.finished");
    for event in &finished {
        assert_eq!(event.data["kind"], "failed", "the stale relay must fail the Macro invocation: {}", event.data);
        assert!(event.data.to_string().contains("stale_frame_evidence"), "the failure names inherited evidence expiry: {}", event.data);
    }
    rig.host.shutdown();
}

#[test]
fn llm_child_start_keeps_inherited_program_evidence_at_minimum() {
    use hyperreactor_kernel::media::frame::StoredFrame;
    use hyperreactor_kernel::roi::Roi;
    use std::time::Instant;

    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let llm_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let body_log = log.clone();
    let body_llm = llm_cell.clone();
    let mut programs = ProgramRegistry::new();
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        if ctx.latest_frame().is_none() {
            return Err("the tainted Program could not read the fresh latest frame".to_owned());
        }
        body_log.lock().unwrap().push("parent:read".to_owned());
        let llm = body_llm.lock().unwrap().expect("LLM Trigger register was stored");
        let ticket = ctx.call(llm, json!({"question": "keep the inherited frame bounds"})).map_err(|error| format!("{error:?}"))?;
        body_log.lock().unwrap().push("parent:called".to_owned());
        let answer = ctx.wait_call(ticket);
        body_log.lock().unwrap().push(format!("parent:reply:{answer:?}"));
        Ok(())
    });
    programs.install(ProgramSpec::new(72, limits).entry(EntrySpec {
        name: "ask".to_owned(),
        access: Access::Concurrent(NonZeroUsize::new(4).unwrap()),
        default: ProgramPolicy::Parallel,
        rights: Rights::ALL,
        body: Body::Thread(parent),
    }));

    // A real model target: the only source modification is making it a
    // callable wildcard Signal endpoint so the Program can direct-call it.
    let mut llm_json = publisher(0, "reactor", "unused-llm-channel");
    llm_json["source"] = json!({"kind": "signal", "signal": {"name": "*"}, "call_only": true});
    let config = host_config(vec![llm_json]);
    let scripts = vec![vec![Step::Wait(Duration::from_secs(2)), done()]];
    let mut rig = Rig::start_with_programs(&config, scripts, programs);
    let llm = rig.handle("T1");
    *llm_cell.lock().unwrap() = Some(llm);
    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(hyperreactor_kernel::contract::config::ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Program;
    parent_cfg.target.program = Some(ProgramRef { id: 72, version: None, function: "ask".to_owned() });
    parent_cfg.limits.max_fires = Some(20);
    parent_cfg.limits.expires_at_us = Some(LATE);
    parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("InheritedLLM", 1, Ring::Reactor, Rights::ALL, parent_cfg);

    let captured_us = rig.now;
    let fresh = Arc::new(StoredFrame {
        id: 1,
        width: 32,
        height: 32,
        pixels: vec![9; 32 * 32 * 4],
        encoded: false,
        captured_us,
        sequence: 1,
        scene: rig.host.scene().epoch,
        geometry: Roi::new(0, 0, 32, 32).unwrap(),
    });
    rig.host.frames().publish_in_scene(fresh, rig.host.scene().generation);
    assert_eq!(rig.start_delivery("go"), 1, "the tainted Program starts");

    let wall = Instant::now() + Duration::from_secs(20);
    while !rig.host.rounds().iter().any(|round| round.source == llm) {
        assert!(Instant::now() < wall, "the inherited-evidence LLM round did not start");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let log_seen = log.lock().unwrap().clone();
    assert!(log_seen.iter().any(|line| line == "parent:read"), "parent read the frame: {log_seen:?}");
    assert!(log_seen.iter().any(|line| line == "parent:called"), "the live tainted parent was allowed to call the LLM before D: {log_seen:?}");
    let llm_round = rig.host.rounds().iter().find(|round| round.source == llm).expect("the real LLM round is active");
    assert_eq!(llm_round.evidence_us, Some(captured_us), "llm::start must not erase the inherited earliest anchor");
    assert_eq!(llm_round.evidence_deadline_us, Some(captured_us + 1_000 * MS), "llm::start must not erase the inherited hard deadline");
    assert_eq!(llm_round.action_deadline_us(), Some(captured_us + 1_000 * MS), "the active model round still exposes the inherited absolute deadline");
    rig.host.shutdown();
}

#[test]
fn validity_only_macro_without_evidence_still_calls_and_signals_after_expiry() {
    use hyperreactor_kernel::{contract::config::ExternalSpec, tools::Action};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let gate = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let mut programs = ProgramRegistry::new();
    let root_log = log.clone();
    let root = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        let delivered = ctx.signal("relay-validity-macro", json!({"go": true})).map_err(|error| format!("{error:?}"))?;
        root_log.lock().unwrap().push(format!("root:signal:{delivered}"));
        Ok(())
    });
    programs.install(ProgramSpec::new(70, limits.clone()).entry(EntrySpec {
        name: "run".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(root),
    }));
    let wait_log = log.clone();
    let wait_gate = gate.clone();
    let waiter = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        wait_log.lock().unwrap().push("wait:enter".to_owned());
        while !wait_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        wait_log.lock().unwrap().push("wait:release".to_owned());
        ctx.reply(json!({"released": true}));
        Ok(())
    });
    programs.install(ProgramSpec::new(71, limits.clone()).entry(EntrySpec {
        name: "hold".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(waiter),
    }));
    let target_log = log.clone();
    let target = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        let status = ctx.act(Action::Click { x: 17, y: 18 }).map_err(|error| format!("{error:?}"))?;
        target_log.lock().unwrap().push(format!("target:{status:?}"));
        let _ = ctx.reply(json!({"ok": true}));
        Ok(())
    });
    programs.install(ProgramSpec::new(41, limits).entry(EntrySpec {
        name: "target".to_owned(), access: Access::Concurrent(NonZeroUsize::new(8).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(target),
    }));

    let mut macro_json = direct_trigger(Some(0), 30, None, "unused-validity", "auto", 20, all_rights());
    macro_json["source"] = json!({"kind": "signal", "signal": {"name": "relay-validity-macro"}});
    macro_json["validity"] = json!({"max_age_ms": 50});
    let config = host_config(vec![macro_json]);
    let mut rig = Rig::start_with_programs(&config, vec![], programs);
    let macro_handle = rig.handle("T1");
    let def = macro_def(
        "30", 1, json!([]), "bool",
        json!([
            {"id": "hold", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "71", "function": "hold", "args": []}},
            {"id": "call", "after": ["hold"], "rights": ["run", "signal"], "body": {"kind": "program", "program": "41", "function": "target", "args": []}},
            {"id": "sig", "after": ["call"], "rights": ["signal"], "body": {"kind": "signal", "route": "orders", "payload": {"go": true}}},
            {"id": "ret", "after": ["sig"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["run", "signal"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
    );
    publish(&mut rig, &def, &[macro_handle]);
    let mut root_cfg = TriggerConfig::default();
    root_cfg.source.kind = SourceKind::External;
    root_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
    root_cfg.target.kind = TargetKind::Program;
    root_cfg.target.program = Some(ProgramRef { id: 70, version: None, function: "run".to_owned() });
    root_cfg.limits.max_fires = Some(20);
    root_cfg.limits.expires_at_us = Some(LATE);
    root_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Root", 1, Ring::Reactor, Rights::ALL, root_cfg);
    let mut wait_cfg = TriggerConfig::default();
    wait_cfg.source.kind = SourceKind::Signal;
    wait_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
    wait_cfg.source.call_only = Some(true);
    wait_cfg.target.kind = TargetKind::Program;
    wait_cfg.target.program = Some(ProgramRef { id: 71, version: None, function: "hold".to_owned() });
    wait_cfg.limits.max_fires = Some(20);
    wait_cfg.limits.expires_at_us = Some(LATE);
    wait_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Wait", 2, Ring::Reactor, Rights::ALL, wait_cfg);
    let mut q_call_cfg = TriggerConfig::default();
    q_call_cfg.source.kind = SourceKind::Signal;
    q_call_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
    q_call_cfg.source.call_only = Some(true);
    q_call_cfg.target.kind = TargetKind::Program;
    q_call_cfg.target.program = Some(ProgramRef { id: 41, version: None, function: "target".to_owned() });
    q_call_cfg.limits.max_fires = Some(20);
    q_call_cfg.limits.expires_at_us = Some(LATE);
    q_call_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("QCall", 3, Ring::Reactor, Rights::ALL, q_call_cfg);
    let mut q_signal_cfg = TriggerConfig::default();
    q_signal_cfg.source.kind = SourceKind::Signal;
    q_signal_cfg.source.signal = Some(SignalSpec { name: "orders".to_owned() });
    q_signal_cfg.target.kind = TargetKind::Program;
    q_signal_cfg.target.program = Some(ProgramRef { id: 41, version: None, function: "target".to_owned() });
    q_signal_cfg.limits.max_fires = Some(20);
    q_signal_cfg.limits.expires_at_us = Some(LATE);
    q_signal_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("QSig", 4, Ring::Reactor, Rights::ALL, q_signal_cfg);
    let q_signal = rig.handle("QSig");
    let q_signal_target = rig.host.kernel().target(q_signal).expect("QSig has a callable Program target");
    assert!(rig.host.kernel_mut().set_call_grant(macro_handle, q_signal_target, true), "the no-evidence Macro is authorized to send its named positive-control signal");

    let started_at = rig.now;
    assert_eq!(rig.start_delivery("go"), 1, "the evidence-free root Program starts");
    let deadline = started_at + 50 * MS;
    let wall = Instant::now() + Duration::from_secs(20);
    while log.lock().unwrap().iter().filter(|line| line.as_str() == "wait:enter").count() < 1 {
        assert!(Instant::now() < wall, "the Macro first step did not reach the holding Program");
        assert!(rig.now < deadline, "the first Macro call must be admitted before validity expiry");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(log.lock().unwrap().iter().any(|line| line.as_str() == "root:signal:1"), "the ordinary evidence-free Program signal reached the Macro: {:?}", log.lock().unwrap());
    // The Macro direct round has validity but no frame evidence. Let validity
    // elapse while its first ordinary call child is held; its later ordinary
    // program call and named signal must not be mislabelled stale_frame_evidence.
    rig.now = deadline + 1;
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.events("macro.finished").len() < 1 {
        assert!(Instant::now() < wall, "the evidence-free Macro did not finish after validity elapsed");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["kind"], "returned", "validity alone is not frame-taint refusal: {}", finished[0].data);
    // macro.finished is synchronous with the Macro runner returning, but the
    // named-signal subscriber is an ordinary asynchronously scheduled Program
    // child. Keep the same bounded wall wait until both accepted target bodies
    // have logged their applied clicks; do not turn an in-flight subscriber
    // into a false missing-delivery failure or relax the exact count below.
    let wall = Instant::now() + Duration::from_secs(20);
    while log.lock().unwrap().iter().filter(|line| line.starts_with("target:")).count() < 2
        || rig.acts().len() < 2
    {
        assert!(Instant::now() < wall, "the later ordinary call and named-signal subscriber did not both complete after the Macro returned: {:?}; acts={}", log.lock().unwrap(), rig.acts().len());
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let seen = log.lock().unwrap().clone();
    assert!(seen.iter().any(|line| line.as_str() == "wait:release"), "the pre-expiry call child returned: {seen:?}");
    assert_eq!(seen.iter().filter(|line| line.starts_with("target:")).count(), 2, "both the later ordinary call and named signal reached the healthy Program: {seen:?}");
    assert_eq!(rig.acts().len(), 2, "both positive-control clicks applied after validity elapsed without frame evidence");
    assert!(rig.events("intent.refused").is_empty(), "{:?}", rig.events("intent.refused"));
    rig.host.shutdown();
}

#[test]
fn inherited_macro_effect_after_scene_move_is_refused_before_dispatch() {
    use hyperreactor_kernel::{
        adapter::{self, DeviceMessage},
        contract::config::ExternalSpec,
        media::frame::StoredFrame,
        roi::Roi,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let gate = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let mut programs = ProgramRegistry::new();
    let parent_log = log.clone();
    let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        if ctx.latest_frame().is_none() {
            return Err("the G1 Program could not read the fresh latest frame".to_owned());
        }
        parent_log.lock().unwrap().push("parent:read-g1".to_owned());
        let delivered = ctx.signal("relay-effect", json!({"go": true})).map_err(|error| format!("{error:?}"))?;
        parent_log.lock().unwrap().push(format!("parent:signal:{delivered}"));
        Ok(())
    });
    programs.install(ProgramSpec::new(73, limits.clone()).entry(EntrySpec {
        name: "run".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(parent),
    }));
    let wait_log = log.clone();
    let wait_gate = gate.clone();
    let waiter = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        wait_log.lock().unwrap().push("wait:enter".to_owned());
        while !wait_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
            std::thread::sleep(Duration::from_millis(1));
        }
        wait_log.lock().unwrap().push("wait:release".to_owned());
        ctx.reply(json!({"released": true}));
        Ok(())
    });
    programs.install(ProgramSpec::new(74, limits).entry(EntrySpec {
        name: "hold".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(waiter),
    }));

    let mut macro_json = direct_trigger(Some(0), 32, None, "unused-effect", "auto", 20, all_rights());
    macro_json["source"] = json!({"kind": "signal", "signal": {"name": "relay-effect"}});
    let config = host_config(vec![macro_json]);
    let mut rig = Rig::start_with_programs(&config, vec![], programs);
    let macro_handle = rig.handle("T1");
    let def = macro_def(
        "32", 1, json!([]), "bool",
        json!([
            {"id": "hold", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "74", "function": "hold", "args": []}},
            {"id": "click", "after": ["hold"], "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": 31, "y": 32}, "resources": ["hid"], "high_risk": false}},
            {"id": "ret", "after": ["click"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["run", "signal", "hid"]),
        json!({"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
    );
    publish(&mut rig, &def, &[macro_handle]);
    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Program;
    parent_cfg.target.program = Some(ProgramRef { id: 73, version: None, function: "run".to_owned() });
    parent_cfg.limits.max_fires = Some(20);
    parent_cfg.limits.expires_at_us = Some(LATE);
    parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Parent", 1, Ring::Reactor, Rights::ALL, parent_cfg);
    let mut wait_cfg = TriggerConfig::default();
    wait_cfg.source.kind = SourceKind::Signal;
    wait_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
    wait_cfg.source.call_only = Some(true);
    wait_cfg.target.kind = TargetKind::Program;
    wait_cfg.target.program = Some(ProgramRef { id: 74, version: None, function: "hold".to_owned() });
    wait_cfg.limits.max_fires = Some(20);
    wait_cfg.limits.expires_at_us = Some(LATE);
    wait_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Wait", 2, Ring::Reactor, Rights::ALL, wait_cfg);

    let captured_us = rig.now;
    let old_gen = rig.host.scene().generation;
    let old_epoch = rig.host.scene().epoch;
    assert_eq!(old_gen, 1, "the fixture starts in the first scene generation");
    let fresh = Arc::new(StoredFrame {
        id: 1, width: 32, height: 32, pixels: vec![11; 32 * 32 * 4], encoded: false,
        captured_us, sequence: 1, scene: old_epoch, geometry: Roi::new(0, 0, 32, 32).unwrap(),
    });
    rig.host.frames().publish_in_scene(fresh, old_gen);
    assert_eq!(rig.start_delivery("go"), 1, "the G1-reading Program starts");
    let deadline = captured_us + 1_000 * MS;
    let wall = Instant::now() + Duration::from_secs(20);
    while log.lock().unwrap().iter().filter(|line| line.as_str() == "wait:enter").count() < 1 {
        assert!(Instant::now() < wall, "the inherited-evidence Macro did not start its holding child");
        assert!(rig.now < deadline, "the Macro first call runs before the inherited time deadline");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(log.lock().unwrap().iter().any(|line| line.as_str() == "parent:read-g1"), "{:?}", log.lock().unwrap());
    assert!(log.lock().unwrap().iter().any(|line| line.as_str() == "parent:signal:1"), "the G1 Program started the Macro while live: {:?}", log.lock().unwrap());
    assert!(rig.acts().is_empty(), "the effect step has not run while its first child is held");

    // Observe a new epoch/generation from the device while the inherited
    // deadline is still comfortably live, then release the held first child.
    rig.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(old_epoch + 1),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/after-g1"}),
    }));
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.host.scene().generation == old_gen {
        assert!(Instant::now() < wall, "the host did not observe the new scene generation");
        assert!(rig.now < deadline, "the generation move must be observed before the time deadline");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.host.scene().generation, old_gen + 1);
    assert!(rig.now < deadline, "the post-move effect is evaluated before the inherited absolute deadline");
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.events("macro.finished").len() < 1 {
        assert!(Instant::now() < wall, "the scene-stale Macro invocation did not settle");
        assert!(rig.now < deadline, "settlement occurs while the time deadline is still live");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["kind"], "failed", "the stale generation Macro effect fails: {}", finished[0].data);
    assert!(finished[0].data.to_string().contains("stale_frame_evidence"), "the concrete refusal names inherited evidence: {}", finished[0].data);
    assert!(log.lock().unwrap().iter().any(|line| line.as_str() == "wait:release"), "the first inherited call child really returned before the effect step");
    assert!(rig.acts().is_empty(), "no click is dispatched in G2 from a Macro carrying G1 inherited evidence");
    assert!(rig.events("effect.queued").iter().all(|event| event.data["op"] != json!("click")), "the rejected effect step creates no queued click either");
}

#[test]
fn inherited_macro_effect_queued_before_scene_move_expires_before_dispatch() {
    use hyperreactor_kernel::{
        adapter::{self, DeviceMessage},
        contract::config::ExternalSpec,
        media::frame::StoredFrame,
        roi::Roi,
    };
    use std::time::Instant;

    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let body_log = log.clone();
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let mut programs = ProgramRegistry::new();
    let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        if ctx.latest_frame().is_none() {
            return Err("the G1 Program could not read the fresh latest frame".to_owned());
        }
        body_log.lock().unwrap().push("parent:read-g1".to_owned());
        let delivered = ctx.signal("relay-expire", json!({"go": true})).map_err(|error| format!("{error:?}"))?;
        body_log.lock().unwrap().push(format!("parent:signal:{delivered}"));
        Ok(())
    });
    programs.install(ProgramSpec::new(75, limits).entry(EntrySpec {
        name: "run".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(parent),
    }));

    // The first Macro has no inherited evidence; its click is sent to the
    // device and deliberately held there, keeping the shared hid lane busy.
    // The second Macro has G1 inherited evidence from Parent; its click queues
    // in that lane and must expire when the host observes G2, even though its
    // tools round targets Macro (program_id == None) and the time deadline is live.
    let holder_json = direct_trigger(Some(0), 34, None, "hold-go", "auto", 20, all_rights());
    let mut relay_json = direct_trigger(Some(1), 33, None, "unused-expire", "auto", 20, all_rights());
    relay_json["source"] = json!({"kind": "signal", "signal": {"name": "relay-expire"}});
    let config = host_config(vec![holder_json, relay_json]);
    let mut rig = Rig::start_with_programs(&config, vec![], programs);
    let holder_macro = rig.handle("T1");
    let relay_macro = rig.handle("T2");
    publish(&mut rig, &click_def("34", 1, 5, 6), &[holder_macro]);
    publish(&mut rig, &click_def("33", 1, 41, 42), &[relay_macro]);
    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Program;
    parent_cfg.target.program = Some(ProgramRef { id: 75, version: None, function: "run".to_owned() });
    parent_cfg.limits.max_fires = Some(20);
    parent_cfg.limits.expires_at_us = Some(LATE);
    parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Parent", 2, Ring::Reactor, Rights::ALL, parent_cfg);

    rig.device.hold_acts(true);
    assert_eq!(rig.start_delivery("hold-go"), 1, "the independent holder Macro starts");
    assert!(rig.until(|rig| rig.device.held() >= 1), "the holder click reaches the device and is held awaiting its receipt");
    assert_eq!(rig.acts().len(), 1, "only the holder's click has reached the device");
    assert_eq!(rig.device.held(), 1);
    assert_eq!(rig.events("macro.invoked").len(), 1, "the holder Macro is still in flight");

    let old_gen = rig.host.scene().generation;
    let old_epoch = rig.host.scene().epoch;
    let captured_us = rig.now;
    let deadline = captured_us + 1_000 * MS;
    let fresh = Arc::new(StoredFrame {
        id: 1, width: 32, height: 32, pixels: vec![13; 32 * 32 * 4], encoded: false,
        captured_us, sequence: 1, scene: old_epoch, geometry: Roi::new(0, 0, 32, 32).unwrap(),
    });
    rig.host.frames().publish_in_scene(fresh, old_gen);
    assert_eq!(rig.start_delivery("go"), 1, "the G1-reading Parent starts");
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.events("macro.invoked").len() < 2
        || rig.events_of(EventKind::EffectQueued).len() < 2
    {
        assert!(Instant::now() < wall, "the inherited-evidence Macro did not queue its click behind the held hid lane");
        assert!(rig.now < deadline);
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let seen = log.lock().unwrap().clone();
    assert!(seen.iter().any(|line| line.as_str() == "parent:read-g1"), "{seen:?}");
    assert!(seen.iter().any(|line| line.as_str() == "parent:signal:1"), "the G1 Program delivered to the relay Macro: {seen:?}");
    assert_eq!(rig.events("macro.invoked").len(), 2, "both Macros are in flight");
    assert_eq!(rig.events("macro.finished").len(), 0, "neither Macro is terminal while the holder receipt is held");
    assert_eq!(rig.acts().len(), 1, "the inherited-evidence click is still kernel-queued, not dispatched");
    assert_eq!(rig.device.held(), 1, "only the independent holder occupies the device");

    rig.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene,
        epoch: Some(old_epoch + 1),
        revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/after-queued-g1"}),
    }));
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.host.scene().generation == old_gen {
        assert!(Instant::now() < wall, "the host did not observe G2 while the queued click was held");
        assert!(rig.now < deadline, "G2 arrives before the inherited time deadline");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.host.scene().generation, old_gen + 1);
    assert_eq!(rig.acts().len(), 1, "G2 is observed before the queued click has reached the device");
    assert_eq!(rig.device.held(), 1);
    assert!(rig.now < deadline, "the queued click still has time validity but no G1 scene validity");

    // The independent holder now receives a normal device receipt. Releasing
    // the hid lane must not let the G1-derived queued click start in G2.
    rig.device.start_acts();
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.events("macro.finished").len() < 2 {
        assert!(Instant::now() < wall, "the holder and expired relay did not settle after the hid lane released");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = rig.events("macro.finished");
    let holder = finished.iter().find(|event| event.data["direct"] == true && event.data["id"] == "34").expect("holder result");
    assert_eq!(holder.data["kind"], "returned", "the independent no-evidence holder applied normally: {}", holder.data);
    let relay = finished.iter().find(|event| event.data["direct"] == true && event.data["id"] == "33").expect("relay result");
    assert_eq!(relay.data["kind"], "failed", "the queued inherited-evidence effect terminates failed, not applied: {}", relay.data);
    assert!(relay.data.to_string().to_ascii_lowercase().contains("stale"), "the queued effect expiry is concrete and stale: {}", relay.data);
    assert_eq!(relay.data["derived_effect_ledger"]["applied"], 0, "no click from the relay was applied");
    assert_eq!(rig.acts().len(), 1, "after the lane is released, only the independent holder click ever reached the device");
    assert_eq!(rig.device.held(), 0, "the expired relay click never reached the held device queue");
    let rejected = rig.events_of(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1, "the kernel reports exactly one terminal rejection for the expired Macro effect: {rejected:?}");
    let rejected = &rejected[0];
    assert_eq!(rejected.trigger, Some(relay_macro), "the rejection belongs to the inherited-evidence relay Trigger");
    assert_eq!(rejected.data["effect_id"], json!(1));
    assert_eq!(rejected.data["op"], json!("click"));
    assert_eq!(rejected.data["invocation"], relay.data["invocation"], "the terminal event joins macro.finished by invocation");
    assert_eq!(rejected.data["origin"], json!("macro_step"));
    assert_eq!(rejected.data["root_round"], relay.data["root_round"]);
    assert_eq!(rejected.data["parent_round"], relay.data["parent_round"]);
    assert_eq!(rejected.data["reason"], json!("stale before dispatch"));
    assert!(rejected.data.to_string().to_ascii_lowercase().contains("stale"), "the kernel rejects the queued local effect as stale before dispatch");
    rig.host.shutdown();
}

#[test]
fn inherited_evidence_macro_model_step_after_scene_move_is_refused_before_request() {
    use hyperreactor_kernel::{
        adapter::{self, DeviceMessage},
        contract::config::ExternalSpec,
        media::frame::StoredFrame,
        roi::Roi,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let gate = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let limits = ProgramLimits {
        concurrency: NonZeroUsize::MAX,
        pending_per_trigger: NonZeroUsize::new(128).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    };
    let mut programs = ProgramRegistry::new();
    let parent_log = log.clone();
    let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        if ctx.latest_frame().is_none() { return Err("the G1 Program could not read the fresh latest frame".to_owned()); }
        parent_log.lock().unwrap().push("parent:read-g1".to_owned());
        let delivered = ctx.signal("relay-model-step", json!({"go": true})).map_err(|error| format!("{error:?}"))?;
        parent_log.lock().unwrap().push(format!("parent:signal:{delivered}"));
        Ok(())
    });
    programs.install(ProgramSpec::new(76, limits.clone()).entry(EntrySpec {
        name: "run".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(parent),
    }));
    let wait_log = log.clone();
    let wait_gate = gate.clone();
    let waiter = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
        wait_log.lock().unwrap().push("wait:enter".to_owned());
        while !wait_gate.load(Ordering::SeqCst) && !ctx.cancelled() { std::thread::sleep(Duration::from_millis(1)); }
        wait_log.lock().unwrap().push("wait:release".to_owned());
        ctx.reply(json!({"released": true}));
        Ok(())
    });
    programs.install(ProgramSpec::new(78, limits).entry(EntrySpec {
        name: "hold".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(waiter),
    }));

    let mut macro_json = direct_trigger(Some(0), 35, None, "unused-model-step", "auto", 20, all_rights());
    macro_json["source"] = json!({"kind": "signal", "signal": {"name": "relay-model-step"}});
    let config = host_config(vec![macro_json]);
    let mut rig = Rig::start_with_programs(&config, vec![], programs);
    let macro_handle = rig.handle("T1");
    let def = macro_def(
        "35", 1, json!([]), "text",
        json!([
            {"id": "hold", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "78", "function": "hold", "args": []}},
            {"id": "ask", "after": ["hold"], "rights": ["inference"], "output": {"name": "answer", "ty": "text"}, "body": {"kind": "model", "prompt": "answer after the G1 evidence", "effort": "low", "tools": [], "inputs": []}},
            {"id": "ret", "after": ["ask"], "rights": [], "body": {"kind": "return", "value": {"$step": "ask"}}}
        ]),
        json!(["run", "signal", "inference"]),
        json!({"actions": [], "resources": [], "max_effects": 0, "allow_high_risk": false}),
    );
    publish(&mut rig, &def, &[macro_handle]);
    let mut parent_cfg = TriggerConfig::default();
    parent_cfg.source.kind = SourceKind::External;
    parent_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
    parent_cfg.target.kind = TargetKind::Program;
    parent_cfg.target.program = Some(ProgramRef { id: 76, version: None, function: "run".to_owned() });
    parent_cfg.limits.max_fires = Some(20);
    parent_cfg.limits.expires_at_us = Some(LATE);
    parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Parent", 1, Ring::Reactor, Rights::ALL, parent_cfg);
    let mut wait_cfg = TriggerConfig::default();
    wait_cfg.source.kind = SourceKind::Signal;
    wait_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
    wait_cfg.source.call_only = Some(true);
    wait_cfg.target.kind = TargetKind::Program;
    wait_cfg.target.program = Some(ProgramRef { id: 78, version: None, function: "hold".to_owned() });
    wait_cfg.limits.max_fires = Some(20);
    wait_cfg.limits.expires_at_us = Some(LATE);
    wait_cfg.lifecycle.renew_mode = RenewMode::Auto;
    rig.register_manual("Wait", 2, Ring::Reactor, Rights::ALL, wait_cfg);

    let captured_us = rig.now;
    let deadline = captured_us + 1_000 * MS;
    let old_gen = rig.host.scene().generation;
    let old_epoch = rig.host.scene().epoch;
    let fresh = Arc::new(StoredFrame {
        id: 1, width: 32, height: 32, pixels: vec![23; 32 * 32 * 4], encoded: false,
        captured_us, sequence: 1, scene: old_epoch, geometry: Roi::new(0, 0, 32, 32).unwrap(),
    });
    rig.host.frames().publish_in_scene(fresh, old_gen);
    assert_eq!(rig.start_delivery("go"), 1, "the G1-reading Parent starts");
    let wall = Instant::now() + Duration::from_secs(20);
    while log.lock().unwrap().iter().filter(|line| line.as_str() == "wait:enter").count() < 1 {
        assert!(Instant::now() < wall, "the inherited-evidence Macro model step's first call did not start");
        assert!(rig.now < deadline);
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(log.lock().unwrap().iter().any(|line| line.as_str() == "parent:signal:1"), "{:?}", log.lock().unwrap());
    assert!(rig.transport.requests().is_empty(), "no external model request before the scene move");
    rig.device.push(DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Scene, epoch: Some(old_epoch + 1), revision: Some(2),
        data: json!({"type": "event", "kind": "scene", "url": "https://example.com/macro-model-after-g1"}),
    }));
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.host.scene().generation == old_gen {
        assert!(Instant::now() < wall, "the host did not observe the new generation before the Macro model step");
        assert!(rig.now < deadline);
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.host.scene().generation, old_gen + 1);
    assert!(rig.now < deadline, "generation movement, not elapsed time, expires this inherited Macro step");
    gate.store(true, Ordering::SeqCst);
    let wall = Instant::now() + Duration::from_secs(20);
    while rig.events("macro.finished").len() < 1 {
        assert!(Instant::now() < wall, "the Macro model step did not settle after the generation move");
        rig.step();
        std::thread::sleep(Duration::from_millis(1));
    }
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["kind"], "failed", "the stale inherited-evidence model step is rejected: {}", finished[0].data);
    assert!(finished[0].data.to_string().contains("stale_frame_evidence"), "the concrete reason is stale inherited evidence: {}", finished[0].data);
    assert!(rig.transport.requests().is_empty(), "no external inference request leaves the host for the stale inherited Macro model step");
    assert!(rig.host.llm_rounds().is_empty(), "no model round was opened by the rejected Macro step");
    assert!(log.lock().unwrap().iter().any(|line| line.as_str() == "wait:release"), "the pre-move first step really ran and returned before the rejected model step");
}

#[test]
fn inherited_macro_cleanup_releases_held_input_after_scene_move() {
    use hyperreactor_kernel::{
        adapter::{self, DeviceMessage, DeviceRequest, MouseButton, ReleaseRequest},
        contract::config::ExternalSpec,
        media::frame::StoredFrame,
        roi::Roi,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    // Both explicit lifts supported by the Macro parser must skip only the new
    // inherited-evidence refusal. A key_up is a normal Act, button_up uses the
    // adapter Release request; whichever was held in G1 must really be lifted
    // after the G2 move, without a host fallback release keeping the key down.
    for (down, up, text, hold_op) in [
        ("hold_key", "key_up", "Shift", ActOp::HoldKey),
        ("hold_button", "button_up", "left", ActOp::HoldButton),
    ] {
        let gate = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let limits = ProgramLimits {
            concurrency: NonZeroUsize::MAX,
            pending_per_trigger: NonZeroUsize::new(128).unwrap(),
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
        };
        let mut programs = ProgramRegistry::new();
        let parent_log = log.clone();
        let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
            if ctx.latest_frame().is_none() { return Err("the G1 Program could not read the fresh latest frame".to_owned()); }
            parent_log.lock().unwrap().push("parent:read-g1".to_owned());
            let delivered = ctx.signal("relay-release-cleanup", json!({"go": true})).map_err(|error| format!("{error:?}"))?;
            parent_log.lock().unwrap().push(format!("parent:signal:{delivered}"));
            Ok(())
        });
        programs.install(ProgramSpec::new(76, limits.clone()).entry(EntrySpec {
            name: "run".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(parent),
        }));
        let wait_log = log.clone();
        let wait_gate = gate.clone();
        let waiter = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
            wait_log.lock().unwrap().push("wait:enter".to_owned());
            while !wait_gate.load(Ordering::SeqCst) && !ctx.cancelled() { std::thread::sleep(Duration::from_millis(1)); }
            wait_log.lock().unwrap().push("wait:release".to_owned());
            ctx.reply(json!({"released": true}));
            Ok(())
        });
        programs.install(ProgramSpec::new(78, limits).entry(EntrySpec {
            name: "hold".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(waiter),
        }));

        let mut macro_json = direct_trigger(Some(0), 36, None, "unused-release-cleanup", "auto", 20, all_rights());
        macro_json["source"] = json!({"kind": "signal", "signal": {"name": "relay-release-cleanup"}});
        let config = host_config(vec![macro_json]);
        let mut rig = Rig::start_with_programs(&config, vec![], programs);
        let macro_handle = rig.handle("T1");
        let def = macro_def(
            "36", 1, json!([]), "bool",
            json!([
                {"id": "down", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": down, "args": {"text": text}, "resources": ["hid"], "high_risk": true}},
                {"id": "suspend", "after": ["down"], "rights": ["run", "signal"], "body": {"kind": "program", "program": "78", "function": "hold", "args": []}},
                {"id": "lift", "after": ["suspend"], "rights": ["hid"], "body": {"kind": "effect", "op": up, "args": {"text": text}, "resources": ["hid"], "high_risk": true}},
                {"id": "ret", "after": ["lift"], "rights": [], "body": {"kind": "return", "value": true}}
            ]),
            json!(["run", "signal", "hid"]),
            json!({"actions": [down, up], "resources": ["hid"], "max_effects": 2, "allow_high_risk": true}),
        );
        publish(&mut rig, &def, &[macro_handle]);
        let mut parent_cfg = TriggerConfig::default();
        parent_cfg.source.kind = SourceKind::External;
        parent_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
        parent_cfg.target.kind = TargetKind::Program;
        parent_cfg.target.program = Some(ProgramRef { id: 76, version: None, function: "run".to_owned() });
        parent_cfg.limits.max_fires = Some(20);
        parent_cfg.limits.expires_at_us = Some(LATE);
        parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
        rig.register_manual("Parent", 1, Ring::Reactor, Rights::ALL, parent_cfg);
        let mut wait_cfg = TriggerConfig::default();
        wait_cfg.source.kind = SourceKind::Signal;
        wait_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
        wait_cfg.source.call_only = Some(true);
        wait_cfg.target.kind = TargetKind::Program;
        wait_cfg.target.program = Some(ProgramRef { id: 78, version: None, function: "hold".to_owned() });
        wait_cfg.limits.max_fires = Some(20);
        wait_cfg.limits.expires_at_us = Some(LATE);
        wait_cfg.lifecycle.renew_mode = RenewMode::Auto;
        rig.register_manual("Wait", 2, Ring::Reactor, Rights::ALL, wait_cfg);

        let captured_us = rig.now;
        let deadline = captured_us + 1_000 * MS;
        let old_gen = rig.host.scene().generation;
        let old_epoch = rig.host.scene().epoch;
        let fresh = Arc::new(StoredFrame {
            id: 1, width: 32, height: 32, pixels: vec![29; 32 * 32 * 4], encoded: false,
            captured_us, sequence: 1, scene: old_epoch, geometry: Roi::new(0, 0, 32, 32).unwrap(),
        });
        rig.host.frames().publish_in_scene(fresh, old_gen);
        assert_eq!(rig.start_delivery("go"), 1, "the G1-reading Parent starts");
        let wall = Instant::now() + Duration::from_secs(20);
        while !rig.acts().iter().any(|act| act.op == hold_op)
            || !log.lock().unwrap().iter().any(|line| line.as_str() == "wait:enter")
        {
            assert!(Instant::now() < wall, "the inherited-evidence Macro did not apply {down} before {up}: {:?}", rig.acts());
            assert!(rig.now < deadline, "the hold and its first-step receipt must settle before the inherited deadline");
            rig.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(rig.now < deadline);
        assert_eq!(rig.acts().iter().filter(|act| act.op == hold_op).count(), 1, "the hold reached the real device once");
        assert!(rig.device.requests().iter().all(|(_, request, _)| !matches!(request, DeviceRequest::Release(_))), "no release before the explicit lift");
        assert!(rig.events("input.released").is_empty());

        rig.device.push(DeviceMessage::Event(adapter::Event {
            kind: adapter::EventKind::Scene, epoch: Some(old_epoch + 1), revision: Some(2),
            data: json!({"type": "event", "kind": "scene", "url": "https://example.com/cleanup-after-g1"}),
        }));
        let wall = Instant::now() + Duration::from_secs(20);
        while rig.host.scene().generation == old_gen {
            assert!(Instant::now() < wall, "the host did not observe G2 while the held input awaited explicit cleanup");
            assert!(rig.now < deadline, "G2 must be observed before the inherited time deadline");
            rig.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(rig.host.scene().generation, old_gen + 1);
        assert!(rig.now < deadline, "the {up} step is evaluated after G2 but before D");
        assert!(rig.device.requests().iter().all(|(_, request, _)| !matches!(request, DeviceRequest::Release(_))), "G2 alone must not lift the held input");
        gate.store(true, Ordering::SeqCst);
        let wall = Instant::now() + Duration::from_secs(20);
        while rig.events("macro.finished").len() < 1 {
            assert!(Instant::now() < wall, "the inherited Macro did not settle its explicit {up} cleanup");
            rig.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        let finished = rig.events("macro.finished");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].data["kind"], "returned", "the explicit {up} cleanup was not refused as stale: {}", finished[0].data);
        assert!(!finished[0].data.to_string().contains("stale_frame_evidence"), "cleanup skips only the new evidence refusal: {}", finished[0].data);
        assert_eq!(finished[0].data["derived_effect_ledger"]["queued"], 2, "hold and explicit lift both entered the real local effect lane");
        assert_eq!(finished[0].data["derived_effect_ledger"]["applied"], 2, "the explicit lift received a real applied receipt");
        assert!(rig.events("intent.refused").is_empty(), "{:?}", rig.events("intent.refused"));
        assert!(rig.events_of(EventKind::EffectRejected).is_empty(), "no kernel stale/rejected terminal for the cleanup");
        let requests = rig.device.requests();
        let releases: Vec<ReleaseRequest> = requests.into_iter().filter_map(|(_, request, _)| match request { DeviceRequest::Release(release) => Some(release), _ => None }).collect();
        if up == "key_up" {
            assert_eq!(rig.acts().iter().map(|act| act.op).collect::<Vec<_>>(), vec![ActOp::HoldKey, ActOp::KeyUp], "the real KeyUp act reaches the device after hold_key");
            assert!(releases.is_empty(), "an applied explicit key_up needs no host fallback release");
        } else {
            assert_eq!(rig.acts().iter().map(|act| act.op).collect::<Vec<_>>(), vec![ActOp::HoldButton], "hold_button was the only Act; button_up uses the adapter release request");
            assert_eq!(releases, vec![ReleaseRequest::buttons(&[MouseButton::Left])], "the real explicit button_up release reaches the adapter once");
        }
        assert!(rig.events("input.released").is_empty(), "only the explicit cleanup lifted the input; no host cleanup fallback was needed");
        let settled_requests = rig.device.requests().len();
        for _ in 0..8 { rig.step(); std::thread::sleep(Duration::from_millis(1)); }
        assert_eq!(rig.device.requests().len(), settled_requests, "no delayed fallback release after the applied explicit lift");
        assert!(rig.events("input.released").is_empty());
        rig.host.shutdown();
    }
}

#[test]
fn inherited_macro_output_cleanup_after_scene_move_is_not_refused() {
    use hyperreactor_kernel::{
        adapter::{self, DeviceMessage, DeviceRequest},
        contract::config::ExternalSpec,
        media::frame::StoredFrame,
        roi::Roi,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    for op in ["speak", "display", "announce", "capture"] {
        let payload = "cleanup after G2";
        let (step_rights, resources, args, expected_spoken, expected_displayed) = match op {
            "speak" => (json!(["tts"]), json!(["voice"]), json!({"text": payload}), vec![payload.to_owned()], Vec::<String>::new()),
            "display" => (json!(["hud"]), json!(["hud"]), json!({"text": payload}), Vec::<String>::new(), vec![payload.to_owned()]),
            "announce" => (json!(["tts", "hud"]), json!(["voice", "hud"]), json!({"text": payload}), vec![payload.to_owned()], vec![payload.to_owned()]),
            "capture" => (json!(["view"]), json!(["view"]), json!({}), Vec::<String>::new(), Vec::<String>::new()),
            _ => unreachable!("listed output cleanup op"),
        };
        // Macro validation requires required_rights to be exactly the union of
        // every step's declared rights. Suspend asks for run+signal; emit asks
        // for this op's real capabilities. Derive the union from those values
        // instead of hard-coding one superset across all four cleanup ops.
        let mut required_rights = vec!["run".to_owned(), "signal".to_owned()];
        required_rights.extend(
            step_rights
                .as_array()
                .expect("the cleanup step declares its capability rights as an array")
                .iter()
                .map(|right| right.as_str().expect("a Macro capability right string").to_owned()),
        );
        let required_rights = json!(required_rights);
        let gate = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(Vec::<String>::new()));
        let limits = ProgramLimits {
            concurrency: NonZeroUsize::MAX,
            pending_per_trigger: NonZeroUsize::new(128).unwrap(),
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
        };
        let mut programs = ProgramRegistry::new();
        let parent_log = log.clone();
        let parent = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
            if ctx.latest_frame().is_none() { return Err("the G1 Program could not read the fresh latest frame".to_owned()); }
            parent_log.lock().unwrap().push("parent:read-g1".to_owned());
            let delivered = ctx.signal("relay-output-cleanup", json!({"go": true})).map_err(|error| format!("{error:?}"))?;
            parent_log.lock().unwrap().push(format!("parent:signal:{delivered}"));
            Ok(())
        });
        programs.install(ProgramSpec::new(76, limits.clone()).entry(EntrySpec {
            name: "run".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(parent),
        }));
        let wait_log = log.clone();
        let wait_gate = gate.clone();
        let waiter = Arc::new(move |ctx: &mut ProgramCtx| -> Result<(), String> {
            wait_log.lock().unwrap().push("wait:enter".to_owned());
            while !wait_gate.load(Ordering::SeqCst) && !ctx.cancelled() { std::thread::sleep(Duration::from_millis(1)); }
            wait_log.lock().unwrap().push("wait:release".to_owned());
            ctx.reply(json!({"released": true}));
            Ok(())
        });
        programs.install(ProgramSpec::new(78, limits).entry(EntrySpec {
            name: "hold".to_owned(), access: Access::Concurrent(NonZeroUsize::new(4).unwrap()), default: ProgramPolicy::Parallel, rights: Rights::ALL, body: Body::Thread(waiter),
        }));

        let mut macro_json = direct_trigger(Some(0), 37, None, "unused-output-cleanup", "auto", 20, all_rights());
        macro_json["source"] = json!({"kind": "signal", "signal": {"name": "relay-output-cleanup"}});
        let config = host_config(vec![macro_json]);
        let mut rig = Rig::start_with_programs(&config, vec![], programs);
        let macro_handle = rig.handle("T1");
        let def = macro_def(
            "37", 1, json!([]), "bool",
            json!([
                {"id": "suspend", "after": [], "rights": ["run", "signal"], "body": {"kind": "program", "program": "78", "function": "hold", "args": []}},
                {"id": "emit", "after": ["suspend"], "rights": step_rights, "body": {"kind": "effect", "op": op, "args": args, "resources": resources.clone(), "high_risk": false}},
                {"id": "ret", "after": ["emit"], "rights": [], "body": {"kind": "return", "value": true}}
            ]),
            required_rights,
            json!({"actions": [op], "resources": resources, "max_effects": 1, "allow_high_risk": false}),
        );
        publish(&mut rig, &def, &[macro_handle]);
        let mut parent_cfg = TriggerConfig::default();
        parent_cfg.source.kind = SourceKind::External;
        parent_cfg.source.external = Some(ExternalSpec { channel: "go".to_owned() });
        parent_cfg.target.kind = TargetKind::Program;
        parent_cfg.target.program = Some(ProgramRef { id: 76, version: None, function: "run".to_owned() });
        parent_cfg.limits.max_fires = Some(20);
        parent_cfg.limits.expires_at_us = Some(LATE);
        parent_cfg.lifecycle.renew_mode = RenewMode::Auto;
        rig.register_manual("Parent", 1, Ring::Reactor, Rights::ALL, parent_cfg);
        let mut wait_cfg = TriggerConfig::default();
        wait_cfg.source.kind = SourceKind::Signal;
        wait_cfg.source.signal = Some(SignalSpec { name: "*".to_owned() });
        wait_cfg.source.call_only = Some(true);
        wait_cfg.target.kind = TargetKind::Program;
        wait_cfg.target.program = Some(ProgramRef { id: 78, version: None, function: "hold".to_owned() });
        wait_cfg.limits.max_fires = Some(20);
        wait_cfg.limits.expires_at_us = Some(LATE);
        wait_cfg.lifecycle.renew_mode = RenewMode::Auto;
        rig.register_manual("Wait", 2, Ring::Reactor, Rights::ALL, wait_cfg);

        let captured_us = rig.now;
        let deadline = captured_us + 1_000 * MS;
        let old_gen = rig.host.scene().generation;
        let old_epoch = rig.host.scene().epoch;
        let fresh = Arc::new(StoredFrame {
            id: 1, width: 32, height: 32, pixels: vec![31; 32 * 32 * 4], encoded: false,
            captured_us, sequence: 1, scene: old_epoch, geometry: Roi::new(0, 0, 32, 32).unwrap(),
        });
        rig.host.frames().publish_in_scene(fresh, old_gen);
        let captures_before = rig.device.requests().iter().filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_))).count();
        assert_eq!(rig.start_delivery("go"), 1, "the G1-reading Parent starts");
        let wall = Instant::now() + Duration::from_secs(20);
        while !log.lock().unwrap().iter().any(|line| line.as_str() == "wait:enter") {
            assert!(Instant::now() < wall, "the inherited Macro did not reach its pre-move hold step before {op}");
            assert!(rig.now < deadline);
            rig.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(rig.now < deadline);
        assert!(rig.events_of(EventKind::EffectQueued).is_empty(), "no output cleanup was emitted in G1");
        assert!(rig.output.spoken().is_empty() && rig.output.displayed().is_empty());
        assert!(rig.acts().is_empty());

        rig.device.push(DeviceMessage::Event(adapter::Event {
            kind: adapter::EventKind::Scene, epoch: Some(old_epoch + 1), revision: Some(2),
            data: json!({"type": "event", "kind": "scene", "url": "https://example.com/output-after-g1"}),
        }));
        let wall = Instant::now() + Duration::from_secs(20);
        while rig.host.scene().generation == old_gen {
            assert!(Instant::now() < wall);
            assert!(rig.now < deadline, "G2 must be observed before the inherited deadline");
            rig.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(rig.host.scene().generation, old_gen + 1);
        assert!(rig.now < deadline, "the {op} cleanup step is evaluated after G2 but before D");
        gate.store(true, Ordering::SeqCst);
        let wall = Instant::now() + Duration::from_secs(20);
        while rig.events("macro.finished").len() < 1 {
            assert!(Instant::now() < wall, "the inherited Macro did not settle its {op} output cleanup");
            rig.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        let finished = rig.events("macro.finished");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].data["kind"], "returned", "the {op} output cleanup was not refused as stale: {}", finished[0].data);
        assert!(!finished[0].data.to_string().contains("stale_frame_evidence"), "{op} retains its existing checks: {}", finished[0].data);
        assert_eq!(finished[0].data["derived_effect_ledger"]["queued"], 1);
        assert_eq!(finished[0].data["derived_effect_ledger"]["applied"], 1, "the real {op} cleanup reached its applied receipt");
        assert!(rig.events("intent.refused").is_empty(), "{:?}", rig.events("intent.refused"));
        assert!(rig.events_of(EventKind::EffectRejected).is_empty());
        assert!(rig.events_of(EventKind::EffectQueued).iter().any(|event| event.data["op"] == json!(op)), "the Macro cleanup queued its real effect stream");
        assert_eq!(rig.output.spoken(), expected_spoken, "{op} real host sink receipt");
        assert_eq!(rig.output.displayed(), expected_displayed, "{op} real host sink receipt");
        assert!(rig.acts().is_empty(), "output cleanup never became a physical HID act");
        if op == "capture" {
            let captures_after = rig.device.requests().iter().filter(|(_, request, _)| matches!(request, DeviceRequest::Capture(_))).count();
            assert!(captures_after > captures_before, "capture cleanup reached a real adapter capture request");
        }
        rig.host.shutdown();
    }
}

#[test]
fn direct_macro_set_candidate_resolves_where_param_and_skips_missing() {
    use hyperreactor_kernel::adapter::Candidate;
    use hyperreactor_kernel::host::program::tools::{CandidateObservation, CandidateOrigin};

    let scripts = vec![
        vec![
            answer("m1", "macro", r#"{"id":"90","args":[{"label":"Pay"}]}"#),
            done(),
        ],
        vec![
            answer("m2", "macro", r#"{"id":"90","args":[{"label":"Missing"}]}"#),
            done(),
        ],
    ];
    let config = host_config(vec![publisher(0, "reactor", "r2")]);
    let mut rig = Rig::start(&config, scripts);
    let h = rig.handle("T1");

    let def = macro_def(
        "90",
        1,
        json!([{"name": "filter", "ty": "map", "required": true}]),
        "bool",
        json!([
            {
                "id": "act",
                "after": [],
                "rights": ["hid"],
                "body": {
                    "kind": "effect",
                    "op": "click",
                    "target": {"$set": {"kind": "button", "where": {"$param": "filter"}}},
                    "args": {},
                    "resources": ["hid"],
                    "high_risk": false
                }
            },
            {"id": "ret", "after": [], "rights": [], "body": {"kind": "return", "value": {"$step.ok": "act"}}}
        ]),
        json!(["hid"]),
        click_effects(),
    );
    publish(&mut rig, &def, &[h]);

    let scene_state = rig.host.scene().clone();
    let viewport = scene_state.viewport.expect("observed viewport");
    rig.host
        .tools_mut()
        .publish_candidates(&CandidateObservation {
            items: vec![
                Candidate {
                    object_id: 41,
                    kind: "button".to_owned(),
                    label: "Cancel".to_owned(),
                    x: 10,
                    y: 10,
                    w: 40,
                    h: 20,
                    selected: false,
                    generation: scene_state.epoch,
                },
                Candidate {
                    object_id: 42,
                    kind: "button".to_owned(),
                    label: "Pay Now".to_owned(),
                    x: 80,
                    y: 20,
                    w: 50,
                    h: 24,
                    selected: false,
                    generation: scene_state.epoch,
                },
            ],
            namespace: 1,
            epoch: scene_state.epoch,
            revision: scene_state.revision,
            captured_us: rig.now,
            dpr: scene_state.dpr(),
            viewport: hyperreactor_kernel::adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: None,
            request: 1,
            generation: scene_state.generation,
            issuer: Some(h),
            required: Rights::VIEW | Rights::HID,
            origin: CandidateOrigin::AdapterDom,
        })
        .expect("publish candidates");

    rig.deliver("r2");
    rig.wait_for_macro_finished(1);
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.acts()[0].op, ActOp::Click);
    assert_eq!(rig.acts()[0].object_id, Some(42));
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "returned");
    assert_eq!(finished[0].data["value"], true);
    assert_eq!(finished[0].data["derived_effect_ledger"]["applied"], 1);

    // Unmatched filter skips cleanly without emitting any device action.
    rig.deliver("r2");
    rig.wait_for_macro_finished(2);
    assert_eq!(rig.acts().len(), 1, "unmatched $set must not emit a click");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[1].data["kind"], "returned");
    assert_eq!(finished[1].data["value"], false);
    assert_eq!(finished[1].data["steps"][0]["status"], "Skipped(NoTarget)");
    rig.host.shutdown();
}

#[test]
fn direct_macro_set_enforces_view_authority_freshness_and_issuer() {
    use hyperreactor_kernel::adapter::Candidate;
    use hyperreactor_kernel::host::program::tools::{CandidateObservation, CandidateOrigin};

    let trig_no_view = direct_trigger(
        Some(0),
        91,
        Some(1),
        "no_view",
        "auto",
        10,
        json!(["fire", "renew", "commit", "run", "hid"]),
    );
    let trig_ok = direct_trigger(Some(1), 91, Some(1), "ok", "auto", 10, all_rights());
    let mut cfg: Value = serde_json::from_str(&host_config(vec![trig_no_view, trig_ok])).unwrap();
    cfg["device"]["scene_max_age_us"] = json!(10_000_000);
    let mut rig = Rig::start_without_model(&cfg.to_string());
    let h_no_view = rig.handle("T1");
    let h_ok = rig.handle("T2");

    let def = macro_def(
        "91",
        1,
        json!([]),
        "bool",
        json!([
            {
                "id": "act",
                "after": [],
                "rights": ["hid"],
                "body": {
                    "kind": "effect",
                    "op": "click",
                    "target": {"$set": {"kind": "button"}},
                    "args": {},
                    "resources": ["hid"],
                    "high_risk": false
                }
            },
            {"id": "ret", "after": ["act"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        click_effects(),
    );
    publish(&mut rig, &def, &[h_no_view, h_ok]);

    let scene_state = rig.host.scene().clone();
    let viewport = scene_state.viewport.expect("observed viewport");
    rig.host
        .tools_mut()
        .publish_candidates(&CandidateObservation {
            items: vec![Candidate {
                object_id: 7,
                kind: "button".to_owned(),
                label: "Go".to_owned(),
                x: 15,
                y: 15,
                w: 30,
                h: 20,
                selected: false,
                generation: scene_state.epoch,
            }],
            namespace: 1,
            epoch: scene_state.epoch,
            revision: scene_state.revision,
            captured_us: rig.now,
            dpr: scene_state.dpr(),
            viewport: hyperreactor_kernel::adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: None,
            request: 1,
            generation: scene_state.generation,
            issuer: Some(h_ok),
            required: Rights::VIEW | Rights::HID,
            origin: CandidateOrigin::AdapterDom,
        })
        .expect("publish candidates");

    // 1. Trigger without VIEW right is refused fail-closed.
    rig.deliver("no_view");
    assert!(rig.acts().is_empty());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["kind"], "failed");

    // 2. Advance past candidate_max_age_us (2s default) while scene stays live (<10s): stale snapshot skips act (`Unreachable` return).
    rig.now += 2_500_000;
    rig.deliver("ok");
    assert!(rig.acts().is_empty());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[1].data["kind"], "failed");
    assert_eq!(finished[1].data["steps"][0]["status"], "Skipped(NoTarget)");

    // 3. Re-publish fresh candidates with unprivileged issuer -> rejected fail-closed.
    rig.host
        .tools_mut()
        .publish_candidates(&CandidateObservation {
            items: vec![Candidate {
                object_id: 8,
                kind: "button".to_owned(),
                label: "Go".to_owned(),
                x: 15,
                y: 15,
                w: 30,
                h: 20,
                selected: false,
                generation: scene_state.epoch,
            }],
            namespace: 1,
            epoch: scene_state.epoch,
            revision: scene_state.revision,
            captured_us: rig.now,
            dpr: scene_state.dpr(),
            viewport: hyperreactor_kernel::adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: None,
            request: 2,
            generation: scene_state.generation,
            issuer: Some(h_no_view),
            required: Rights::VIEW | Rights::HID,
            origin: CandidateOrigin::AdapterDom,
        })
        .expect("publish candidates with unprivileged issuer");
    rig.deliver("ok");
    assert!(rig.acts().is_empty());
    let finished = rig.events("macro.finished");
    assert_eq!(finished[2].data["kind"], "failed");
    rig.host.shutdown();
}

#[test]
fn direct_macro_set_task_deduplicates_and_quarantines_via_target_set() {
    use hyperreactor_kernel::adapter::Candidate;
    use hyperreactor_kernel::host::program::tools::{CandidateObservation, CandidateOrigin};
    use hyperreactor_kernel::targets::TaskKey;

    let t1 = direct_trigger(Some(0), 92, Some(1), "go", "auto", 10, all_rights());
    let config = host_config(vec![t1]);
    let mut rig = Rig::start_without_model(&config);
    let handle = rig.handle("T1");

    let def = macro_def(
        "92",
        1,
        json!([]),
        "bool",
        json!([
            {
                "id": "act",
                "after": [],
                "rights": ["hid"],
                "body": {
                    "kind": "effect",
                    "op": "click",
                    "target": {"$set": {"kind": "button", "task": "claim_all"}},
                    "args": {},
                    "resources": ["hid"],
                    "high_risk": false
                }
            },
            {"id": "ret", "after": [], "rights": [], "body": {"kind": "return", "value": {"$step.ok": "act"}}}
        ]),
        json!(["hid"]),
        click_effects(),
    );
    publish(&mut rig, &def, &[handle]);

    let scene_state = rig.host.scene().clone();
    let viewport = scene_state.viewport.expect("observed viewport");
    rig.host
        .tools_mut()
        .publish_candidates(&CandidateObservation {
            items: vec![
                Candidate {
                    object_id: 10,
                    kind: "button".to_owned(),
                    label: "Claim".to_owned(),
                    x: 10,
                    y: 10,
                    w: 40,
                    h: 20,
                    selected: false,
                    generation: scene_state.epoch,
                },
                Candidate {
                    object_id: 11,
                    kind: "button".to_owned(),
                    label: "Claim".to_owned(),
                    x: 70,
                    y: 10,
                    w: 40,
                    h: 20,
                    selected: false,
                    generation: scene_state.epoch,
                },
            ],
            namespace: 1,
            epoch: scene_state.epoch,
            revision: scene_state.revision,
            captured_us: rig.now,
            dpr: scene_state.dpr(),
            viewport: hyperreactor_kernel::adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: None,
            request: 1,
            generation: scene_state.generation,
            issuer: Some(handle),
            required: Rights::VIEW | Rights::HID,
            origin: CandidateOrigin::AdapterDom,
        })
        .expect("publish candidates");

    // 1. First invocation consumes object 10.
    rig.deliver("go");
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.acts()[0].object_id, Some(10));

    // 2. Second invocation on same scene clicks object 11, not 10; leave outcome uncertain -> quarantined!
    rig.device.script([ActScript::uncertain("ambiguous")]);
    rig.deliver("go");
    assert_eq!(rig.acts().len(), 2);
    assert_eq!(rig.acts()[1].object_id, Some(11));

    let region = rig.host.scene().viewport_roi().expect("viewport roi");
    let max_age = rig.host.candidate_max_age_us();
    let set = rig.host.tools_mut().shared_any_set(region, max_age);
    let task_key = TaskKey {
        scope: 0,
        id: hyperreactor_kernel::host::program::tools::task_hash("claim_all"),
    };
    let stats = set.ledger_stats(task_key);
    assert_eq!(stats.consumed, 1);
    assert_eq!(stats.quarantined, 1);

    // 3. Third invocation skips cleanly: object 10 is consumed and object 11 is quarantined.
    rig.deliver("go");
    assert_eq!(rig.acts().len(), 2, "must not retry consumed or quarantined member");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 3);
    assert_eq!(finished[2].data["kind"], "returned");
    assert_eq!(finished[2].data["value"], false);
    assert_eq!(finished[2].data["steps"][0]["status"], "Skipped(NoTarget)");
    rig.host.shutdown();
}

#[test]
fn direct_macro_set_track_and_drag_object_work_end_to_end() {
    use hyperreactor_kernel::adapter::Candidate;
    use hyperreactor_kernel::host::program::tools::{CandidateObservation, CandidateOrigin};
    use hyperreactor_kernel::roi::Roi;
    use hyperreactor_kernel::tracking::{Method, Policy as TrackPolicy, Tracker};
    use hyperreactor_kernel::vision::Icon;

    let scripts = vec![
        vec![
            answer("m1", "macro", r#"{"id":"93","args":[{"track":"t1"}]}"#),
            done(),
        ],
        vec![
            answer(
                "m2",
                "macro",
                r#"{"id":"93","args":[{"track":"t1","algorithm":"bogus"}]}"#,
            ),
            done(),
        ],
    ];
    let t_drag = direct_trigger(Some(1), 94, None, "drg", "auto", 10, all_rights());
    let config = host_config(vec![publisher(0, "reactor", "r2"), t_drag]);
    let mut rig = Rig::start(&config, scripts);
    let h_track = rig.handle("T1");
    let h_drag = rig.handle("T2");

    let track_def = macro_def(
        "93",
        1,
        json!([{"name": "alg", "ty": "map", "required": true}]),
        "bool",
        json!([
            {
                "id": "act",
                "after": [],
                "rights": ["hid"],
                "body": {
                    "kind": "effect",
                    "op": "click",
                    "target": {"$set": {"$param": "alg"}},
                    "args": {},
                    "resources": ["hid"],
                    "high_risk": false
                }
            },
            {"id": "ret", "after": ["act"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        click_effects(),
    );
    let drag_def = macro_def(
        "94",
        1,
        json!([]),
        "bool",
        json!([
            {
                "id": "act",
                "after": [],
                "rights": ["hid"],
                "body": {
                    "kind": "effect",
                    "op": "drag",
                    "target": {"$set": {"kind": "card", "label": "Ace"}},
                    "args": {"to": [300, 400]},
                    "resources": ["hid"],
                    "high_risk": false
                }
            },
            {"id": "ret", "after": ["act"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        json!({"actions": ["drag"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
    );
    publish(&mut rig, &track_def, &[h_track]);
    publish(&mut rig, &drag_def, &[h_drag]);

    // Setup view pool + tracker at (12, 12).
    let bounds = Roi::new(0, 0, 32, 32).unwrap();
    let pool = rig.host.tools_mut().view(bounds).expect("view pool");
    let mut pixels = vec![0u8; 32 * 32 * 4];
    for y in 8..16 {
        for x in 8..16 {
            let off = (y * 32 + x) * 4;
            pixels[off..off + 4].copy_from_slice(&[255, 0, 0, 255]);
        }
    }
    pool.lock()
        .unwrap()
        .try_publish(rig.now, |dst| {
            dst.copy_from_slice(&pixels);
            Ok(())
        })
        .expect("publish view frame");
    let frame = pool.lock().unwrap().latest().expect("latest frame");
    let icon = Arc::new(
        Icon::bgra(8, 8, vec![255, 0, 0, 255].repeat(64), 8).expect("icon"),
    );
    let tracker = Tracker::start(
        h_track,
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
    .expect("tracker starts");
    rig.host.tools_mut().bind_track("t1", tracker.reference());

    // 1. Track hit clicks (12, 12).
    rig.deliver("r2");
    rig.wait_for_macro_finished(1);
    assert_eq!(rig.acts().len(), 1);
    assert_eq!(rig.acts()[0].op, ActOp::Click);
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((12.0, 12.0)));

    // 2. Unknown explicit tracking algorithm rejects fail-closed.
    rig.deliver("r2");
    rig.wait_for_macro_finished(2);
    assert_eq!(rig.acts().len(), 1);
    let finished = rig.events("macro.finished");
    assert_eq!(finished[1].data["kind"], "failed");

    // 3. DragObject from $set candidate.
    let scene_state = rig.host.scene().clone();
    let viewport = scene_state.viewport.expect("observed viewport");
    rig.host
        .tools_mut()
        .publish_candidates(&CandidateObservation {
            items: vec![Candidate {
                object_id: 55,
                kind: "card".to_owned(),
                label: "Ace of Spades".to_owned(),
                x: 20,
                y: 30,
                w: 40,
                h: 60,
                selected: false,
                generation: scene_state.epoch,
            }],
            namespace: 1,
            epoch: scene_state.epoch,
            revision: scene_state.revision,
            captured_us: rig.now,
            dpr: scene_state.dpr(),
            viewport: hyperreactor_kernel::adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: None,
            request: 1,
            generation: scene_state.generation,
            issuer: Some(h_drag),
            required: Rights::VIEW | Rights::HID,
            origin: CandidateOrigin::AdapterDom,
        })
        .expect("publish card candidate");
    rig.deliver("drg");
    assert_eq!(rig.acts().len(), 2);
    assert_eq!(rig.acts()[1].op, ActOp::Drag);
    assert_eq!(rig.acts()[1].object_id, Some(55));
    assert_eq!(rig.acts()[1].at.map(|p| (p.x, p.y)), Some((300.0, 400.0)));
    // A drag carrying TargetSet metadata must fail closed until drag has a
    // reservation-aware ledger path. It must not silently drop task/scope and
    // run as an ordinary, repeatable DragObject effect.
    let mut drag_task_def = drag_def.clone();
    drag_task_def["version"] = json!(2);
    drag_task_def["steps"][0]["body"]["target"]["$set"]["task"] = json!("drag-task");
    publish(&mut rig, &drag_task_def, &[h_drag]);
    rig.deliver("drg");
    assert_eq!(rig.acts().len(), 2);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.last().unwrap().data["kind"], "failed");
    rig.host.shutdown();
}

#[test]
fn direct_macro_set_task_fails_closed_for_non_click_effects() {
    use hyperreactor_kernel::adapter::Candidate;
    use hyperreactor_kernel::host::program::tools::{CandidateObservation, CandidateOrigin};

    let t_act = direct_trigger(Some(0), 95, None, "act", "auto", 10, all_rights());
    let config = host_config(vec![t_act]);
    let mut rig = Rig::start_without_model(&config);
    let h_act = rig.handle("T1");
    let scene_state = rig.host.scene().clone();
    let viewport = scene_state.viewport.expect("observed viewport");
    rig.host
        .tools_mut()
        .publish_candidates(&CandidateObservation {
            items: vec![Candidate {
                object_id: 77,
                kind: "button".to_owned(),
                label: "Submit".to_owned(),
                x: 10,
                y: 20,
                w: 40,
                h: 24,
                selected: false,
                generation: scene_state.epoch,
            }],
            namespace: 1,
            epoch: scene_state.epoch,
            revision: scene_state.revision,
            captured_us: rig.now,
            dpr: scene_state.dpr(),
            viewport: hyperreactor_kernel::adapter::Viewport {
                w: viewport.w,
                h: viewport.h,
                dpr: viewport.dpr,
            },
            roi: None,
            request: 1,
            generation: scene_state.generation,
            issuer: Some(h_act),
            required: Rights::VIEW | Rights::HID,
            origin: CandidateOrigin::AdapterDom,
        })
        .expect("publish candidate");

    let cases = [
        ("dblclick", json!({}), 1u32),
        ("fill", json!({"text": "hello"}), 2u32),
        ("hover", json!({}), 3u32),
        ("scroll", json!({"dx": 0, "dy": 120}), 4u32),
        ("drag", json!({"to": [300, 400]}), 5u32),
    ];
    for (op, args, version) in cases {
        let def = macro_def(
            "95",
            version,
            json!([]),
            "bool",
            json!([
                {
                    "id": "act",
                    "after": [],
                    "rights": ["hid"],
                    "body": {
                        "kind": "effect",
                        "op": op,
                        "target": {"$set": {"kind": "button", "task": format!("task-{op}")}},
                        "args": args,
                        "resources": ["hid"],
                        "high_risk": false
                    }
                },
                {"id": "ret", "after": ["act"], "rights": [], "body": {"kind": "return", "value": true}}
            ]),
            json!(["hid"]),
            json!({"actions": [op], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
        );
        publish(&mut rig, &def, &[h_act]);
        rig.deliver("act");
        rig.wait_for_macro_finished(version as usize);
        assert_eq!(rig.acts().len(), 0, "{op} with $set.task must not emit an effect");
        let finished = rig.events("macro.finished");
        assert_eq!(
            finished.last().unwrap().data["kind"],
            "failed",
            "{op} with $set.task must fail closed"
        );
    }

    // Coordinate drag carrying $set.task must also fail closed when target is an object from $set.
    let coord_drag = macro_def(
        "95",
        6,
        json!([]),
        "bool",
        json!([
            {
                "id": "act",
                "after": [],
                "rights": ["hid"],
                "body": {
                    "kind": "effect",
                    "op": "drag",
                    "target": {"$set": {"kind": "button", "task": "task-coord-drag"}},
                    "args": {"x": 15, "y": 25, "to": [200, 200]},
                    "resources": ["hid"],
                    "high_risk": false
                }
            },
            {"id": "ret", "after": ["act"], "rights": [], "body": {"kind": "return", "value": true}}
        ]),
        json!(["hid"]),
        json!({"actions": ["drag"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false}),
    );
    publish(&mut rig, &coord_drag, &[h_act]);
    rig.deliver("act");
    rig.wait_for_macro_finished(6);
    assert_eq!(rig.acts().len(), 0, "coordinate drag with $set.task must not emit an effect");
    let finished = rig.events("macro.finished");
    assert_eq!(finished.last().unwrap().data["kind"], "failed");
    rig.host.shutdown();
}

