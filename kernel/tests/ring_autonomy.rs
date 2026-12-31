//! Three-Ring autonomy through the formal host configuration path.
//!
//! Ring 1: the complete management grammar is reached only when the host
//! configuration explicitly opens it for a Ring 1 model Trigger; every
//! command still needs its real contract grant.
//! Ring 2: direct Symbols/Compact outputs and Ring 1-published macro
//! characters execute in the same model round, without a tool-selection
//! round or a function tool catalog in the request.
//! Pure-macro trial: a Symbols Trigger with a declared output.macros
//! allowlist and no static action symbol starts empty and can only run the
//! characters Ring 1 binds afterwards.
use hyperreactor_kernel::{
    Handle, Ring,
    adapter::ActOp,
    contract::{Status, config::Ring as ContractRing, perm::Level, tg::Exposure},
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    macros::Principal,
    obs::{EventBus, EventKind, ObsEvent},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent, testing::{ScriptedTransport, Step}},
    triggers::Event,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;
const LATE: u64 = 60_000_000_000;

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

fn delta(text: &str) -> Step {
    Step::Event(TransportEvent::TextDelta(text.to_owned()))
}

fn tg_scripts(lines: &[&str]) -> Vec<Vec<Step>> {
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            vec![
                answer(&format!("c{index}"), "tg", &json!({"cmd": line}).to_string()),
                done(),
            ]
        })
        .collect()
}

fn ring1_case(management: Option<bool>, grants: Value) -> String {
    let mut ring1 = json!({
        "slot": 0,
        "ring": "supervisor",
        "owner": "host",
        "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view", "signal"],
        "root_grants": grants,
        "source": {"kind": "external", "external": {"channel": "r1"}},
        "limits": {"max_fires": 200, "expires_at_us": LATE},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Coordinate the Rings."}], "tools": {"core": true, "tail": ["click"]}},
        "lifecycle": {"renew_mode": "auto"}
    });
    if let Some(on) = management {
        ring1["management"] = json!(on);
    }
    let target = |slot: u8, channel: &str, prompt: &str| {
        json!({
            "slot": slot,
            "ring": "reactor",
            "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
            "source": {"kind": "external", "external": {"channel": channel}},
            "limits": {"max_fires": 50, "expires_at_us": LATE},
            "target": {"kind": "llm"},
            "inference": {"protocol": "functions"},
            "input": {"blocks": [{"kind": "text", "text": prompt}]},
            "lifecycle": {"renew_mode": "auto"},
        })
    };
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 16},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": [
            ring1,
            target(1, "t2idle", "target two"),
            target(2, "t3idle", "target three"),
            target(3, "t4idle", "target four"),
            target(4, "t5idle", "target five"),
        ],
    })
    .to_string()
}

fn full_grants() -> Value {
    json!([
        {"holder": "self", "target": "self", "right": "read"},
        {"holder": "self", "target": "self", "right": "renew"},
        {"holder": "self", "target": "self", "right": "new"},
        {"holder": "self", "target": "self", "right": "commit"},
        {"holder": "self", "target": "T2", "right": "read"},
        {"holder": "self", "target": "T2", "right": "read", "level": "manage"},
        {"holder": "self", "target": "T2", "right": "write"},
        {"holder": "self", "target": "T2", "right": "new"},
        {"holder": "self", "target": "T2", "right": "copy"},
        {"holder": "self", "target": "T2", "right": "pause"},
        {"holder": "self", "target": "T2", "right": "resume"},
        {"holder": "self", "target": "T3", "right": "stop"},
        {"holder": "self", "target": "T4", "right": "delete"},
    ])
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
        let (mut config, resolved) = HostConfig::check(config_text, NOW)
            .unwrap_or_else(|errors| panic!("configuration refused: {errors:#?}"));
        config.security.policy = open_policy();
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = ScriptedTransport::new(scripts);
        let host = Host::new(
            config,
            HostDeps {
                device: device.clone(),
                output,
                model: Some(Arc::new(transport.clone())),
                bus: EventBus::default(),
                programs: Default::default(),
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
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
                .register_planned(trigger, rig.now)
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
        self.now += 1_000;
    }

    fn until(&mut self, done: impl Fn(&Self) -> bool) -> bool {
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
            "the round did not end"
        );
    }

    fn deliver(&mut self, channel: &str) {
        let started = self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
        assert_eq!(started, 1, "delivery on `{channel}` started {started} rounds");
        self.now += 1_000;
        self.settle();
    }

    fn command(&mut self, index: usize, line: &str) {
        let before = self.refused().len();
        let requests_before = self.transport.requests().len();
        self.deliver("r1");
        assert_eq!(
            self.transport.requests().len(),
            requests_before + 1,
            "one model request for `{line}`"
        );
        let refused = self.refused();
        assert_eq!(
            refused.len(),
            before,
            "`{line}` was refused: {:?}",
            refused
                .iter()
                .skip(before)
                .map(|event| event.data.clone())
                .collect::<Vec<_>>()
        );
        let _ = index;
    }

    fn refused(&self) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::Other("intent.refused".to_owned()))
            .collect()
    }

    fn events(&self, kind: &str) -> Vec<ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind.as_str() == kind)
            .collect()
    }

    fn acts(&self) -> Vec<hyperreactor_kernel::adapter::ActRequest> {
        self.device.acts()
    }
}

fn tg_tool(request: &ModelRequest) -> Value {
    request
        .tools
        .as_ref()
        .expect("a tool catalog")
        .iter()
        .find(|tool| tool["name"] == "tg")
        .cloned()
        .expect("a tg tool")
}

fn tool_names(request: &ModelRequest) -> Vec<String> {
    request
        .tools
        .as_ref()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The suffix text blocks of a model request, joined for menu assertions.
fn suffix_text(request: &ModelRequest) -> String {
    let last = request.input.last().expect("a round suffix");
    last["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn ring1_opt_in_exposes_and_executes_every_authorised_management_command() {
    let lines = [
        "+",
        "list",
        "get T2",
        r#"set T2 {"limits":{"max_fires":7}}"#,
        "pause T2",
        "resume T2",
        r#"extend T2 {"limits":{"max_fires":9}}"#,
        r#"copy T2 {"input":{"blocks":[{"text":"copied by T1"}]}}"#,
        r#"new self {"source":{"kind":"external","external":{"channel":"newby"}},"limits":{"max_fires":1,"expires_at_us":60000000000},"input":{"blocks":[{"kind":"text","text":"new child"}]}}"#,
        "grant T5 T2 read",
        "revoke T5 T2 read",
        "perms",
        "stop T3 fire",
        "delete T4",
    ];
    let scripts = tg_scripts(&lines);
    let mut rig = Rig::start(&ring1_case(Some(true), full_grants()), scripts);
    let t2 = rig.handle("T2");
    let t3 = rig.handle("T3");
    let t5 = rig.handle("T5");
    assert_eq!(rig.host.kernel().config(t2).unwrap().limits.max_fires, Some(50));
    assert!(!rig.host.harness().has(t5, t2, "read"));

    rig.command(0, "+");
    rig.command(1, "list");
    rig.command(2, "get T2");
    let full = Exposure::complete(ContractRing::Supervisor).grammar();
    let request = rig.transport.requests().remove(0);
    let tg = tg_tool(&request);
    let description = tg["description"].as_str().unwrap();
    assert!(description.contains(full), "the opt-in advertises the complete grammar: {description}");
    assert!(description.contains("grant <who>"), "{description}");
    assert!(
        tg["parameters"]["properties"]["cmd"].get("enum").is_none(),
        "the complete grammar is not reduced to the renewal enum: {tg}"
    );

    rig.command(3, r#"set T2 {"limits":{"max_fires":7}}"#);
    assert_eq!(rig.host.kernel().config(t2).unwrap().limits.max_fires, Some(7));
    rig.command(4, "pause T2");
    assert_eq!(rig.host.kernel().state(t2).unwrap().status(), Status::Paused);
    rig.command(5, "resume T2");
    assert_eq!(rig.host.kernel().state(t2).unwrap().status(), Status::Running);
    rig.command(6, r#"extend T2 {"limits":{"max_fires":9}}"#);
    assert_eq!(rig.host.kernel().config(t2).unwrap().limits.max_fires, Some(9));

    rig.command(7, r#"copy T2 {"input":{"blocks":[{"text":"copied by T1"}]}}"#);
    let copied = rig.host.harness().resolve("T6").expect("copy creates the next free slot");
    assert_eq!(rig.host.kernel().ring(copied), Some(Ring::Reactor));
    assert_eq!(
        rig.host.kernel().config(copied).unwrap().input.blocks[0].text,
        "copied by T1"
    );
    rig.command(8, lines[8]);
    let child = rig.host.harness().resolve("T7").expect("new self creates a child at commit");
    assert_eq!(rig.host.kernel().ring(child), Some(Ring::Reactor));
    assert_eq!(
        rig.host.kernel().config(child).unwrap().input.blocks[0].text,
        "new child"
    );

    rig.command(9, "grant T5 T2 read");
    assert!(rig.host.harness().has(t5, t2, "read"), "grant reaches the permission store");
    rig.command(10, "revoke T5 T2 read");
    assert!(!rig.host.harness().has(t5, t2, "read"), "revoke removes the issued grant");
    rig.command(11, "perms");
    rig.command(12, "stop T3 fire");
    assert_eq!(rig.host.kernel().state(t3).unwrap().status(), Status::Revoked);
    rig.command(13, "delete T4");
    assert!(rig.host.harness().resolve("T4").is_err(), "delete retires the instance");
    assert_eq!(rig.transport.requests().len(), 14, "one request per command, no extra selection round");
    assert!(rig.refused().is_empty(), "no command was refused: {:?}", rig.refused());
}

#[test]
fn ring1_without_the_opt_in_keeps_the_default_grammar_even_with_full_grants() {
    let lines = ["grant T5 T2 read", "copy T2 {}", "perms"];
    let scripts = tg_scripts(&lines);
    let mut rig = Rig::start(&ring1_case(None, full_grants()), scripts);
    for (index, line) in lines.iter().enumerate() {
        let before = rig.refused().len();
        rig.deliver("r1");
        let refused = rig.refused();
        assert_eq!(refused.len(), before + 1, "`{line}` must be refused before execution");
        let reason = refused[before].data["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("management command was refused"), "`{line}`: {reason}");
        let _ = index;
    }
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 3);
    let tg = tg_tool(&requests[0]);
    let description = tg["description"].as_str().unwrap();
    let default = Exposure::for_ring(ContractRing::Supervisor).grammar();
    assert!(description.contains(default), "the default grammar is advertised: {description}");
    for absent in ["grant <who>", "copy Tn", "perms [Tn]"] {
        assert!(!description.contains(absent), "without opt-in the schema must not offer {absent}: {description}");
    }
    assert!(tg["parameters"]["properties"]["cmd"].get("enum").is_none());
    let t2 = rig.handle("T2");
    let t5 = rig.handle("T5");
    assert!(!rig.host.harness().has(t5, t2, "read"));
    assert!(rig.host.harness().resolve("T6").is_err(), "copy left no child");
    assert_eq!(rig.acts().len(), 0);
}

#[test]
fn ring1_opt_in_is_only_exposure_and_cannot_bypass_permissions() {
    // Deliberately only a read grant: the full grammar is visible, yet every
    // command without its own grant is refused and changes nothing.
    let grants = json!([{"holder": "self", "target": "T2", "right": "read"}]);
    let lines = [
        r#"set T2 {"limits":{"max_fires":7}}"#,
        "grant T5 T2 read",
        "stop T3 fire",
    ];
    let scripts = tg_scripts(&lines);
    let mut rig = Rig::start(&ring1_case(Some(true), grants), scripts);
    let t2 = rig.handle("T2");
    let t3 = rig.handle("T3");
    let t5 = rig.handle("T5");
    for line in lines {
        let before = rig.refused().len();
        rig.deliver("r1");
        let refused = rig.refused();
        assert_eq!(refused.len(), before + 1, "`{line}` needs its own grant");
        let reason = refused[before].data["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("management command was refused"), "`{line}`: {reason}");
    }
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 3, "one request per refused command, no retry");
    let tg = tg_tool(&requests[0]);
    let full = Exposure::complete(ContractRing::Supervisor).grammar();
    assert!(tg["description"].as_str().unwrap().contains(full));
    assert_eq!(rig.host.kernel().config(t2).unwrap().limits.max_fires, Some(50));
    assert!(!rig.host.harness().has(t5, t2, "read"));
    assert_eq!(rig.host.kernel().state(t3).unwrap().status(), Status::Running);
    assert_eq!(rig.acts().len(), 0, "no refused management command had an effect");
}

fn ring2_symbols_case() -> String {
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "symbols": [{"name": "tap", "code": "t", "label": "tap here", "action": {"click": {"x": 15, "y": 25}}}],
        "triggers": [{
            "slot": 0,
            "ring": "reactor",
            "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
            "source": {"kind": "external", "external": {"channel": "r2s"}},
            "limits": {"max_fires": 1, "expires_at_us": LATE},
            "target": {"kind": "llm"},
            "inference": {"protocol": "symbols"},
            "input": {"blocks": [{"kind": "text", "text": "Tap if needed."}], "tools": {"core": true, "tail": ["tap"]}},
            "output": {"actions": ["click"]},
            "lifecycle": {"renew_mode": "once"},
        }],
    })
    .to_string()
}

#[test]
fn ring2_symbols_action_executes_from_the_same_round_without_any_tool_catalog() {
    let scripts = vec![vec![delta("t"), done()]];
    let mut rig = Rig::start(&ring2_symbols_case(), scripts);
    rig.deliver("r2s");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1, "one model round, no tool-selection round");
    assert!(tool_names(&requests[0]).is_empty(), "a Symbols round carries no function tools: {:?}", tool_names(&requests[0]));
    let menu = suffix_text(&requests[0]);
    assert!(menu.contains("Actions: [t=tap here]"), "the bound symbol is in this round's menu: {menu}");
    assert!(!menu.contains("tg"), "Symbols has no tool selection menu: {menu}");
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the symbol ran in the same round");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((15.0, 25.0)));
    assert_eq!(rig.host.kernel().state(rig.handle("T1")).unwrap().status(), Status::Exhausted);
}

#[test]
fn ring2_compact_action_executes_from_the_same_round_without_any_tool_catalog() {
    let text = json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": [{
            "slot": 0,
            "ring": "reactor",
            "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
            "source": {"kind": "external", "external": {"channel": "r2c"}},
            "limits": {"max_fires": 1, "expires_at_us": LATE},
            "target": {"kind": "llm"},
            "inference": {"protocol": "compact"},
            "input": {"blocks": [{"kind": "text", "text": "Tap if needed."}], "tools": {"core": true, "tail": ["click", "speak"]}},
            "output": {"actions": ["click", "speak"]},
            "lifecycle": {"renew_mode": "once"},
        }],
    })
    .to_string();
    let scripts = vec![vec![delta("C 15 25;"), done()]];
    let mut rig = Rig::start(&text, scripts);
    rig.deliver("r2c");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1, "one model round, no tool-selection round");
    assert!(tool_names(&requests[0]).is_empty(), "a Compact round carries no function tools: {:?}", tool_names(&requests[0]));
    let menu = suffix_text(&requests[0]);
    assert!(menu.contains("Actions: [C, S]"), "the compact menu is in this round's text: {menu}");
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the compact command ran in the same round");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((15.0, 25.0)));
    assert_eq!(rig.host.kernel().state(rig.handle("T1")).unwrap().status(), Status::Exhausted);
}

fn pure_macro_case() -> String {
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "symbols": [{"name": "tap", "code": "t", "label": "tap here", "action": {"click": {"x": 15, "y": 25}}}],
        "triggers": [
            {
                "slot": 0,
                "ring": "supervisor",
                "management": true,
                "owner": "host",
                "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view", "signal"],
                "root_grants": [{"holder": "self", "target": "self", "right": "renew"}, {"holder": "self", "target": "T2", "right": "write"}],
                "source": {"kind": "external", "external": {"channel": "r1"}},
                "limits": {"max_fires": 10, "expires_at_us": LATE},
                "target": {"kind": "llm"},
                "inference": {"protocol": "functions"},
                "input": {"blocks": [{"kind": "text", "text": "Coordinate and publish the fast macro."}], "tools": {"core": true, "tail": []}},
                "lifecycle": {"renew_mode": "auto"},
            },
            {
                "slot": 1,
                "ring": "reactor",
                "execution": "macro_only",
                "owner": "T1",
                "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
                "source": {"kind": "external", "external": {"channel": "r2"}},
                "limits": {"max_fires": 20, "expires_at_us": LATE},
                "target": {"kind": "llm"},
                "inference": {"protocol": "symbols"},
                "input": {"blocks": [{"kind": "text", "text": "Only invoke the granted macro."}], "tools": {"core": false, "tail": []}},
                "output": {"actions": ["click"], "macros": ["T2.A"], "free_text": false},
                "lifecycle": {"renew_mode": "auto"},
            },
        ],
    })
    .to_string()
}

#[test]
fn ring2_pure_macro_trial_runs_only_the_ring1_published_character_in_one_round() {
    let scripts = vec![
        // 1. Before any publication: a silent Symbols round with no tools at all.
        vec![done()],
        // 2. Ring 1 publishes and binds the macro character.
        vec![
            answer(
                "d1",
                "define",
                &json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 30, "y": 40}}]}).to_string(),
            ),
            done(),
        ],
        // 3. Ring 2 emits the bound character; the macro does the click.
        vec![delta("A"), done()],
        // 4. After the host revokes the use grant: a silent round no longer
        //    advertises A.
        vec![done()],
        // 5. The revoked character in model output is refused by the parser
        //    and reaches no further device act.
        vec![delta("A"), done()],
    ];
    let mut rig = Rig::start(&pure_macro_case(), scripts);
    assert!(
        rig.host.kernel().config(rig.handle("T2")).is_some(),
        "the pure-macro trial Trigger registers with no static symbol"
    );

    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(tool_names(&requests[0]).is_empty(), "no function tools before publication");
    let menu = suffix_text(&requests[0]);
    assert!(!menu.contains("Actions: [A="), "no macro is advertised before Ring 1 publishes: {menu}");
    assert!(!menu.contains("t="), "no static action symbol is bound: {menu}");
    assert!(rig.acts().is_empty(), "nothing ran before a macro existed");

    rig.deliver("r1");
    let published = rig.events("macro.published");
    assert_eq!(published.len(), 1, "Ring 1 published once: {:?}", rig.refused());
    assert_eq!(published[0].data["id"], "T2.A");
    assert_eq!(published[0].data["version"], 1);
    assert_eq!(published[0].data["bind"], json!({"target": "T2", "code": "A"}));
    assert!(rig.acts().is_empty(), "publishing binds, it does not act");

    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 3, "one request per delivered round, no selection round");
    let menu = suffix_text(&requests[2]);
    assert!(menu.contains("Actions: [A=T2.A]"), "the published character is this round's menu: {menu}");
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the macro ran from the same round's output");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)));
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1, "the macro reported completion: {:?}", rig.refused());
    assert_eq!(finished[0].data["id"], "T2.A");
    assert_eq!(finished[0].data["kind"], "returned");
    assert!(rig.refused().is_empty(), "no intent was refused: {:?}", rig.refused());

    // Revoking the version-pinned use grant removes the character from the
    // next round and a forged/late character runs nothing.
    let t2 = rig.handle("T2");
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "T2.A", 1)
        .into_iter()
        .find(|grant| grant.level == Level::Use)
        .expect("T2 holds the version-pinned use grant");
    rig.host.macro_runner_mut().revoke(None, grant.id).expect("host revokes use");
    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 4, "one silent round after the revocation");
    let menu = suffix_text(&requests[3]);
    assert!(!menu.contains("A=T2.A"), "a revoked grant is not advertised: {menu}");
    assert_eq!(rig.acts().len(), 1, "revocation adds no effect");

    rig.deliver("r2");
    assert_eq!(rig.transport.requests().len(), 5, "the revoked-character round was one request");
    assert_eq!(rig.acts().len(), 1, "the revoked character reached no device act");
    assert!(rig.events("macro.invoked").len() == 1, "no second invocation started");
}

/// Pure-macro worker: the grant is withdrawn while work is queued. Ring 2
/// emits the bound character and the macro submits two independent clicks;
/// the first is held at the device before it starts and the second waits in
/// the kernel action queue, so it has not reached the device yet. Revoking the
/// use grant withdraws both: the queued click never reaches the device, the
/// held one is cancelled without applying, and the next round no longer
/// advertises the character.
#[test]
fn ring2_pure_macro_grant_revoked_while_work_is_queued_sends_no_new_effect() {
    let scripts = vec![
        // 1. Before publication: a silent Symbols round with no tools at all.
        vec![done()],
        // 2. Ring 1 publishes and binds a macro with two independent clicks.
        vec![
            answer(
                "d1",
                "define",
                &json!({
                    "target": "T2",
                    "code": "A",
                    "steps": [
                        {"click": {"x": 30, "y": 40}},
                        {"click": {"x": 50, "y": 60}}
                    ]
                })
                .to_string(),
            ),
            done(),
        ],
        // 3. Ring 2 emits the bound character; both macro clicks are submitted.
        vec![delta("A"), done()],
        // 4. After revocation: a silent round advertises no action character.
        vec![done()],
        // 5. The revoked character in output is refused and reaches no effect.
        vec![delta("A"), done()],
    ];
    let mut rig = Rig::start(&pure_macro_case(), scripts);
    let t2 = rig.handle("T2");
    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1, "one silent round before publication");
    assert!(!suffix_text(&requests[0]).contains("A=T2.A"), "no character is advertised before Ring 1 publishes");
    assert!(rig.acts().is_empty(), "nothing ran before a macro existed");

    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "macro published: {:?}", rig.refused());
    assert!(rig.acts().is_empty(), "publishing binds, it does not act");

    // Hold the first click at the device before it starts; the second click
    // stays queued behind it in the kernel action scheduler.
    rig.device.hold_acts(true);
    let started = rig.host.deliver(Event::ExternalChannel { channel: "r2".to_owned() }, rig.now);
    assert_eq!(started, 1, "Ring 2 round started");
    rig.now += 1_000;
    assert!(
        rig.until(|rig| {
            rig.events("macro.invoked").len() == 1
                && rig.events("effect.queued").len() == 2
                && rig.device.held_tickets().len() == 1
        }),
        "the macro submitted both clicks and the first reached the device: queued={} dispatched={} acts={} held={} finished={}",
        rig.events("effect.queued").len(),
        rig.events("effect.dispatched").len(),
        rig.acts().len(),
        rig.device.held_tickets().len(),
        rig.events("macro.finished").len()
    );
    let acts_before_revoke = rig.acts().len();
    assert_eq!(acts_before_revoke, 1, "only the first click reached the device; the second is still queued: {:?}", rig.acts());
    assert_eq!(rig.events("effect.queued").len(), 2, "both macro clicks were accepted by the kernel");
    assert_eq!(rig.events("effect.dispatched").len(), 1, "only the first click was dispatched before revocation");
    assert!(rig.events("effect.applied").is_empty(), "the held click has not applied");
    assert!(rig.events("macro.finished").is_empty(), "the macro is still running");

    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "T2.A", 1)
        .into_iter()
        .find(|grant| grant.level == Level::Use)
        .expect("T2 holds the version-pinned use grant")
        .id;
    rig.host.macro_runner_mut().revoke(None, grant).expect("host revokes use");
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "revocation cancels the macro with queued work: {:?}",
        rig.refused()
    );
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "cancelled", "{}", finished[0].data);
    assert!(
        finished[0].data["outcome"].as_str().unwrap_or_default().contains("GrantRevoked"),
        "{}",
        finished[0].data
    );
    let steps = finished[0].data["steps"].to_string();
    assert!(!steps.contains("Done"), "no macro step succeeded after the revocation: {steps}");
    assert_eq!(rig.acts().len(), acts_before_revoke, "the queued click never reached the device: {:?}", rig.acts());
    assert!(rig.device.held_tickets().is_empty(), "the held device act was withdrawn");
    assert!(!rig.device.cancels().is_empty(), "the host sent a cancel for the queued work");
    assert!(
        rig.until(|rig| rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()),
        "the Ring 2 round settles after cancellation: {:?}",
        rig.refused()
    );
    assert_eq!(rig.events("effect.applied").len(), 0, "neither click applied: {:?}", rig.events("effect.applied"));
    assert_eq!(rig.events("macro.invoked").len(), 1, "no second invocation started");

    // The next round no longer advertises the revoked character, and a forged
    // or late character reaches no device effect.
    rig.deliver("r2");
    let requests = rig.transport.requests();
    let menu = suffix_text(&requests[3]);
    assert!(!menu.contains("A=T2.A"), "a revoked grant is not advertised: {menu}");
    rig.deliver("r2");
    assert_eq!(rig.transport.requests().len(), 5, "the revoked-character round was one request");
    assert_eq!(rig.acts().len(), acts_before_revoke, "the revoked character reached no new device effect");
    assert_eq!(rig.events("macro.invoked").len(), 1, "no second invocation started");
    assert_eq!(rig.events("macro.finished").len(), 1);
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the cancelled macro reported one refused intent: {refused:?}");
    assert_eq!(refused[0].data["reason"], "the macro was cancelled: GrantRevoked");
}

/// A click macro whose coordinates come from typed parameters.
fn click_macro_def(id: &str, required: bool) -> Value {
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
    json!({
        "id": id,
        "version": 1,
        "name": "click at typed coordinates",
        "description": "one parameterised click",
        "owner": "T1",
        "ring": "supervisor",
        "params": params,
        "returns": "bool",
        "steps": [
            {
                "id": "c",
                "after": [],
                "rights": ["hid"],
                "body": {"kind": "effect", "op": "click", "args": {"x": {"$param": "x"}, "y": {"$param": "y"}}, "resources": ["hid"], "high_risk": false}
            },
            {
                "id": "done",
                "after": ["c"],
                "rights": [],
                "body": {"kind": "return", "value": true}
            }
        ],
        "effects": {"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false},
        "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
        "budget": {"max_model_rounds": 0, "max_program_calls": 0, "max_effects": 1, "max_wall_ms": 2000, "max_steps": 8},
        "lifetime": {"ttl_ms": 600000, "max_invocations": 100},
        "required_rights": ["hid"]
    })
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

fn publisher() -> Value {
    json!({
        "slot": 0,
        "ring": "supervisor",
        "owner": "host",
        "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view", "signal"],
        "source": {"kind": "external", "external": {"channel": "r1"}},
        "limits": {"max_fires": 20, "expires_at_us": LATE},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Coordinate and publish macros."}], "tools": {"core": true, "tail": []}},
        "lifecycle": {"renew_mode": "auto"},
    })
}

fn functions_macro_case() -> String {
    let caller = json!({
        "slot": 1,
        "ring": "reactor",
        "owner": "T1",
        "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
        "source": {"kind": "external", "external": {"channel": "r2f"}},
        "limits": {"max_fires": 20, "expires_at_us": LATE},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {"blocks": [{"kind": "text", "text": "Call the granted macro with its arguments."}]},
        "output": {"macros": ["clickAtT2"], "free_text": false},
        "lifecycle": {"renew_mode": "auto"},
    });
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": [publisher(), caller],
    })
    .to_string()
}

#[test]
fn functions_macro_tool_passes_typed_arguments_and_refuses_missing_ones() {
    let define = define_args(click_macro_def("clickAtT2", true), None, &["T2"]);
    let scripts = vec![
        vec![answer("d1", "define", &define), done()],
        vec![
            answer("m1", "macro", &json!({"id": "clickAtT2", "args": [55, 66]}).to_string()),
            done(),
        ],
        vec![answer("m2", "macro", r#"{"id":"clickAtT2"}"#), done()],
    ];
    let mut rig = Rig::start(&functions_macro_case(), scripts);
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "the required-parameter macro published: {:?}", rig.refused());

    rig.deliver("r2f");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2);
    let names = tool_names(&requests[1]);
    assert!(names.contains(&"macro".to_owned()), "the live grant advertises the macro tool: {names:?}");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1), "the macro finished");
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the Function tool macro ran with the supplied args");
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((55.0, 66.0)));
    let finished = rig.events("macro.finished");
    assert_eq!(finished[0].data["kind"], "returned");
    assert!(rig.refused().is_empty(), "nothing refused on the valid call: {:?}", rig.refused());

    // The same Functions tool with no args must be refused before any effect:
    // the required parameters are never silently filled with null.
    let before = rig.refused().len();
    rig.deliver("r2f");
    let refused = rig.refused();
    assert_eq!(refused.len(), before + 1, "missing required arguments are refused: {:?}", refused);
    let reason = refused[before].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("macro `clickAtT2`") && reason.contains("refused"), "{reason}");
    assert_eq!(rig.acts().len(), 1, "the refused call reached no device act");
    assert_eq!(rig.events("macro.finished").len(), 1);
}

fn compact_required_case() -> String {
    let caller = json!({
        "slot": 1,
        "ring": "reactor",
        "owner": "T1",
        "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
        "source": {"kind": "external", "external": {"channel": "r2c"}},
        "limits": {"max_fires": 20, "expires_at_us": LATE},
        "target": {"kind": "llm"},
        "inference": {"protocol": "compact"},
        "input": {"blocks": [{"kind": "text", "text": "Call the granted macro."}], "tools": {"core": false, "tail": []}},
        "output": {"macros": ["7"], "free_text": false},
        "lifecycle": {"renew_mode": "auto"},
    });
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": [publisher(), caller],
    })
    .to_string()
}

#[test]
fn compact_macro_call_with_required_parameters_is_refused_before_any_effect() {
    let define = define_args(click_macro_def("7", true), None, &["T2"]);
    let scripts = vec![
        vec![answer("d1", "define", &define), done()],
        vec![delta("A 7;"), done()],
    ];
    let mut rig = Rig::start(&compact_required_case(), scripts);
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "the required-parameter macro published: {:?}", rig.refused());
    rig.deliver("r2c");
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the Compact call without arguments is explicitly refused: {refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("macro `7`"), "{reason}");
    assert!(reason.contains("refused"), "{reason}");
    assert!(rig.events("macro.invoked").is_empty(), "no invocation was started with empty args");
    assert!(rig.acts().is_empty(), "no click reached the device");
}

fn symbols_allowlist_case(allowlist: &str) -> String {
    let caller = json!({
        "slot": 1,
        "ring": "reactor",
        "execution": "macro_only",
        "owner": "T1",
        "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
        "source": {"kind": "external", "external": {"channel": "r2"}},
        "limits": {"max_fires": 20, "expires_at_us": LATE},
        "target": {"kind": "llm"},
        "inference": {"protocol": "symbols"},
        "input": {"blocks": [{"kind": "text", "text": "Only invoke the granted macro."}], "tools": {"core": false, "tail": []}},
        "output": {"actions": ["click"], "macros": [allowlist], "free_text": false},
        "lifecycle": {"renew_mode": "auto"},
    });
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": [publisher(), caller],
    })
    .to_string()
}

#[test]
fn symbols_binding_refuses_a_macro_that_requires_arguments_before_publishing() {
    let define = define_args(click_macro_def("clickAtT2", true), Some(("T2", "P")), &["T2"]);
    let scripts = vec![vec![answer("d1", "define", &define), done()]];
    let mut rig = Rig::start(&symbols_allowlist_case("clickAtT2"), scripts);
    rig.deliver("r1");
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the required-param Symbols bind is refused: {refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("bind `T2` code `P` refused"), "{reason}");
    assert!(reason.contains("requires parameter `x`"), "{reason}");
    assert!(reason.contains("Symbols character passes no arguments"), "{reason}");
    assert!(rig.events("macro.published").is_empty(), "nothing was published");
    assert_eq!(rig.host.macro_runner().registry().len(), 0, "the registry is empty");
    assert!(rig.host.macro_runner().grants().list(Principal::Trigger(rig.handle("T2")), "clickAtT2", 1).is_empty());
    assert!(rig.acts().is_empty());
}

#[test]
fn symbols_binding_allows_optional_defaults_and_runs_with_them() {
    let define = define_args(click_macro_def("clickAtT2", false), Some(("T2", "P")), &["T2"]);
    let scripts = vec![
        vec![answer("d1", "define", &define), done()],
        vec![delta("P"), done()],
    ];
    let mut rig = Rig::start(&symbols_allowlist_case("clickAtT2"), scripts);
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "optional defaults may bind: {:?}", rig.refused());
    rig.deliver("r2");
    assert!(rig.until(|rig| rig.events("macro.finished").len() == 1));
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the Symbols character ran the macro with its defaults");
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((33.0, 44.0)));
    assert!(rig.refused().is_empty(), "{:?}", rig.refused());
}

#[test]
fn macro_only_tier_refuses_a_binding_outside_the_output_allowlist() {
    // The pure-macro trigger's allowlist names T2.A; Ring 1 tries to bind a
    // different macro id to its character. Nothing may be published or bound.
    let define = json!({"target": "T2", "code": "B", "steps": [{"click": {"x": 5, "y": 6}}]}).to_string();
    let scripts = vec![vec![answer("d1", "define", &define), done()]];
    let mut rig = Rig::start(&pure_macro_case(), scripts);
    rig.deliver("r1");
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the bind is refused: {refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("is not in the target's output.macros allowlist"), "{reason}");
    assert!(rig.events("macro.published").is_empty());
    assert_eq!(rig.host.macro_runner().registry().len(), 0);
    assert!(rig.acts().is_empty());
}

#[test]
fn macro_only_recipe_survives_a_later_set_that_tries_to_add_static_tools() {
    // Ring 1 holds write on T2 and uses the full grammar to turn its tools
    // back on and add the static tap symbol. The policy bound to the Ring 2
    // recipe must keep the pure-macro shape: no function tools, no static
    // action character, no device effect from a forged symbol. A protocol
    // rewrite in the same patch is an immutable field: the whole set is
    // refused before any mutation; the tools-only edit still reaches the
    // locked recipe and is stripped by the pure-macro policy.
    let protocol_line = r#"set T2 {"input":{"blocks":[{"kind":"text","text":"only macros"},{"kind":"tools","params":{"names":["tap"]}}],"tools":{"core":true,"tail":["tap"]}},"inference":{"protocol":"functions"}}"#;
    let set_line = r#"set T2 {"input":{"blocks":[{"kind":"text","text":"only macros"},{"kind":"tools","params":{"names":["tap"]}}],"tools":{"core":true,"tail":["tap"]}}}"#;
    let scripts = vec![
        vec![answer("c0", "tg", &json!({"cmd": protocol_line}).to_string()), done()],
        vec![answer("c0", "tg", &json!({"cmd": set_line}).to_string()), done()],
        vec![done()],
        vec![delta("t"), done()],
    ];
    let mut rig = Rig::start(&pure_macro_case(), scripts);
    let t2 = rig.handle("T2");
    let before = rig.host.kernel().config(t2).unwrap().clone();
    let version = rig.host.kernel().config_version(t2);
    rig.deliver("r1");
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the protocol rewrite is refused whole: {refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert!(rig.host.kernel().macro_only(t2), "the locked pure-macro recipe stays intact after the refusal");
    assert_eq!(rig.host.kernel().config(t2).unwrap().to_value(), before.to_value(), "a refused set leaves no partial tools edit");
    assert_eq!(rig.host.kernel().config_version(t2), version, "a refused set does not bump the version");
    rig.command(1, set_line);
    let edited = rig.host.kernel().config(t2).unwrap().clone();
    assert!(edited.input.tools.core && edited.input.tools.tail == ["tap"], "the contract edit was accepted");
    assert_eq!(edited.inference.protocol, hyperreactor_kernel::contract::config::Protocol::Symbols, "the protocol stayed Symbols: no in-place rewrite");

    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 3, "refused protocol set, accepted tools set, pure-macro menu round");
    assert!(tool_names(&requests[2]).is_empty(), "no tool catalog may return: {:?}", tool_names(&requests[2]));
    let menu = suffix_text(&requests[2]);
    assert!(!menu.contains("t=tap here"), "static symbols stay stripped: {menu}");
    assert_eq!(rig.acts().len(), 0);

    rig.deliver("r2");
    assert_eq!(rig.transport.requests().len(), 4, "the forged character still opened one request");
    assert_eq!(rig.acts().len(), 0, "the static tap symbol is not bound in the pure-macro tier");
}



fn with_policy_grants(mut config: Value) -> String {
    let grants = config["triggers"][0]["root_grants"]
        .as_array_mut()
        .expect("T1 root grants");
    for right in ["read", "new", "copy", "reincarnate"] {
        grants.push(json!({"holder": "self", "target": "T2", "right": right}));
    }
    config.to_string()
}

#[test]
fn macro_only_empty_allowlist_after_set_is_fail_closed_end_to_end() {
    let set_line = r#"set T2 {"output":{"macros":[]}}"#;
    let legacy_b = json!({"target": "T2", "code": "B", "steps": [{"click": {"x": 5, "y": 6}}]}).to_string();
    let rogue = define_args(click_macro_def("rogue", false), None, &["T2"]);
    let scripts = vec![
        // 1. Publish A under the initial allowlist [T2.A].
        vec![
            answer(
                "d1",
                "define",
                &json!({"target": "T2", "code": "A", "steps": [{"click": {"x": 30, "y": 40}}]}).to_string(),
            ),
            done(),
        ],
        // 2. Authorised Ring 1 edit that clears the editable allowlist.
        vec![answer("s1", "tg", &json!({"cmd": set_line}).to_string()), done()],
        // 3. Attempt to bind a new macro B outside the cleared list.
        vec![answer("d2", "define", &legacy_b), done()],
        // 4. Attempt a rich publication that only grants the macro to T2.
        vec![answer("d3", "define", &rogue), done()],
        // 5. A clean Ring 2 round after the clear: no tools and no macro menu.
        vec![done()],
        // 6. Forged B output after the clear must not execute.
        vec![delta("B"), done()],
        // 7. The previously bound A is hidden too while the list is empty.
        vec![delta("A"), done()],
    ];
    let mut rig = Rig::start(&pure_macro_case(), scripts);
    let t2 = rig.handle("T2");
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "A was published: {:?}", rig.refused());
    assert!(rig.host.macro_bindings(t2).iter().any(|binding| binding.id == "T2.A" && binding.code == 'A'));

    rig.command(1, set_line);
    let edited = rig.host.kernel().config(t2).unwrap().clone();
    assert!(edited.output.macros.is_empty(), "the authorised contract edit was accepted");
    assert!(rig.host.kernel().macro_only(t2), "the locked pure-macro recipe policy survives the edit");
    assert!(rig.refused().is_empty(), "clearing the list itself is an accepted contract edit: {:?}", rig.refused());

    // Binding B is refused before publication, grant or character binding.
    let refused_before = rig.refused().len();
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "B was never published");
    assert_eq!(rig.refused().len(), refused_before + 1, "the B bind reports one refusal: {:?}", rig.refused());
    let reason = rig.refused().last().unwrap().data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("bind `T2` code `B` refused"), "{reason}");
    assert!(reason.contains("Allowlist") || reason.contains("allowlist"), "{reason}");
    assert!(reason.contains("pure-macro target with an empty allowlist"), "{reason}");
    assert!(rig.host.macro_runner().get("T2.B", 1).is_none(), "no T2.B version exists");
    assert!(rig.host.macro_runner().registry().get("T2.B", 1).is_none());
    assert!(rig.host.macro_bindings(t2).iter().all(|binding| binding.id != "T2.B"), "no B character was bound");
    assert!(rig.host.macro_bindings(t2).iter().all(|binding| binding.code != 'B'));
    assert!(
        rig.host.macro_runner().grants().list(Principal::Trigger(t2), "T2.B", 1).is_empty(),
        "no use grant was issued for T2.B"
    );

    // A rich definition that only names T2 as a grant target is refused at
    // the grant boundary before any publication.
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "rogue was never published");
    assert_eq!(rig.refused().len(), refused_before + 2, "the rich grant attempt reports one refusal: {:?}", rig.refused());
    let reason = rig.refused().last().unwrap().data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("grant target `T2`"), "{reason}");
    assert!(reason.contains("allowlist"), "{reason}");
    assert!(rig.host.macro_runner().get("rogue", 1).is_none());
    assert!(rig.host.macro_runner().grants().list(Principal::Trigger(t2), "rogue", 1).is_empty());
    assert!(rig.acts().is_empty(), "no publication/grant attempt produced a device act");

    // The next Ring 2 request must expose neither the new B nor the old A nor
    // the static tap that the authorised set wrote into the editable config.
    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 5, "r1 publish, r1 set, r1 refused B, r1 refused rogue, r2 menu: {requests:?}");
    let menu_request = &requests[4];
    assert!(tool_names(menu_request).is_empty(), "no tool catalog can return: {:?}", tool_names(menu_request));
    let menu = suffix_text(menu_request);
    assert!(!menu.contains("B=T2.B"), "the published-out B is not advertised: {menu}");
    assert!(!menu.contains("A=T2.A"), "the old binding is hidden while the allowlist is empty: {menu}");
    assert!(!menu.contains("t="), "no static symbol is offered: {menu}");
    assert!(rig.acts().is_empty(), "no action ran in the menu round");
    assert!(rig.events("macro.invoked").is_empty());

    rig.deliver("r2");
    assert_eq!(rig.transport.requests().len(), 6, "the forged B round is one request");
    assert!(rig.acts().is_empty(), "forged B executed no action");
    assert!(rig.events("macro.invoked").is_empty(), "forged B started no macro");

    rig.deliver("r2");
    assert_eq!(rig.transport.requests().len(), 7, "the old A round is one request");
    assert!(rig.acts().is_empty(), "A is not executable while the allowlist is empty");
    assert!(rig.events("macro.invoked").is_empty(), "the old binding started no macro");
    assert!(rig.events("macro.published").len() == 1, "no publication happened after the clear");
}

#[test]
fn macro_only_policy_follows_copy_and_reincarnate_after_an_authorised_set() {
    // The first attempt includes an immutable protocol rewrite and is refused
    // whole, leaving no tools or protocol change. The same tools edit without
    // that leaf is accepted into T2's stored contract config; the locked host
    // policy must follow it so copy/reincarnate cannot launder static tools.
    // One static tail tap (not duplicated in a tools block) keeps the
    // copy/reincarnate candidate bindable once patched back to symbols, which
    // is the laundering path.
    let protocol_line = r#"set T2 {"input":{"blocks":[{"kind":"text","text":"only macros"}],"tools":{"core":true,"tail":["tap"]}},"inference":{"protocol":"functions"}}"#;
    let set_line = r#"set T2 {"input":{"blocks":[{"kind":"text","text":"only macros"}],"tools":{"core":true,"tail":["tap"]}}}"#;
    let copy_line = r#"copy T2 {"source":{"kind":"external","external":{"channel":"r6"}},"inference":{"protocol":"symbols"}}"#;
    let reinc_line = r#"reincarnate T2 {"inference":{"protocol":"symbols"}}"#;
    let scripts = vec![
        vec![answer("s0", "tg", &json!({"cmd": protocol_line}).to_string()), done()],
        vec![answer("s1", "tg", &json!({"cmd": set_line}).to_string()), done()],
        vec![answer("s2", "tg", &json!({"cmd": copy_line}).to_string()), done()],
        vec![delta("t"), done()],
        vec![answer("s3", "tg", &json!({"cmd": reinc_line}).to_string()), done()],
        vec![delta("t"), done()],
    ];
    let config: Value = serde_json::from_str(&pure_macro_case()).unwrap();
    let config_text = with_policy_grants(config);
    let mut rig = Rig::start(&config_text, scripts);
    let old_t2 = rig.handle("T2");
    let before = rig.host.kernel().config(old_t2).unwrap().clone();
    let version = rig.host.kernel().config_version(old_t2);
    rig.deliver("r1");
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the protocol rewrite is refused whole: {refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert_eq!(rig.host.kernel().config(old_t2).unwrap().to_value(), before.to_value(), "a refused set leaves no partial tools edit");
    assert_eq!(rig.host.kernel().config_version(old_t2), version, "a refused set does not bump the version");
    assert!(rig.host.kernel().macro_only(old_t2), "T2 stays a pure-macro recipe after the refusal");

    rig.command(1, set_line);
    let edited = rig.host.kernel().config(old_t2).unwrap().clone();
    assert!(edited.input.tools.core && edited.input.tools.tail == ["tap"], "the authorised edit wrote static tools");
    assert_eq!(edited.inference.protocol, hyperreactor_kernel::contract::config::Protocol::Symbols, "the protocol stayed Symbols: no in-place rewrite");
    assert!(rig.host.kernel().macro_only(old_t2), "T2 stays a pure-macro recipe after set");

    rig.command(2, copy_line);
    let copied = rig.host.harness().resolve("T3").expect("copy creates the next free slot (T3)");
    assert_eq!(rig.host.kernel().ring(copied), Some(Ring::Reactor));
    assert!(rig.host.kernel().macro_only(copied), "the copied instance inherits the locked pure-macro policy");
    assert!(!rig.host.kernel().management_enabled(copied));
    let copied_config = rig.host.kernel().config(copied).unwrap().clone();
    assert!(
        copied_config.input.tools.core && copied_config.input.tools.tail == ["tap"],
        "the stored copied config still contains the injected tap; only the inherited policy neutralises it"
    );
    assert!(rig.acts().is_empty(), "copy itself acts on no device");

    rig.deliver("r6");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 4, "refused set, accepted set, copy, copied T6 round");
    let copied_request = &requests[3];
    assert!(tool_names(copied_request).is_empty(), "copied macro_only child exposes no functions: {:?}", tool_names(copied_request));
    let menu = suffix_text(copied_request);
    assert!(!menu.contains("t="), "copied child must not advertise the injected static tap: {menu}");
    assert!(rig.acts().is_empty(), "output `t` in the copied child executed zero actions");
    assert!(rig.events("macro.invoked").is_empty());

    rig.command(4, reinc_line);
    let new_t2 = rig.host.harness().resolve("T2.2").expect("reincarnate leaves a live T2.2 generation");
    assert_ne!(new_t2, old_t2, "reincarnate creates a fresh generation");
    assert_eq!(rig.host.kernel().ring(new_t2), Some(Ring::Reactor));
    assert!(rig.host.kernel().macro_only(new_t2), "the reincarnated generation inherits the locked pure-macro policy");
    let new_config = rig.host.kernel().config(new_t2).unwrap().clone();
    assert!(
        new_config.input.tools.core && new_config.input.tools.tail == ["tap"],
        "the stored reincarnated config still contains the injected tap"
    );
    assert!(rig.acts().is_empty(), "reincarnate itself acts on no device");

    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 6, "two set attempts, copy, copied round, reincarnate command, new T2 round");
    let new_request = &requests[5];
    assert!(tool_names(new_request).is_empty(), "the reincarnated pure-macro child exposes no functions: {:?}", tool_names(new_request));
    let menu = suffix_text(new_request);
    assert!(!menu.contains("t="), "the reincarnated child must not advertise the injected static tap: {menu}");
    assert!(rig.acts().is_empty(), "output `t` in the reincarnated child executed zero actions");
    assert!(rig.events("macro.invoked").is_empty());
}

#[test]
fn management_policy_follows_a_copied_supervisor_trigger() {
    let mut config: Value = serde_json::from_str(&ring1_case(Some(true), full_grants())).unwrap();
    {
        let grants = config["triggers"][0]["root_grants"].as_array_mut().unwrap();
        for right in ["read", "new", "copy"] {
            grants.push(json!({"holder": "self", "target": "T1", "right": right}));
        }
    }
    let copy_line = r#"copy T1 {"source":{"kind":"external","external":{"channel":"r6"}},"input":{"blocks":[{"kind":"text","text":"copied supervisor"}],"tools":{"core":true,"tail":["click"]}}}"#;
    let scripts = vec![
        vec![answer("s1", "tg", &json!({"cmd": copy_line}).to_string()), done()],
        vec![done()],
    ];
    let mut rig = Rig::start(&config.to_string(), scripts);
    rig.command(0, copy_line);
    let copied = rig.host.harness().resolve("T6").expect("copy creates the next free slot");
    assert_eq!(rig.host.kernel().ring(copied), Some(Ring::Supervisor));
    assert!(
        rig.host.kernel().management_enabled(copied),
        "the copied Supervisor inherits the host's full management grammar policy"
    );
    rig.deliver("r6");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2, "copy command then the copied Supervisor's round");
    let tg = tg_tool(&requests[1]);
    let description = tg["description"].as_str().unwrap_or_default();
    let full = Exposure::complete(ContractRing::Supervisor).grammar();
    assert!(description.contains(full), "the copied Supervisor still exposes the complete grammar: {description}");
    assert!(
        tg["parameters"]["properties"]["cmd"].get("enum").is_none(),
        "the copied Supervisor is not silently reduced to a renewal-only grammar"
    );
    assert!(rig.acts().is_empty(), "copy and exposure checks execute no device action");
}


#[test]
fn macro_only_policy_refuses_copy_and_reincarnate_that_cannot_carry_it() {
    // Carry a locked pure-macro recipe into a shape that cannot bear the
    // policy (a Supervisor Ring 1). Both commands must be refused as Invalid
    // before any mutation: no child, no retired generation, no device act.
    let copy_bad = r#"copy T2 {"identity":{"ring":"supervisor"},"inference":{"protocol":"symbols"}}"#;
    let reinc_bad = r#"reincarnate T2 {"identity":{"ring":"supervisor"},"inference":{"protocol":"symbols"}}"#;
    let scripts = vec![
        vec![answer("c1", "tg", &json!({"cmd": copy_bad}).to_string()), done()],
        vec![answer("c2", "tg", &json!({"cmd": reinc_bad}).to_string()), done()],
    ];
    let config: Value = serde_json::from_str(&pure_macro_case()).unwrap();
    let mut rig = Rig::start(&with_policy_grants(config), scripts);
    let t2 = rig.handle("T2");
    assert!(rig.host.kernel().macro_only(t2));

    rig.deliver("r1");
    assert_eq!(rig.refused().len(), 1, "copy to an incompatible shape is refused: {:?}", rig.refused());
    let reason = rig.refused()[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert!(rig.host.harness().resolve("T3").is_err(), "the refused copy left no new instance");
    assert_eq!(rig.host.harness().resolve("T2").ok(), Some(t2), "the source generation is unchanged");
    assert!(rig.host.kernel().macro_only(t2));
    assert!(rig.acts().is_empty(), "the refused copy produced no device action");
    assert!(rig.events("macro.invoked").is_empty());

    rig.deliver("r1");
    assert_eq!(rig.refused().len(), 2, "reincarnate to an incompatible shape is refused: {:?}", rig.refused());
    let reason = rig.refused()[1].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert_eq!(rig.host.harness().resolve("T2").ok(), Some(t2), "the old generation stays live after the refused reincarnate");
    assert!(rig.host.harness().resolve("T2.2").is_err(), "no new generation was installed");
    assert!(rig.host.kernel().macro_only(t2));
    assert_eq!(rig.host.kernel().config(t2).unwrap().output.macros, vec!["T2.A"], "the accepted config stays intact");
    assert!(rig.acts().is_empty(), "the refused reincarnate produced no device action");
    assert!(rig.events("macro.invoked").is_empty());
}

// --- Ring 2 macro selector tier: formal Host path over the public config ---

fn selector_case() -> String {
    json!({
        "device": {"url": "page.html"},
        "kernel": {"slots": 4},
        "tools": {"enabled": false},
        "panel": {"port": 0},
        "model": {"kind": "script", "path": "unused.json"},
        "triggers": [
            {
                "slot": 0,
                "ring": "supervisor",
                "management": true,
                "owner": "host",
                "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view", "signal"],
                "root_grants": [{"holder": "self", "target": "self", "right": "renew"}, {"holder": "self", "target": "T2", "right": "write"}],
                "source": {"kind": "external", "external": {"channel": "r1"}},
                "limits": {"max_fires": 10, "expires_at_us": LATE},
                "target": {"kind": "llm"},
                "inference": {"protocol": "functions"},
                "input": {"blocks": [{"kind": "text", "text": "Publish the fast macro."}], "tools": {"core": true, "tail": []}},
                "lifecycle": {"renew_mode": "auto"}
            },
            {
                "slot": 1,
                "ring": "reactor",
                "execution": "macro_selector",
                "owner": "T1",
                "rights": ["fire", "renew", "commit", "inference", "hid", "tts", "view"],
                "source": {"kind": "external", "external": {"channel": "r2"}},
                "limits": {"max_fires": 20, "expires_at_us": LATE},
                "target": {"kind": "llm"},
                "inference": {"protocol": "functions"},
                "input": {"blocks": [{"kind": "text", "text": "Select only an offered macro."}], "tools": {"core": false, "tail": []}},
                "output": {"actions": ["click"], "macros": ["fast"], "free_text": false},
                "lifecycle": {"renew_mode": "auto"}
            }
        ]
    })
    .to_string()
}

fn selector_define(id: &str, x: u32, y: u32, grant: Value) -> Value {
    json!({
        "macro": {
            "id": id,
            "version": 1,
            "name": id,
            "description": "selector macro",
            "owner": "T1",
            "ring": "supervisor",
            "params": [],
            "returns": "bool",
            "steps": [
                {"id": "s0", "after": [], "rights": ["hid"], "body": {"kind": "effect", "op": "click", "args": {"x": x, "y": y}, "resources": ["hid"], "high_risk": false}},
                {"id": "done", "after": ["s0"], "rights": [], "body": {"kind": "return", "value": true}}
            ],
            "effects": {"actions": ["click"], "resources": ["hid"], "max_effects": 1, "allow_high_risk": false},
            "data_scope": {"services": [], "origins": ["https://example.com"], "denied_origins": [], "read_only": false},
            "budget": {"max_model_rounds": 0, "max_program_calls": 0, "max_effects": 1, "max_wall_ms": 5000, "max_steps": 4},
            "lifetime": {},
            "required_rights": ["hid"]
        },
        "grant": grant
    })
}

#[test]
fn ring2_macro_selector_menu_runs_only_pinned_authorized_ops_without_tg() {
    let scripts = vec![
        // 0. Before publication: the selector has no tool at all.
        vec![done()],
        // 1. Ring 1 publishes fast and other, both granted to T2; only fast is in T2's allowlist.
        vec![
            answer("p1", "define", &selector_define("fast", 30, 40, json!(["T2"])).to_string()),
            answer("p2", "define", &selector_define("other", 1, 2, json!([])).to_string()),
            done(),
        ],
        // 2. Selector picks the only advertised version-pinned op.
        vec![answer("c1", "run", r#"{"op":"fast@1"}"#), done()],
        // 3. A granted but non-allowlisted macro is not callable.
        vec![answer("c2", "run", r#"{"op":"other@1"}"#), done()],
        // 4. An unadvertised version and an unpinned id are both refused.
        vec![answer("c3", "run", r#"{"op":"fast@2"}"#), done()],
        vec![answer("c4", "run", r#"{"op":"fast"}"#), done()],
        // 5. The grant is revoked after this round's menu snapshot was sent, before its call arrives.
        vec![Step::Wait(Duration::from_millis(150)), answer("c5", "run", r#"{"op":"fast@1"}"#), done()],
        // 6. After revocation the menu is empty; a forged call is refused.
        vec![done()],
        vec![answer("c6", "run", r#"{"op":"fast@1"}"#), done()],
    ];
    let mut rig = Rig::start(&selector_case(), scripts);
    let t2 = rig.handle("T2");
    assert!(rig.host.kernel().macro_selector(t2), "the formal plan installs the locked selector recipe");
    rig.deliver("r2");
    let request = rig.transport.requests().remove(0);
    assert_eq!(tool_names(&request), Vec::<String>::new(), "no macro or tg exists before publication");
    assert!(!tool_names(&request).iter().any(|name| name == "tg"));

    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 2, "Ring 1 published both macros: {:?}", rig.refused());
    assert!(rig.refused().is_empty(), "publication without a symbol binding is allowed: {:?}", rig.refused());
    // The host may grant use of another macro to T2; T2's output.macros
    // allowlist still excludes it from the selector menu and from invocation.
    rig.host
        .macro_runner_mut()
        .grant(None, Principal::Trigger(t2), "other", 1, Level::Use, rig.now)
        .expect("host can grant other to T2 directly");

    rig.deliver("r2");
    let requests = rig.transport.requests();
    // 0: pre-publication T2 round, 1: Ring 1 define round, 2: selector round.
    let selector_request = &requests[2];
    assert_eq!(tool_names(selector_request), vec!["run".to_owned()], "the only function tool is run");
    let tools = selector_request.tools.as_deref().expect("a tool catalog");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["parameters"]["properties"]["op"]["enum"], json!(["fast@1"]), "only the allowed, live-granted, version-pinned macro is advertised");
    assert!(!suffix_text(selector_request).contains("tg"), "no tg grammar is advertised");
    let acts = rig.acts();
    assert_eq!(acts.len(), 1, "the selected macro ran its one click");
    assert_eq!(acts[0].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)));
    let invoked = rig.events("macro.invoked");
    assert_eq!(invoked.len(), 1);
    assert_eq!(invoked[0].data["id"], "fast");
    assert_eq!(invoked[0].data["version"], 1);
    assert_eq!(rig.events("macro.finished").len(), 1);
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert!(rig.refused().is_empty(), "the advertised call was accepted: {:?}", rig.refused());

    // Non-allowlisted granted macro, unadvertised version, and unpinned id.
    rig.deliver("r2");
    rig.deliver("r2");
    rig.deliver("r2");
    let refused = rig.refused();
    assert_eq!(refused.len(), 3, "three forged ops were refused: {refused:?}");
    let reasons = refused.iter().map(|e| e.data["reason"].as_str().unwrap_or_default().to_owned()).collect::<Vec<_>>().join(" | ");
    assert!(reasons.contains("not allowed in this round"), "other@1 hit the allowlist: {reasons}");
    assert!(reasons.contains("unknown macro"), "fast@2 is not a published version: {reasons}");
    assert!(reasons.contains("not in this selector round's menu"), "fast without its pinned version was refused: {reasons}");
    assert_eq!(rig.acts().len(), 1, "forged ops reached no device action");
    assert_eq!(rig.events("macro.invoked").len(), 1, "forged ops invoked nothing");
    assert_eq!(rig.events("macro.finished").len(), 1);
    let requests = rig.transport.requests();
    for request in requests.iter().skip(3) {
        // Every later menu still advertises only fast@1.
        let menu = request.tools.as_ref().and_then(|t| t.first()).map(|t| t["parameters"]["properties"]["op"]["enum"].clone());
        assert_eq!(menu, Some(json!(["fast@1"])), "the menu does not change on forged calls");
    }

    // A stale in-flight menu snapshot still has to pass the live use-grant check.
    let before = rig.transport.requests().len();
    let refused_before = rig.refused().len();
    let started = rig.host.deliver(Event::ExternalChannel { channel: "r2".to_owned() }, rig.now);
    assert_eq!(started, 1, "selector round started");
    rig.now += 1_000;
    assert!(rig.until(|rig| rig.transport.requests().len() == before + 1), "the selector request opened with a live grant");
    let snapshot = rig.transport.requests()[before].tools.as_ref().unwrap()[0]["parameters"]["properties"]["op"]["enum"].clone();
    assert_eq!(snapshot, json!(["fast@1"]), "the snapshot advertised the op while the grant was live");
    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "fast", 1)
        .into_iter()
        .find(|grant| grant.level == Level::Use)
        .expect("T2 held the use grant")
        .id;
    rig.host.macro_runner_mut().revoke(None, grant).expect("host revokes use");
    assert!(rig.until(|rig| rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()), "the round with the revoked call settled");
    let refused = rig.refused();
    assert_eq!(refused.len(), refused_before + 1, "the stale op was refused after revocation: {refused:?}");
    let reason = refused.last().unwrap().data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("refused") && reason.contains("fast"), "the receivable refusal names the revoked macro: {reason}");
    assert_eq!(rig.acts().len(), 1, "the revoked in-flight call produced no click");
    assert_eq!(rig.events("macro.invoked").len(), 1);

    // The next menu is empty; a new forged call cannot reach the macro.
    rig.deliver("r2");
    let requests = rig.transport.requests();
    let after_revoke = &requests[before + 1];
    assert_eq!(tool_names(after_revoke), Vec::<String>::new(), "no run tool or tg after revocation");
    assert!(after_revoke.tools.as_deref().unwrap_or_default().is_empty());
    assert!(!suffix_text(after_revoke).contains("tg"));
    rig.deliver("r2");
    assert_eq!(rig.refused().len(), refused_before + 2, "the post-revoke forged call was refused: {:?}", rig.refused());
    assert_eq!(rig.acts().len(), 1, "no replay after revocation");
    assert_eq!(rig.events("macro.invoked").len(), 1);
    assert_eq!(rig.events("macro.finished").len(), 1);
}

/// A forged non-Macro Functions tool in a formal selector round must reach the
/// Host refusal gate even with kernel and archive grants armed. The refusal is
/// explicit (`intent.refused` plus an error tool receipt), the archive and
/// device stay untouched, and the round can only commit its empty lifecycle.
#[cfg(feature = "sqlite")]
#[test]
fn ring2_macro_selector_explicitly_refuses_forged_tools_despite_grants_and_archive() {
    use hyperreactor_kernel::history::Verb;
    let forged_define = define_args(click_macro_def("forged", false), None, &[]);
    let calls: Vec<(&str, String)> = vec![
        ("click", r#"{"x":30,"y":40}"#.to_owned()),
        ("dblclick", r#"{"x":30,"y":40}"#.to_owned()),
        ("move", r#"{"x":1,"y":1}"#.to_owned()),
        ("fill", r#"{"text":"forged"}"#.to_owned()),
        ("speak", r#"{"text":"forged"}"#.to_owned()),
        ("display", r#"{"text":"forged"}"#.to_owned()),
        ("announce", r#"{"text":"forged"}"#.to_owned()),
        ("capture", r#"{}"#.to_owned()),
        ("signal", r#"{"to":"T1","payload":{}}"#.to_owned()),
        ("call", r#"{"to":"T1","args":{}}"#.to_owned()),
        ("reply", r#"{"value":"forged"}"#.to_owned()),
        ("edit", r#"{"ops":[{"Keep":1}]}"#.to_owned()),
        ("sql", r#"{"query":"SELECT 1"}"#.to_owned()),
        ("tg", r#"{"cmd":"+"}"#.to_owned()),
        ("view", r#"{"mode":"wide","window":{"kind":"latest","count":1}}"#.to_owned()),
        ("trace", r#"{"op":"node","node":1}"#.to_owned()),
        ("define", forged_define.clone()),
        ("macro", r#"{"id":"fast@1"}"#.to_owned()),
        ("run", r#"{"macro":{"id":"fast@1"}}"#.to_owned()),
        ("text", r#"{"text":"forged"}"#.to_owned()),
        ("wait", r#"{"ms":1}"#.to_owned()),
        ("renew", r#"{}"#.to_owned()),
        ("end", r#"{}"#.to_owned()),
    ];
    let mut scripts = vec![
        vec![answer("p1", "define", &selector_define("fast", 30, 40, json!(["T2"])).to_string()), done()],
        vec![answer("ok", "run", r#"{"op":"fast@1"}"#), done()],
    ];
    let mut forged_script = calls.iter().enumerate().map(|(index, (name, args))| answer(&format!("f{index}"), name, args)).collect::<Vec<_>>();
    forged_script.push(done());
    scripts.push(forged_script);
    scripts.push(vec![done()]);
    let mut rig = Rig::start(&selector_case(), scripts);
    let t2 = rig.handle("T2");
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "fast is published: {:?}", rig.refused());
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1, "the legitimate pinned macro produced the only click");
    assert_eq!(rig.events("macro.invoked").len(), 1);
    assert!(rig.refused().is_empty(), "the legitimate selector call was accepted: {:?}", rig.refused());
    assert!(rig.host.archive().is_wired(), "the default sqlite archive is armed for this regression");
    // Round commits are handed to the archive's asynchronous writer. Flush
    // every legitimate commit accepted before this snapshot so a delayed
    // checkpoint cannot appear between the before/after counts and be
    // misattributed to the forged edit.
    assert!(rig.host.archive().await_writes(Duration::from_secs(5)), "pre-snapshot legitimate commits become visible");
    assert_eq!(rig.host.archive().pending_points(), 0, "no pre-snapshot checkpoint remains queued");
    assert!(rig.host.archive().caught_up(), "archive writer caught up before the armed snapshot");
    // Seed a real mapped checkpoint so the archive grants below are live on a
    // source node the forged edit would otherwise be allowed to rewrite.
    let base = hyperreactor_kernel::prompt::CachePoint::committed(vec![json!({"role":"assistant","content":"armed archive base"})], vec![], hyperreactor_kernel::inference::Protocol::Functions).unwrap();
    let head_before = rig.host.archive_mut().save(Some(t2), &base).expect("a mapped archive node for armed grants");
    assert_eq!(rig.host.archive().head(Some(t2)), Some(head_before));
    // Arm both layers: kernel grants and the archive ACL for Read and Edit.
    for right in ["read", "write"] {
        rig.host.allow_root(t2, t2, right).unwrap_or_else(|error| panic!("kernel grant {right}: {error}"));
        assert!(rig.host.harness().has(t2, t2, right), "kernel grant {right} is live");
    }
    let branch = rig.host.archive_mut().grant_branch_for(t2, Ring::Reactor, head_before, &[Verb::Read, Verb::Edit]).expect("archive grants for Read and Edit");
    assert!(branch > 0, "archive branch root for the armed Read/Edit grants: {branch}");
    let _ = rig.host.archive_mut().drain_events();
    let host_principal = hyperreactor_kernel::history::Principal::host();
    let checkpoints_before = rig.host.harness_mut().archive_mut().expect("archive").select_as(&host_principal, "SELECT count(*) AS n FROM checkpoints", &[]).unwrap()[0][0].as_i64().unwrap();
    let edits_before = rig.host.harness_mut().archive_mut().expect("archive").select_as(&host_principal, "SELECT count(*) AS n FROM edit_index", &[]).unwrap()[0][0].as_i64().unwrap();
    let commits_before = rig.events("round.committed").len();
    rig.deliver("r2");
    assert!(rig.host.archive().await_writes(Duration::from_secs(5)), "the refused round and its own lifecycle branch settle before attribution");
    assert_eq!(rig.host.archive().pending_points(), 0, "no accepted checkpoint remains queued after the forged round");
    assert!(rig.host.archive().caught_up(), "archive writer caught up before inspecting the forged round");
    let refused = rig.refused();
    assert_eq!(refused.len(), calls.len(), "every forged unadvertised tool is explicitly refused, none silently dropped: {refused:?}");
    for event in &refused {
        let reason = event.data["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("not offered in this macro selector round"), "reason names the selector whitelist: {reason}");
    }
    for op in ["click", "dblclick", "move", "fill", "speak", "display", "announce", "capture", "signal", "call", "reply", "edit", "sql", "tg", "view", "trace", "define", "text", "wait", "renew", "end"] {
        assert!(refused.iter().any(|event| event.data["op"] == op), "missing explicit refusal for {op}: {refused:?}");
    }
    assert_eq!(rig.acts().len(), 1, "no forged direct action reached the device");
    assert_eq!(rig.events("macro.invoked").len(), 1, "no forged define/macro invoked anything");
    assert_eq!(rig.events("macro.published").len(), 1, "forged define published nothing");
    assert!(rig.host.archive_mut().drain_events().is_empty(), "forged edit queued no archive event");
    let checkpoints_after = rig.host.harness_mut().archive_mut().expect("archive").select_as(&host_principal, "SELECT count(*) AS n FROM checkpoints", &[]).unwrap()[0][0].as_i64().unwrap();
    let edits_after = rig.host.harness_mut().archive_mut().expect("archive").select_as(&host_principal, "SELECT count(*) AS n FROM edit_index", &[]).unwrap()[0][0].as_i64().unwrap();
    assert_eq!(edits_after, edits_before, "forged edit appended no edit_index row");
    let committed = &rig.events("round.committed")[commits_before..];
    assert_eq!(committed.len(), 1, "only the refused selector round settles its lifecycle");
    for event in committed {
        assert_eq!(event.trigger, Some(t2));
        assert_eq!(event.data["effects"], 0, "refused tools committed zero effects: {}", event.data);
        assert_eq!(event.data["branch"], true, "the refusal receipts form the round's own normal branch");
    }
    // The barrier above makes the writer settle. The refused round itself still
    // archives its ordinary model-branch checkpoint containing the error tool
    // receipts; that legitimate lifecycle row is the ONLY checkpoint delta.
    // Attribute every new row by provenance: no edited_from/edited_into link,
    // no edit_index row, no ArchiveEvent::Edited, trigger T2 and parent is the
    // prior legitimate round (not the armed saved edit target).
    let checkpoint_rows = rig.host.harness_mut().archive_mut().expect("archive").select_as(&host_principal, "SELECT id,parent,edited_from,edited_into,run,trigger_id,turn_no,ring,creator FROM checkpoints ORDER BY id", &[]).unwrap();
    assert_eq!(checkpoint_rows.len() as i64, checkpoints_after, "one queried row per checkpoint count");
    assert_eq!(checkpoints_after, checkpoints_before + committed.len() as i64, "the only new checkpoint is the refused round's own normal branch commit; forged edit publishes none");
    let new_rows = &checkpoint_rows[checkpoints_before as usize..];
    assert_eq!(new_rows.len(), committed.len(), "all and only the lifecycle commit rows are new");
    for row in new_rows {
        assert!(row[2].is_null() && row[3].is_null(), "new checkpoint has no edited_from/edited_into link: {row:?}");
        assert_eq!(row[5], json!("T2"), "new lifecycle checkpoint belongs to selector T2");
        assert_ne!(row[1].as_i64(), Some(head_before), "lifecycle branch descends from the prior legitimate round, not the armed saved edit target: {row:?}");
    }
    // The refusal is returned as a failed function_call_output, not a SQL
    // result or an edit outcome. The next request carries those receipts back.
    rig.deliver("r2");
    let requests = rig.transport.requests();
    let returned = serde_json::to_string(&requests.last().unwrap().input).unwrap();
    assert!(returned.contains("function_call_output"), "refusals produce wire tool receipts: {returned}");
    assert!(returned.contains("not offered in this macro selector round"), "receipts state the selector refusal");
    assert!(returned.contains("tool `edit`") && returned.contains("tool `sql`"), "edit and sql each have an explicit error receipt");
    assert!(!returned.contains("[sql]"), "no forged SQL execution/result was returned");
    assert!(rig.host.archive_mut().drain_events().is_empty(), "still no archive edit after another round");
}

/// Selector menus are rebuilt from live versions, retirement, and executable
/// defaults. Old pinned ops stay refused; retiring the top version falls back
/// to a lower live granted version, while required-parameter macros are never
/// advertised and an all-retired menu exposes no tool at all.
#[test]
fn ring2_macro_selector_menu_tracks_versions_retirement_and_executable_defaults() {
    let mut cfg: Value = serde_json::from_str(&selector_case()).unwrap();
    cfg["triggers"][1]["output"]["macros"] = json!(["fast", "opt", "req"]);
    let opt = define_args(click_macro_def("opt", false), None, &["T2"]);
    let req = define_args(click_macro_def("req", true), None, &["T2"]);
    let scripts = vec![
        vec![answer("p1", "define", &selector_define("fast", 30, 40, json!(["T2"])).to_string()), done()],
        vec![answer("r1", "run", r#"{"op":"fast@1"}"#), done()],
        vec![
            answer("p2", "define", &{ let mut v = selector_define("fast", 31, 41, json!(["T2"])); v["macro"]["version"] = json!(2); v }.to_string()),
            answer("p3", "define", &opt),
            answer("p4", "define", &req),
            done(),
        ],
        vec![answer("stale", "run", r#"{"op":"fast@1"}"#), done()],
        vec![answer("r2", "run", r#"{"op":"fast@2"}"#), done()],
        vec![answer("fallback", "run", r#"{"op":"fast@1"}"#), done()],
        vec![answer("default", "run", r#"{"op":"opt@1"}"#), done()],
        vec![done()],
        vec![answer("retired", "run", r#"{"op":"fast@1"}"#), done()],
    ];
    let mut rig = Rig::start(&cfg.to_string(), scripts);
    let _t2 = rig.handle("T2");
    let menu = |rig: &Rig| -> Value {
        let request = rig.transport.requests().last().expect("a selector request").clone();
        if tool_names(&request) == vec!["run".to_owned()] {
            request.tools.as_ref().unwrap()[0]["parameters"]["properties"]["op"]["enum"].clone()
        } else {
            json!([])
        }
    };
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "v1 published: {:?}", rig.refused());
    rig.deliver("r2");
    assert_eq!(menu(&rig), json!(["fast@1"]));
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)));
    assert!(rig.refused().is_empty());
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 4, "v2, optional-default and required-param macros published: {:?}", rig.refused());
    let refused_before = rig.refused().len();
    rig.deliver("r2");
    assert_eq!(menu(&rig), json!(["fast@2", "opt@1"]), "newest granted v2 wins; optional defaults are runnable; required params are not advertised");
    assert_eq!(rig.refused().len(), refused_before + 1, "old pin fast@1 refused after v2 publication: {:?}", rig.refused());
    let stale_events = rig.refused();
    let stale_reason = stale_events.last().unwrap().data["reason"].as_str().unwrap_or_default();
    assert!(stale_reason.contains("not in this selector round's menu"), "stale pinned op names the menu guard: {stale_reason}");
    assert_eq!(rig.acts().len(), 1, "stale pin executed nothing");
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 2);
    assert_eq!(rig.acts()[1].at.map(|p| (p.x, p.y)), Some((31.0, 41.0)), "the valid v2 click ran");
    let invoked = rig.events("macro.invoked");
    assert_eq!((invoked[1].data["id"].as_str(), invoked[1].data["version"].as_u64()), (Some("fast"), Some(2)));
    assert!(rig.host.macro_runner_mut().retire(None, "fast", 2, rig.now).is_ok(), "host retires top v2");
    rig.deliver("r2");
    assert_eq!(menu(&rig), json!(["fast@1", "opt@1"]), "retiring v2 falls back to the still-live lower granted v1");
    assert_eq!(rig.acts().len(), 3);
    assert_eq!(rig.acts()[2].at.map(|p| (p.x, p.y)), Some((30.0, 40.0)), "fallback v1 ran its own click");
    rig.deliver("r2");
    assert_eq!(menu(&rig), json!(["fast@1", "opt@1"]));
    assert_eq!(rig.acts().len(), 4);
    assert_eq!(rig.acts()[3].at.map(|p| (p.x, p.y)), Some((33.0, 44.0)), "optional macro ran with its declared default parameters");
    let invoked = rig.events("macro.invoked");
    assert_eq!((invoked[3].data["id"].as_str(), invoked[3].data["version"].as_u64()), (Some("opt"), Some(1)));
    assert!(rig.host.macro_runner_mut().retire(None, "fast", 1, rig.now).is_ok());
    assert!(rig.host.macro_runner_mut().retire(None, "opt", 1, rig.now).is_ok());
    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert!(tool_names(requests.last().unwrap()).is_empty(), "retiring every offered version leaves no run tool");
    let refused_before = rig.refused().len();
    rig.deliver("r2");
    assert_eq!(rig.refused().len(), refused_before + 1, "retired pin refused: {:?}", rig.refused());
    let retired_events = rig.refused();
    let reason = retired_events.last().unwrap().data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("not in this selector round's menu"), "a call to a retired pin is refused by live menu: {reason}");
    assert_eq!(rig.acts().len(), 4, "no retired macro reached the device");
    assert_eq!(rig.events("macro.invoked").len(), 4);
}

/// The locked Functions macro_selector recipe follows copy. The derived
/// Trigger remains selector-only and, after an explicit host use grant for
/// its own principal, still offers just `run {"op":"fast@1"}`. Policy follows
/// the child, but Hid authority does not: execution fails closed.
#[test]
fn ring2_macro_selector_policy_follows_copy_without_laundering_authority() {
    let copy_line = r#"copy T2 {"source":{"kind":"external","external":{"channel":"r3"}}}"#;
    let scripts = vec![
        vec![answer("p1", "define", &selector_define("fast", 30, 40, json!(["T2"])).to_string()), done()],
        vec![answer("s2", "tg", &json!({"cmd": copy_line}).to_string()), done()],
        vec![answer("c1", "run", r#"{"op":"fast@1"}"#), done()],
    ];
    let config: Value = serde_json::from_str(&selector_case()).unwrap();
    let mut rig = Rig::start(&with_policy_grants(config), scripts);
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "fast published: {:?}", rig.refused());
    rig.command(1, copy_line);
    let copied = rig.host.harness().resolve("T3").expect("copy creates T3");
    assert_eq!(rig.host.kernel().ring(copied), Some(Ring::Reactor));
    assert!(rig.host.kernel().macro_selector(copied), "copied instance inherits the locked selector recipe");
    assert!(!rig.host.kernel().management_enabled(copied), "copy does not inherit toggleable management");
    assert!(rig.host.macro_runner_mut().grant(None, Principal::Trigger(copied), "fast", 1, Level::Use, rig.now).is_ok(), "host grants the selector op directly to copied T3 principal");
    rig.deliver("r3");
    let request = rig.transport.requests().last().unwrap().clone();
    assert_eq!(tool_names(&request), vec!["run".to_owned()], "copied selector exposes only run, never tap or tg");
    assert_eq!(request.tools.as_ref().unwrap()[0]["parameters"]["properties"]["op"]["enum"], json!(["fast@1"]), "copied selector refreshes its own version-pinned menu");
    assert!(rig.acts().is_empty(), "the copied child does not inherit Hid authority; its granted selector call cannot act: {:?}", rig.refused());
    let invoked = rig.events("macro.invoked");
    assert_eq!(invoked.len(), 1, "the copied selector did route its pinned run into the macro runner");
    assert_eq!((invoked[0].data["id"].as_str(), invoked[0].data["version"].as_u64(), invoked[0].data["caller"].as_str()), (Some("fast"), Some(1), Some("T3")));
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the copied child failed closed on missing Hid: {refused:?}");
    assert!(refused[0].data["reason"].as_str().unwrap_or_default().contains("the macro failed"), "copied authority is checked in the macro runner: {}", refused[0].data);
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert!(finished[0].data["steps"].to_string().contains("missing: RightsSpec([Hid])"), "copied authority is not laundered from the source Trigger: {}", finished[0].data);
}

/// Host withdrawal of the Ring-0 approval that lent a high-risk macro its
/// authority removes it from the selector menu. A stale pinned run is refused
/// and produces no click, while the ordinary approved run still executes once.
#[test]
fn ring2_macro_selector_withdrawn_high_risk_approval_removes_menu_and_refuses_stale_pin() {
    let mut cfg: Value = serde_json::from_str(&selector_case()).unwrap();
    cfg["triggers"][0]["ring"] = json!("system");
    cfg["triggers"][0].as_object_mut().unwrap().remove("management");
    cfg["triggers"][1]["output"]["macros"] = json!(["gated"]);
    let mut def = selector_define("gated", 50, 60, json!(["T2"]));
    def["macro"]["steps"][0]["body"]["high_risk"] = json!(true);
    def["macro"]["effects"]["allow_high_risk"] = json!(true);
    let scripts = vec![
        vec![answer("p1", "define", &def.to_string()), done()],
        vec![answer("approved", "run", r#"{"op":"gated@1"}"#), done()],
        vec![done()],
        vec![answer("stale", "run", r#"{"op":"gated@1"}"#), done()],
    ];
    let mut rig = Rig::start(&cfg.to_string(), scripts);
    let t1 = rig.handle("T1");
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), true), "Ring-0 T1 is the host-authorized approver");
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "approved high-risk macro published: {:?}", rig.refused());
    assert!(rig.host.macro_runner().get("gated", 1).is_some_and(|entry| !entry.is_approval_revoked()));
    rig.deliver("r2");
    assert_eq!(rig.acts().len(), 1, "the approved high-risk macro executed its click: {:?}", rig.refused());
    assert_eq!(rig.acts()[0].at.map(|p| (p.x, p.y)), Some((50.0, 60.0)));
    assert!(rig.host.macro_runner_mut().set_approver(Principal::Trigger(t1), false), "host withdraws the approval it lent");
    assert!(rig.host.macro_runner().get("gated", 1).is_some_and(|entry| entry.is_approval_revoked()), "the published entry records withdrawn approval");
    rig.deliver("r2");
    let request = rig.transport.requests().last().unwrap().clone();
    assert!(tool_names(&request).is_empty(), "approval withdrawal removes the run menu");
    let refused_before = rig.refused().len();
    rig.deliver("r2");
    assert_eq!(rig.refused().len(), refused_before + 1, "the stale pinned run is explicitly refused: {:?}", rig.refused());
    let last = rig.refused();
    let reason = last.last().unwrap().data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("not in this selector round's menu"), "the withdrawn approval is not selectable: {reason}");
    assert_eq!(rig.acts().len(), 1, "no post-withdrawal click reached the device");
    assert_eq!(rig.events("macro.invoked").len(), 1, "only the approved invocation started");
}

/// Lifecycle: a selector is copied, then the original selector is
/// reincarnated with a valid source patch. Both derived recipes must stay
/// locked, menu-refreshed and authority must not be laundered from the source.
/// A protocol rewrite in the reincarnate patch is an invalid selector edit
/// (the locked prefix is Functions), not a copy/reincarnate defect.
#[test]
fn ring2_macro_selector_copy_then_reincarnate_keeps_lock_and_menu() {
    let copy_line = r#"copy T2 {"source":{"kind":"external","external":{"channel":"r3"}}}"#;
    let reinc_line = r#"reincarnate T2 {"source":{"kind":"external","external":{"channel":"r4"}}}"#;
    // A return-only macro needs no Host-granted Hid authority, so the copied
    // and reincarnated selectors can complete their pinned call and receipt
    // without inheriting device rights. Existing copy/no-laundering tests
    // separately prove Hid authority is not inherited.
    let mut lifecycle_def = selector_define("fast", 30, 40, json!(["T2"]));
    lifecycle_def["macro"]["description"] = json!("return-only selector lifecycle macro");
    lifecycle_def["macro"]["steps"] = json!([
        {"id": "ret", "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    lifecycle_def["macro"]["required_rights"] = json!([]);
    let scripts = vec![
        vec![answer("p1", "define", &lifecycle_def.to_string()), done()],
        vec![answer("s2", "tg", &json!({"cmd": copy_line}).to_string()), done()],
        vec![answer("s3", "tg", &json!({"cmd": reinc_line}).to_string()), done()],
        vec![answer("c3", "run", r#"{"op":"fast@1"}"#), done()],
        vec![answer("c4", "run", r#"{"op":"fast@1"}"#), done()],
    ];
    let config: Value = serde_json::from_str(&selector_case()).unwrap();
    let mut rig = Rig::start(&with_policy_grants(config), scripts);
    let old = rig.handle("T2");
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "fast published: {:?}", rig.refused());
    rig.command(1, copy_line);
    let copied = rig.host.harness().resolve("T3").expect("copy creates T3");
    assert!(rig.host.kernel().macro_selector(copied), "copied selector inherits the lock");
    assert!(!rig.host.kernel().management_enabled(copied), "copy does not inherit toggleable management");
    assert!(
        rig.host.macro_runner().grants().list(Principal::Trigger(copied), "fast", 1).is_empty(),
        "copy does not inherit the source's use grant"
    );
    rig.command(2, reinc_line);
    assert!(rig.refused().is_empty(), "selector after copy must reincarnate cleanly: {:?}", rig.refused());
    let next = rig.host.harness().resolve("T2.2").expect("reincarnate creates T2.2");
    assert_ne!(next, old);
    assert!(rig.host.kernel().macro_selector(next), "reincarnated selector keeps the lock");
    assert!(rig.host.kernel().macro_selector(copied), "the copied selector still keeps the lock");
    assert!(!rig.host.kernel().management_enabled(next));
    assert!(
        rig.host.macro_runner().grants().list(Principal::Trigger(next), "fast", 1).is_empty(),
        "a new generation does not inherit the old generation's use grant"
    );
    assert!(rig.host.kernel().config(next).is_some_and(|c| c.output.macros == ["fast"]));
    assert!(rig.acts().is_empty(), "copy and reincarnate itself act on no device");

    // The host grants the pinned op to both derived principals; each child
    // refreshes its own menu instead of reusing the source's routes.
    assert!(rig.host.macro_runner_mut().grant(None, Principal::Trigger(copied), "fast", 1, Level::Use, rig.now).is_ok());
    assert!(rig.host.macro_runner_mut().grant(None, Principal::Trigger(next), "fast", 1, Level::Use, rig.now).is_ok());
    rig.deliver("r3");
    let copied_request = rig.transport.requests().last().unwrap().clone();
    assert_eq!(tool_names(&copied_request), vec!["run".to_owned()], "copied selector exposes only run, never tap or tg");
    assert_eq!(
        copied_request.tools.as_ref().unwrap()[0]["parameters"]["properties"]["op"]["enum"],
        json!(["fast@1"]),
        "copied selector refreshes its own version-pinned menu"
    );
    assert!(rig.refused().is_empty(), "the copied selector completed its pinned call: {:?}", rig.refused());
    assert_eq!(rig.events("macro.invoked").len(), 1);
    assert_eq!(rig.events("macro.finished").len(), 1);
    assert_eq!(rig.events("macro.finished")[0].data["kind"], "returned");
    assert!(rig.events("macro.finished")[0].data["steps"].to_string().contains("Done"));

    rig.deliver("r4");
    let next_request = rig.transport.requests().last().unwrap().clone();
    assert_eq!(tool_names(&next_request), vec!["run".to_owned()], "reincarnated selector exposes only run");
    assert_eq!(
        next_request.tools.as_ref().unwrap()[0]["parameters"]["properties"]["op"]["enum"],
        json!(["fast@1"]),
        "reincarnated selector refreshes its own version-pinned menu"
    );
    assert!(!suffix_text(&next_request).contains("tg"), "no tg in the reincarnated selector request");
    assert!(rig.refused().is_empty(), "the reincarnated selector completed its pinned call: {:?}", rig.refused());
    assert_eq!(rig.acts().len(), 0, "lifecycle macros are return-only and act on no device");
    assert_eq!(rig.events("macro.invoked").len(), 2, "one call from T3 and one from T2.2");
    assert_eq!(rig.events("macro.finished").len(), 2, "each derived selector has its own receipt");
    let finished = rig.events("macro.finished");
    assert!(finished.iter().all(|e| e.data["kind"] == "returned"), "{finished:?}");
    assert!(finished.iter().all(|e| e.data["value"] == true));
    // Each invocation came from its own derived principal; the source T2 was
    // retired by the reincarnation and issued no post-reincarnation call.
    let invoked = rig.events("macro.invoked");
    assert!(invoked.iter().all(|e| e.data["id"] == "fast" && e.data["version"] == 1));
    assert!(invoked.iter().any(|e| e.data["caller"] == "T3"));
    assert!(invoked.iter().any(|e| e.data["caller"] == "T2.2" || e.data["caller"] == "T2"));
}

/// Root-cause guard for the exploratory "management Invalid": after copy,
/// a reincarnate patch that rewrites the locked selector protocol to symbols
/// conflicts with the inherited Functions prefix and is refused before any
/// mutation. The old selector generation and its lock stay live; no copy or
/// protocol rewrite can launder the locked recipe.
#[test]
fn ring2_macro_selector_reincarnate_protocol_rewrite_is_invalid_and_fail_closed() {
    let copy_line = r#"copy T2 {"source":{"kind":"external","external":{"channel":"r3"}}}"#;
    let reinc_line = r#"reincarnate T2 {"inference":{"protocol":"symbols"}}"#;
    let scripts = vec![
        vec![answer("p1", "define", &selector_define("fast", 30, 40, json!(["T2"])).to_string()), done()],
        vec![answer("s2", "tg", &json!({"cmd": copy_line}).to_string()), done()],
        vec![answer("s3", "tg", &json!({"cmd": reinc_line}).to_string()), done()],
    ];
    let config: Value = serde_json::from_str(&selector_case()).unwrap();
    let mut rig = Rig::start(&with_policy_grants(config), scripts);
    let old = rig.handle("T2");
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "fast published: {:?}", rig.refused());
    rig.command(1, copy_line);
    let copied = rig.host.harness().resolve("T3").expect("copy creates T3");
    assert!(rig.host.kernel().macro_selector(copied));
    rig.deliver("r1");
    let refused = rig.refused();
    assert_eq!(refused.len(), 1, "the protocol rewrite reincarnate is refused: {refused:?}");
    let reason = refused[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("management command was refused") && reason.contains("Invalid"), "{reason}");
    assert!(rig.host.harness().resolve("T2.2").is_err(), "the refused reincarnate installed no generation");
    assert_eq!(rig.host.harness().resolve("T2").ok(), Some(old), "the old selector generation stays live");
    assert!(rig.host.kernel().macro_selector(old), "the old selector lock stays intact");
    assert!(rig.host.kernel().macro_selector(copied), "the copied selector stays locked");
    assert!(rig.host.kernel().config(old).is_some_and(|c| c.inference.protocol == hyperreactor_kernel::contract::config::Protocol::Functions), "the locked selector config stays Functions");
    assert!(rig.acts().is_empty());
    assert!(rig.events("macro.invoked").is_empty());
}

/// The locked selector recipe carries at most 64 version-pinned ops. A 64-op
/// allowlist (the documented and schema-enforced maximum) is advertised
/// verbatim in the single `run` tool, while a 65-op allowlist is refused at
/// configuration validation before any menu can exist.
#[test]
fn ring2_macro_selector_menu_advertises_all_64_allowlisted_ops_and_config_caps_allowlist() {
    let ids: Vec<String> = (0..64).map(|i| format!("m{i:02}")).collect();
    let mut config: Value = serde_json::from_str(&selector_case()).unwrap();
    config["triggers"][1]["output"]["macros"] = json!(ids);
    let mut events: Vec<Step> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            answer(
                &format!("p{i}"),
                "define",
                &selector_define(id, i as u32, 40, json!(["T2"])).to_string(),
            )
        })
        .collect();
    events.push(done());
    let scripts = vec![events, vec![done()]];
    let mut rig = Rig::start(&with_policy_grants(config.clone()), scripts);
    let t2 = rig.handle("T2");
    assert!(rig.host.kernel().macro_selector(t2));
    rig.deliver("r1");
    assert_eq!(
        rig.events("macro.published").len(),
        64,
        "Ring 1 published every allowlisted macro: {:?}",
        rig.refused()
    );
    assert!(
        rig.refused().is_empty(),
        "publishing is clean: {:?}",
        rig.refused()
    );
    rig.deliver("r2");
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2, "Ring 1 plus one selector round");
    let selector_request = &requests[1];
    let expected: Vec<String> = ids.iter().map(|id| format!("{id}@1")).collect();
    assert_eq!(
        tool_names(selector_request),
        vec!["run".to_owned()],
        "the capped selector still offers its one run tool"
    );
    let tools = selector_request.tools.as_deref().expect("a tool catalog");
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0]["parameters"]["properties"]["op"]["enum"],
        json!(expected),
        "all 64 version-pinned ops are advertised in allowlist order"
    );
    assert!(
        !suffix_text(selector_request).contains("tg"),
        "no tg grammar is advertised"
    );
    assert!(
        rig.acts().is_empty(),
        "no macro ran in this quiet selector round"
    );
    assert!(
        rig.events("macro.invoked").is_empty(),
        "no selector call was issued"
    );

    // The 65th allowlist entry is rejected by the shared contract validator,
    // matching the selector recipe's own 64-op cap.
    let mut too_many = config;
    let mut ids65 = ids;
    ids65.push("m64".to_owned());
    too_many["triggers"][1]["output"]["macros"] = json!(ids65);
    let errors = HostConfig::check(&with_policy_grants(too_many), NOW)
        .expect_err("65 allowlist entries exceed the documented cap");
    let text = format!("{errors:?}");
    assert!(
        text.contains("triggers[1].output.macros") && text.contains("at most 64 items, got 65"),
        "the 65-item allowlist is refused at output.macros: {text}"
    );
}

/// Direct checks of the public selector route setter: only a locked Ring 2
/// Functions macro_only recipe may take ops; the 64-op cap, non-empty/UTF-8
/// byte-length/control-character/duplicate validation, and ineligible recipe
/// shapes all fail closed.
#[test]
fn ring2_macro_selector_ops_validation_rejects_malformed_and_ineligible_recipes() {
    let config: Value = serde_json::from_str(&selector_case()).unwrap();
    let mut rig = Rig::start(&with_policy_grants(config), Vec::new());
    let t1 = rig.handle("T1");
    let t2 = rig.handle("T2");
    assert!(rig.host.kernel().macro_selector(t2));

    let ops64: Vec<String> = (0..64).map(|i| format!("op-{i:02}@1")).collect();
    let mut ops65 = ops64.clone();
    ops65.push("op-64@1".to_owned());
    let op256 = "a".repeat(256);
    let op257 = "a".repeat(257);
    let multibyte256 = format!("{}ab", "é".repeat(127));
    let multibyte257 = format!("{}abc", "é".repeat(127));
    {
        let k = rig.host.kernel_mut();
        assert!(
            !k.set_macro_selector_ops(t1, &["op@1".to_owned()]),
            "a Supervisor handle cannot take selector ops"
        );
        assert!(
            k.set_macro_selector_ops(t2, &ops64),
            "64 unique ops are accepted"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &ops65),
            "65 ops exceed the documented cap"
        );
        assert!(
            k.set_macro_selector_ops(t2, &[]),
            "the empty fail-closed menu is always valid"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &["".to_owned()]),
            "an empty op is refused"
        );
        assert!(
            k.set_macro_selector_ops(t2, &[op256]),
            "an op of exactly 256 bytes is accepted"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &[op257]),
            "an op over 256 bytes is refused"
        );
        assert!(
            k.set_macro_selector_ops(t2, &[multibyte256]),
            "256 UTF-8 bytes of multibyte text is accepted"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &[multibyte257]),
            "257 UTF-8 bytes of multibyte text is refused"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &["op\nnext@1".to_owned()]),
            "an op with a control character is refused"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &["op\u{7f}@1".to_owned()]),
            "a DEL control character is refused"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &["dup@1".to_owned(), "dup@1".to_owned()]),
            "duplicate ops are refused"
        );
        assert!(
            !k.set_macro_selector_ops(t2, &["ok@1".to_owned(), "ok@1".to_owned()]),
            "a duplicate later in the list is refused"
        );
        assert!(
            k.set_macro_selector_ops(t2, &["b@1".to_owned(), "a@1".to_owned()]),
            "any valid order is accepted"
        );
    }
    // Turning off the host-locked pure-macro policy makes the recipe ineligible.
    assert!(rig.host.kernel_mut().set_macro_only(t2, false));
    assert!(!rig.host.kernel().macro_selector(t2));
    assert!(
        !rig.host
            .kernel_mut()
            .set_macro_selector_ops(t2, &["a@1".to_owned()]),
        "an unlocked recipe cannot take selector ops"
    );
    assert!(rig.host.kernel_mut().set_macro_only(t2, true));
    assert!(rig.host.kernel().macro_selector(t2));
    assert!(
        rig.host
            .kernel_mut()
            .set_macro_selector_ops(t2, &["a@1".to_owned()]),
        "relocking restores eligibility"
    );

    // A Symbols-protocol macro_only recipe is locked to the Symbols tier and
    // must never accept selector ops (nor become a Functions selector).
    let pure_config: Value = serde_json::from_str(&pure_macro_case()).unwrap();
    let mut symbols = Rig::start(&with_policy_grants(pure_config), Vec::new());
    let symbols_t2 = symbols.handle("T2");
    assert!(symbols.host.kernel().macro_only(symbols_t2));
    assert!(!symbols.host.kernel().macro_selector(symbols_t2));
    assert!(
        !symbols
            .host
            .kernel_mut()
            .set_macro_selector_ops(symbols_t2, &["a@1".to_owned()]),
        "a Symbols macro_only recipe cannot take selector ops"
    );
}

/// Test-local transport with a real worker-thread hold/gate. Normal requests
/// deliver their events like a script; the gated request blocks its worker on
/// a condition variable until the test opens the gate (only after the Host has
/// reported cancellation), then deliberately tries to deliver its late events
/// to the EventSink and records how many attempts were attempted/delivered.
/// There are no fixed sleeps in the assertion path.
#[derive(Clone)]
struct GateTransport {
    inner: Arc<GateInner>,
}
struct GateInner {
    state: Mutex<GateState>,
    cv: Condvar,
    requests: Mutex<Vec<ModelRequest>>,
    events: Vec<Vec<TransportEvent>>,
    gate_index: usize,
    late: Vec<TransportEvent>,
}
#[derive(Clone, Copy, Default)]
struct GateState {
    held: bool,
    open: bool,
    finished: usize,
    late_attempted: usize,
    late_delivered: usize,
}
impl GateTransport {
    fn new(events: Vec<Vec<TransportEvent>>, gate_index: usize, late: Vec<TransportEvent>) -> Self {
        Self {
            inner: Arc::new(GateInner {
                state: Mutex::new(GateState::default()),
                cv: Condvar::new(),
                requests: Mutex::new(Vec::new()),
                events,
                gate_index,
                late,
            }),
        }
    }
    fn requests(&self) -> Vec<ModelRequest> {
        self.inner.requests.lock().unwrap().clone()
    }
    fn state(&self) -> GateState {
        *self.inner.state.lock().unwrap()
    }
    /// Block until the gated worker reports that it is parked at the gate.
    fn wait_held(&self) {
        let mut state = self.inner.state.lock().unwrap();
        while !state.held {
            state = self.inner.cv.wait(state).unwrap();
        }
    }
    /// Open the gate exactly once; the waiting worker then tries its late events.
    fn release(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.open = true;
        self.inner.cv.notify_all();
    }
    /// Block until at least `count` transport workers have finished.
    fn wait_finished(&self, count: usize) -> GateState {
        let mut state = self.inner.state.lock().unwrap();
        while state.finished < count {
            state = self.inner.cv.wait(state).unwrap();
        }
        *state
    }
}
impl ModelTransport for GateTransport {
    fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        let index = {
            let mut requests = self.inner.requests.lock().unwrap();
            requests.push(request);
            requests.len() - 1
        };
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            if index == inner.gate_index {
                {
                    let mut state = inner.state.lock().unwrap();
                    state.held = true;
                    inner.cv.notify_all();
                    while !state.open {
                        state = inner.cv.wait(state).unwrap();
                    }
                }
                // The gate is opened by the test only after the Host reported
                // cancellation. Ignore the cancel token on purpose: this worker
                // represents a slow upstream that really sends its late events.
                let mut delivered = 0usize;
                for event in &inner.late {
                    if sink.send(event.clone()) {
                        delivered += 1;
                    }
                }
                let mut state = inner.state.lock().unwrap();
                state.late_attempted += inner.late.len();
                state.late_delivered += delivered;
                state.finished += 1;
                inner.cv.notify_all();
            } else {
                let events = inner.events.get(index).cloned().unwrap_or_default();
                for event in events {
                    let _ = sink.send(event);
                }
                let mut state = inner.state.lock().unwrap();
                state.finished += 1;
                inner.cv.notify_all();
            }
        });
    }
}

/// The same formal configuration rig as `Rig::start`, with the test-supplied
/// model transport instead of a scripted one. `Rig.transport` stays an unused
/// empty script so the existing polling helpers remain unchanged.
fn rig_with_model(config_text: &str, model: Arc<dyn ModelTransport + Send + Sync>) -> Rig {
    let (mut config, resolved) = HostConfig::check(config_text, NOW)
        .unwrap_or_else(|errors| panic!("configuration refused: {errors:#?}"));
    config.security.policy = open_policy();
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ScriptedTransport::new(Vec::new());
    let host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output,
            model: Some(model),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut rig = Rig {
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
            .register_planned(trigger, rig.now)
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

/// A selector can start a slow macro; revoking the live use grant after
/// invocation start cancels the in-progress macro. The post-model click step
/// never starts. A gated transport worker is released only after the Host
/// reports cancellation, then really tries to deliver late TextDelta+Completed
/// events; both are attempted and both hit the closed receiver, with no
/// re-settlement, no click and no replay.
#[test]
fn ring2_macro_selector_slow_macro_live_grant_revoke_cancels_in_progress_without_replay() {
    let mut def = selector_define("fast", 30, 40, json!(["T2"]));
    def["macro"]["description"] = json!("slow selector macro");
    def["macro"]["steps"] = json!([
        {"id": "ask", "rights": ["inference"], "output": {"name": "answer", "ty": "text"},
         "body": {"kind": "model", "prompt": "slow answer", "effort": "low", "tools": [], "inputs": []}},
        {"id": "click", "after": ["ask"], "rights": ["hid"],
         "body": {"kind": "effect", "op": "click", "args": {"x": 30, "y": 40}, "resources": ["hid"], "high_risk": false}},
        {"id": "done", "after": ["click"], "rights": [], "body": {"kind": "return", "value": true}}
    ]);
    def["macro"]["budget"] = json!({"max_model_rounds": 1, "max_program_calls": 0, "max_effects": 1, "max_wall_ms": 5000, "max_steps": 4});
    def["macro"]["required_rights"] = json!(["inference", "hid"]);
    let define_call = TransportEvent::FunctionArgsDone {
        call_id: "p1".to_owned(),
        name: "define".to_owned(),
        arguments: def.to_string(),
    };
    let run_call = TransportEvent::FunctionArgsDone {
        call_id: "c1".to_owned(),
        name: "run".to_owned(),
        arguments: r#"{"op":"fast@1"}"#.to_owned(),
    };
    let completed = TransportEvent::Completed { usage: None };
    let events = vec![
        // request 0: Ring 1 publish.
        vec![define_call, completed.clone()],
        // request 1: selector round chooses the pinned op.
        vec![run_call.clone(), completed.clone()],
        // request 2 is the gated slow macro model request (events supplied below).
        vec![],
        // request 3: selector round after revocation (empty menu).
        vec![completed.clone()],
        // request 4: forged post-revocation run call.
        vec![run_call, completed.clone()],
    ];
    let late = vec![
        TransportEvent::TextDelta("late".to_owned()),
        completed,
    ];
    let gate = GateTransport::new(events, 2, late);
    let config: Value = serde_json::from_str(&selector_case()).unwrap();
    let mut rig = rig_with_model(&with_policy_grants(config), Arc::new(gate.clone()));
    let t2 = rig.handle("T2");
    rig.deliver("r1");
    assert_eq!(rig.events("macro.published").len(), 1, "slow macro published: {:?}", rig.refused());
    assert!(rig.refused().is_empty());
    assert!(!gate.state().held, "the slow macro request has not started yet");

    // Start the selector round without settling; wait until the macro is
    // invoked and its slow model request worker is parked at the gate.
    let started = rig.host.deliver(Event::ExternalChannel { channel: "r2".to_owned() }, rig.now);
    assert_eq!(started, 1, "selector round started");
    rig.now += 1_000;
    assert!(
        rig.until(|rig| rig.events("macro.invoked").len() == 1 && gate.requests().len() >= 3),
        "the macro started its slow model request: {:?}",
        rig.refused()
    );
    gate.wait_held();
    let parked = gate.state();
    assert!(parked.held && !parked.open, "the slow model worker is parked at the deterministic gate");
    assert_eq!(parked.late_attempted, 0, "no late event was attempted before revocation");
    assert_eq!(parked.late_delivered, 0);
    assert!(rig.events("macro.finished").is_empty(), "the slow macro is in progress");
    assert_eq!(rig.acts().len(), 0, "no click has happened while the model step is pending");
    assert_eq!(gate.requests().len(), 3, "publish, selector round, slow macro model request");

    let grant = rig
        .host
        .macro_runner()
        .grants()
        .list(Principal::Trigger(t2), "fast", 1)
        .into_iter()
        .find(|grant| grant.level == Level::Use)
        .expect("T2 holds the live use grant")
        .id;
    rig.host.macro_runner_mut().revoke(None, grant).expect("host revokes the live use grant");
    assert!(
        rig.until(|rig| rig.events("macro.finished").len() == 1),
        "revocation cancels the in-progress macro: {:?}",
        rig.refused()
    );
    let finished = rig.events("macro.finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].data["kind"], "cancelled", "{}", finished[0].data);
    assert!(
        finished[0].data["outcome"].as_str().unwrap_or_default().contains("GrantRevoked"),
        "{}",
        finished[0].data
    );
    let steps = finished[0].data["steps"].to_string();
    assert!(steps.contains("Cancelled"), "the slow model step is cancelled: {steps}");
    assert!(steps.contains("Skipped(Aborted)"), "the dependent click step is aborted, not started: {steps}");
    assert!(!steps.contains("\"id\":\"click\",\"status\":\"Done"), "the click step never ran: {steps}");
    assert_eq!(rig.acts().len(), 0, "no post-start action reached the device: {:?}", rig.acts());
    assert_eq!(rig.events("macro.invoked").len(), 1);
    assert_eq!(gate.requests().len(), 3, "no retry request for the cancelled macro");
    assert!(
        rig.until(|rig| rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()),
        "the selector round settles after cancellation: {:?}",
        rig.refused()
    );
    let after_cancel = gate.state();
    assert!(after_cancel.held && !after_cancel.open, "the worker is still parked after cancellation");
    assert_eq!(after_cancel.late_attempted, 0, "still no late event attempted before the gate opens");

    // Open the gate only now, after the Host has cancelled the macro and
    // settled the round: the slow upstream really sends its two late events.
    gate.release();
    let drained = gate.wait_finished(3);
    assert_eq!(drained.finished, 3, "all transport workers finished, including the gated one");
    assert_eq!(drained.late_attempted, 2, "TextDelta and Completed were both attempted after cancellation");
    assert_eq!(drained.late_delivered, 0, "both late events hit the closed receiver, none was delivered");
    rig.step();
    rig.step();
    assert_eq!(rig.events("macro.finished").len(), 1, "late model events do not settle again");
    assert_eq!(rig.acts().len(), 0, "late model completion never starts the click");
    assert_eq!(rig.events("macro.invoked").len(), 1);
    assert_eq!(gate.requests().len(), 3);

    rig.deliver("r2");
    let after_revoke = gate.requests().last().unwrap().clone();
    assert_eq!(tool_names(&after_revoke), Vec::<String>::new(), "no run tool or tg after revocation");
    let refused_before = rig.refused().len();
    rig.deliver("r2");
    assert_eq!(rig.refused().len(), refused_before + 1, "post-revoke forged call refused: {:?}", rig.refused());
    assert_eq!(rig.acts().len(), 0, "no replay after revocation");
    assert_eq!(rig.events("macro.invoked").len(), 1);
    assert_eq!(rig.events("macro.finished").len(), 1);
    let final_state = gate.wait_finished(5);
    assert_eq!(final_state.finished, 5, "every transport worker finished");
    assert_eq!(final_state.late_attempted, 2);
    assert_eq!(final_state.late_delivered, 0, "the late events stayed rejected to the end");
}

/// Deterministic serialization of a `follow=true` periodic Trigger. The
/// leader is parked at GateTransport before it can deliver any response; the
/// next scheduled fire must NOT start a same-base round under `max_inflight=2`.
/// Instead the blocked tick is visible as a skipped follow_dependency
/// opportunity, and only after the released leader commits can a later tick
/// follow its actual prefix. No speculative loser, stale abort or replay exists.
#[cfg(feature = "sqlite")]
#[test]
fn follow_true_periodic_waits_for_its_leader_and_accounts_skipped_ticks() {
    let mut config: Value = serde_json::from_str(&selector_case()).unwrap();
    config["triggers"].as_array_mut().unwrap().truncate(1);
    let trigger = &mut config["triggers"][0];
    trigger["ring"] = json!("reactor");
    trigger.as_object_mut().unwrap().remove("management");
    trigger["rights"] = json!(["fire", "renew", "commit", "inference", "hid", "tts", "view"]);
    trigger["root_grants"] = json!([{"holder": "self", "target": "self", "right": "renew"}]);
    trigger["source"] = json!({"kind": "periodic", "first_ms": 2_000, "period_ms": 10_000});
    trigger["schedule"] = json!({"priority": 1, "max_inflight": 2, "missed": "skip"});
    trigger["limits"]["max_fires"] = json!(2);
    trigger["limits"]["budget"] = json!({"rpm_class": "reserved"});
    trigger["output"] = json!({"actions": [], "free_text": true});
    let winner_events = vec![
        TransportEvent::TextDelta("WINNER_KEPT".to_owned()),
        TransportEvent::Completed { usage: None },
    ];
    let stale_events = vec![
        TransportEvent::TextDelta("STALE_LOSER".to_owned()),
        TransportEvent::Completed { usage: None },
    ];
    // Request index 0 (round one) is held at the real worker gate; its events
    // are the `late` vector released below. Request index 1 (round two) uses
    // its normal scripted response immediately and commits first.
    // Under follow=true serialization only the leader request exists; its
    // gated response is the winning output released after the next tick.
    let _ = stale_events;
    let gate = GateTransport::new(Vec::new(), 0, winner_events);
    let mut rig = rig_with_model(&config.to_string(), Arc::new(gate.clone()));
    let t1 = rig.handle("T1");
    let first_due = rig.host.kernel().next_due_us(t1).expect("the periodic Trigger has a first due time");
    assert!(first_due >= rig.now, "the first fire is still in the future after host observation");
    rig.now = first_due;
    rig.host.step(first_due);
    rig.now += 1_000;
    assert_eq!(rig.events("round.started").len(), 1, "the first periodic fire starts round one");
    gate.wait_held();
    let parked = gate.state();
    assert!(parked.held && !parked.open, "round one transport worker is parked before delivering any response");
    assert_eq!(parked.late_attempted, 0, "no response has been released yet");
    assert_eq!(gate.requests().len(), 1);
    assert!(rig.acts().is_empty(), "round one has produced no device action while held");
    assert!(rig.events("round.committed").is_empty() && rig.events("round.aborted").is_empty());

    let second_due = rig.host.kernel().next_due_us(t1).expect("a second periodic fire remains");
    assert!(second_due > first_due, "the second due is a later periodic tick");
    rig.now = second_due;
    rig.host.step(second_due);
    rig.now += 1_000;
    assert_eq!(rig.events("round.started").len(), 1, "follow=true waits for its leader; no same-base overlap round starts");
    assert_eq!(gate.requests().len(), 1, "the held leader is the only model request");
    let ledger = rig.host.kernel().tick_ledger(t1).expect("tick ledger");
    assert!(ledger.ticks_skipped >= 1, "the blocked tick is visible in the ledger, not silently consumed: {ledger:?}");
    let tick_skipped = rig
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::Other("trigger.tick".to_owned()))
        .find(|e| e.data["outcome"] == json!("skipped") && e.trigger == Some(t1))
        .expect("blocked tick event");
    assert_eq!(tick_skipped.data["reason"], json!("follow_dependency"));
    assert!(rig.events("round.aborted").is_empty());

    // Release the leader only after the blocked tick: its answer commits and
    // becomes the real prefix that the next tick must follow.
    gate.release();
    let drained = gate.wait_finished(1);
    assert_eq!(drained.finished, 1, "the single leader transport worker finished");
    assert_eq!(drained.late_attempted, 2, "the leader sent its late response events");
    assert!(rig.until(|rig| rig.events("round.committed").len() == 1 && rig.events("round.finished").len() == 1 && rig.host.llm_rounds().is_empty() && rig.host.rounds().is_empty()), "the released leader commits without an overlap loser: {:?} refused={:?}", rig.events("round.aborted"), rig.refused());

    let committed = rig.events("round.committed");
    assert_eq!(committed.len(), 1, "exactly the leader has committed");
    let winner_round = committed[0].round.expect("committed event has its round id");
    assert_eq!(committed[0].data["branch"], true);
    assert_eq!(committed[0].data["effects"], 0, "plain-text leader commits with zero effects: {}", committed[0].data);
    let finished = rig.events("round.finished");
    assert_eq!(finished.len(), 1, "the leader has finished normally");
    assert_eq!(finished[0].round, Some(winner_round));
    assert!(rig.events("round.aborted").is_empty(), "no follow-conflict stale abort exists in the serialized path");
    assert!(rig.acts().is_empty(), "the plain-text leader reaches no device");
    assert!(rig.events("effect.applied").is_empty() && rig.events("effect.rejected").is_empty(), "no effect was applied or rejected");
    assert!(rig.host.archive().await_writes(Duration::from_secs(5)), "the leader checkpoint becomes visible");
    let winner_head = rig.host.archive().head(Some(t1)).expect("the leader branch is the mapped archive head");
    let winner_content = rig.host.harness_mut().archive_mut().expect("archive").load(winner_head).expect("load winner checkpoint").items().map(|item| item.to_string()).collect::<Vec<_>>().join("\n");
    assert!(winner_content.contains("WINNER_KEPT"), "the leader branch really contains its committed model output: {winner_content}");
    assert!(!winner_content.contains("STALE_LOSER"), "the second speculative round never existed: {winner_content}");
    assert_eq!(gate.requests().len(), 1, "no same-base speculative request was issued or replayed");
    assert_eq!(rig.events("round.started").len(), 1, "no replacement round was started by the blocked tick");
    assert_eq!(rig.host.archive().head(Some(t1)), Some(winner_head), "leader remains mapped after further steps");
}
