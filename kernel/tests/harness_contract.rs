//! The management language end to end: every tg command through `Harness::tg`,
//! three levels of permission, Ring exposure, anchors and lifecycle, readable
//! fields, events, and the binding of a configuration to the request.
use hyperreactor_kernel::{
    Handle, Kernel, Outcome, Rights, Ring, Turn,
    admission::Limits,
    contract::{
        ConfigEventKind, ConfigVersion, Status, TriggerConfig,
        config::{
            BlockKind, BlockSpec, Effort, FeedSpec, FeedWindow, GuardKind, GuardSpec, LatestWindow,
            ProgramRef, Protocol as ConfigProtocol, RpmClass, SignalSpec, SourceKind, TargetKind,
            Tools,
        },
        perm::Level,
    },
    entries::{Access, Builtin, Entry},
    harness::{Error, Harness, HarnessEvent, HarnessFault, schema},
    inference::{Effort as KernelEffort, Protocol},
    programs::{self, Invocation},
    prompt::{BindError, CAPTURE_FEED_ID_OFFSET, Block, CachePoint, Feed, Kind, Offer, Sample},
    timing::Window,
    tools::Action,
    triggers::{Event, RegisterError, ReplaceError, Source, Target, Trigger},
};
use serde_json::{Value, json};
use std::sync::Arc;

#[path = "test_helpers/point.rs"]
mod test_point;

use test_point::point;

#[path = "test_helpers/harness_fixtures.rs"]
mod harness_fixtures;

use harness_fixtures::{instance, kernel, turn_of};

const VERBS: &[&str] = &[
    "read",
    "write",
    "new",
    "copy",
    "reincarnate",
    "pause",
    "resume",
    "stop",
    "delete",
];

/// Host roots on a target for the nine management verbs, at `use` and
/// `manage_manage`.
fn full(h: &mut Harness, who: Handle, target: Handle) {
    for verb in VERBS {
        h.allow(who, target, verb).unwrap();
        h.allow(who, target, &format!("@@{verb}")).unwrap();
    }
}
/// A program with one concurrent entry, `predict`.
fn install_program(k: &mut Kernel, id: u64) {
    assert!(k.install_program(
        id,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    for (name, access) in [
        ("predict", Access::Concurrent(2.try_into().unwrap())),
        ("reset", Access::Exclusive),
    ] {
        assert!(
            k.export(
                id,
                name,
                Entry {
                    access,
                    default: programs::Policy::Ordered,
                    rights: Rights::ALL,
                },
            )
            .is_some()
        );
    }
}
/// A periodic model child whose first slot is one period after creation.
fn child_patch(text: &str, period_ms: u64) -> String {
    json!({
        "source": {"kind": "periodic", "period_ms": period_ms, "first_ms": null, "at_ms": null, "condition": null, "signal": null, "external": null},
        "limits": {"budget": {"rpm_class": "reserved"}},
        "input": {"blocks": [{"kind": "text", "text": text}]},
    })
    .to_string()
}
fn text_patch(text: &str) -> String {
    json!({"input": {"blocks": [{"text": text}]}}).to_string()
}

/// Three contract instances, one per Ring, each with a bound prompt and host
/// roots on itself for the nine management verbs at `use` and `manage_manage`.
struct World {
    h: Harness,
    root: Handle,
    sup: Handle,
    leaf: Handle,
    peer: Handle,
    clock: u64,
}
impl World {
    fn new() -> Self {
        Self::with_kernel(kernel(), instance("leaf", "leaf"))
    }
    fn with_leaf(leaf_config: TriggerConfig) -> Self {
        let mut k = Kernel::with_limits(12, Limits {
            base_rpm: 600, hard_rpm: 650, voice_rpm: 0, concurrency: 8, voice_slots: 0,
        }).unwrap();
        install_program(&mut k, 17);
        install_program(&mut k, 18);
        assert!(k.set_program_version(17, 1));
        k.define_tool("click", Offer::Direct(Builtin::Click));
        Self::with_kernel(k, leaf_config)
    }
    fn with_kernel(mut k: Kernel, leaf_config: TriggerConfig) -> Self {
        let model = leaf_config.target.kind == TargetKind::Llm;
        let root = k
            .register_config(
                0,
                Ring::System,
                Rights::ALL,
                Arc::new(instance("host", "root")),
                0,
            )
            .unwrap();
        let sup = k
            .register_config(
                1,
                Ring::Supervisor,
                Rights::ALL,
                Arc::new(instance("sup", "sup")),
                0,
            )
            .unwrap();
        let leaf = k
            .register_config(
                2,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(leaf_config),
                0,
            )
            .unwrap();
        let peer = k
            .register_config(
                3,
                Ring::Supervisor,
                Rights::ALL,
                Arc::new(instance("peer", "peer")),
                0,
            )
            .unwrap();
        for (h, tag) in [(root, "root"), (sup, "sup"), (leaf, "leaf"), (peer, "peer")] {
            if model || h != leaf {
                assert!(k.bind_config_prompt(h, point(tag)));
            }
        }
        let mut w = World {
            h: Harness::new(k),
            root,
            sup,
            leaf,
            peer,
            clock: 0,
        };
        for who in [w.root, w.sup, w.leaf, w.peer] {
            w.full(who, who);
        }
        w
    }
    fn full(&mut self, who: Handle, target: Handle) {
        for verb in VERBS {
            self.h.allow(who, target, verb).unwrap();
            self.h.allow(who, target, &format!("@@{verb}")).unwrap();
        }
    }
    fn channel(who: Handle) -> &'static str {
        match who.slot() {
            0 => "host",
            1 => "sup",
            2 => "leaf",
            _ => "peer",
        }
    }
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn turn(&mut self, who: Handle, now: u64) -> Turn {
        self.h
            .kernel_mut()
            .trigger(
                who,
                Event::ExternalChannel {
                    channel: Self::channel(who).to_string(),
                },
                now,
                || true,
            )
            .expect("the round starts")
    }
    /// One command in its own round, which is then collected, committed and
    /// finished.
    fn tg(&mut self, who: Handle, line: &str) -> Result<Value, Error> {
        let now = self.tick();
        let mut t = self.turn(who, now);
        let out = self.h.tg(&mut t, line, now);
        let k = self.h.kernel_mut();
        let s = k.open_stream(t, now).unwrap();
        k.close_stream(s, now).unwrap();
        let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
        k.commit_branch(&mut t, vec![json!({"role": "assistant", "content": "done"})]);
        k.fail(t);
        out
    }
}

#[test]
fn every_command_reaches_the_kernel_and_reports_its_receipt() {
    let mut w = World::new();
    let root = w.root;
    // The three spellings of a renewal.
    for line in ["+", "T1+", "renew T1"] {
        assert_eq!(w.tg(root, line).unwrap(), json!(true), "{line}");
    }
    // A renewal in the round itself keeps the instance running.
    let now = w.tick();
    let mut t = w.turn(root, now);
    assert_eq!(w.h.tg(&mut t, "+", now).unwrap(), json!(true));
    assert_eq!(w.h.finish(t), Outcome::Continued);

    // list, get, perms.
    let list = w.tg(root, "list").unwrap();
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "T1" && row["ring"] == "system" && row["status"] == "running")
    );
    let got = w.tg(root, "get T1").unwrap();
    assert_eq!(got["id"], "T1");
    assert_eq!(got["version"], 1);
    assert_eq!(got["config"]["input"]["blocks"][0]["text"], "root");
    assert_eq!(got["text"], "root");
    assert_eq!(got["state"]["status"], "running");
    let scoped = w.tg(root, "get T1 source").unwrap();
    assert_eq!(scoped["config"]["source"]["kind"], "external");
    assert!(scoped["config"].get("input").is_none());
    assert!(!w.tg(root, "perms").unwrap()["grants"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(!w.tg(root, "perms T1").unwrap()["grants"]
        .as_array()
        .unwrap()
        .is_empty());

    // new base, new Tn, copy.
    w.h.allow(root, w.sup, "new").unwrap();
    assert_eq!(
        w.tg(root, &format!("new base {}", child_patch("child", 1000)))
            .unwrap(),
        json!("T5")
    );
    assert_eq!(
        w.tg(root, &format!("new T2 {}", child_patch("anchored", 1000)))
            .unwrap(),
        json!("T6")
    );
    assert_eq!(
        w.tg(root, &format!("copy T1 {}", child_patch("copy", 1000)))
            .unwrap(),
        json!("T7")
    );
    // A child anchored on another Trigger mirrors only what the creator holds
    // there: the host grants the rest on the child itself.
    let t6 = w.h.resolve("T6").unwrap();
    w.full(root, t6);
    let mut owned: Value = serde_json::from_str(&child_patch("owned", 1000)).unwrap();
    owned["identity"] = json!({"owner": "T2"});
    assert_eq!(w.tg(root, &format!("new base {owned}")), Err(Error::Denied));

    // set: versioned, and refused as a whole.
    assert_eq!(
        w.tg(root, &format!("set T5 {}", text_patch("edited")))
            .unwrap(),
        json!(true)
    );
    assert_eq!(w.tg(root, "get T5").unwrap()["text"], "edited");
    let stale = json!({"v": 1, "input": {"blocks": [{"text": "stale"}]}}).to_string();
    assert_eq!(w.tg(root, &format!("set T5 {stale}")), Err(Error::Invalid));
    assert_eq!(w.tg(root, "get T5").unwrap()["text"], "edited");
    let fresh = json!({"v": 2, "input": {"blocks": [{"text": "again"}]}}).to_string();
    assert_eq!(w.tg(root, &format!("set T5 {fresh}")).unwrap(), json!(true));
    assert_eq!(w.tg(root, "get T5").unwrap()["version"], 3);

    // pause and resume keep phase and quota.
    let t4 = w.h.resolve("T5").unwrap();
    let due = w.h.kernel().next_due_us(t4);
    assert_eq!(w.tg(root, "pause T5").unwrap(), json!(true));
    assert_eq!(w.tg(root, "get T5").unwrap()["state"]["status"], "paused");
    assert_eq!(w.h.kernel().next_due_us(t4), None, "a paused instance has no deadline");
    assert_eq!(w.tg(root, "resume T5").unwrap(), json!(true));
    assert_eq!(w.tg(root, "get T5").unwrap()["state"]["status"], "running");
    assert_eq!(w.h.kernel().next_due_us(t4), due, "the phase survived");

    // stop fire takes the fire bit and leaves the permission store alone;
    // stop all and delete end the instance and empty the store.
    assert_eq!(w.tg(root, "stop T5 fire").unwrap(), json!(true));
    assert!(!w.h.kernel().permits(t4, Rights::FIRE));
    assert!(w.h.has(root, t4, "read"));
    assert!(w.h.has(root, t4, "delete"));
    assert!(!w.tg(root, "perms T5").unwrap()["grants"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(w.tg(root, "stop T6 all").unwrap(), json!(true));
    assert_eq!(w.tg(root, "get T6"), Err(Error::Denied));
    assert!(!w.h.has(root, t6, "read"));

    // extend changes limits and nothing else.
    assert_eq!(
        w.tg(root, r#"extend T7 {"limits":{"max_fires":7}}"#).unwrap(),
        json!(true)
    );
    assert_eq!(w.tg(root, "get T7").unwrap()["state"]["remaining_fires"], 7);
    assert_eq!(
        w.tg(root, &format!("extend T7 {}", text_patch("no"))),
        Err(Error::Invalid)
    );
    assert_eq!(w.tg(root, "delete T7").unwrap(), json!(true));
    assert_eq!(w.tg(root, "get T7"), Err(Error::Denied));

    // grant and revoke, in the contract spelling and in the old prefix one.
    w.h.allow(root, w.leaf, "@@text").unwrap();
    assert_eq!(w.tg(root, "grant T2 T3 text @").unwrap(), json!(true));
    assert!(w.h.has(w.sup, w.leaf, "@text"));
    assert_eq!(w.tg(root, "revoke T2 T3 text @").unwrap(), json!(true));
    assert!(!w.h.has(w.sup, w.leaf, "@text"));
    assert_eq!(w.tg(root, "grant T2 T3 @text").unwrap(), json!(true));
    assert!(w.h.has(w.sup, w.leaf, "@text"));
    assert_eq!(w.tg(root, "revoke T2 T3 @text").unwrap(), json!(true));

    // reincarnate: the next generation takes the slot, the old id is gone.
    let born = w
        .tg(root, &format!("reincarnate T1 {}", text_patch("next")))
        .unwrap();
    assert_eq!(born, json!("T1.2"));
    // The issuing round belonged to the old generation: it ends stale, and
    // only the new generation starts rounds.
    let old_root = root;
    let root = w.h.resolve("T1.2").unwrap();
    assert_eq!(w.tg(root, "get T1"), Err(Error::Denied));
    // Nothing is inherited: the host grants the new generation what it needs.
    w.full(root, root);
    assert_eq!(w.tg(root, "get T1.2").unwrap()["text"], "next");
    assert!(w.h.kernel().state(old_root).is_none());
    // A Trigger cannot raise an instance above its own Ring.
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    let raise = json!({"identity": {"ring": "system"}}).to_string();
    assert_eq!(
        w.tg(w.sup, &format!("reincarnate T2 {raise}")),
        Err(Error::Denied)
    );
    assert_eq!(w.tg(w.sup, "get T2").unwrap()["text"], "sup");

    // Refusals: unknown command, bad syntax, an over-long line.
    assert_eq!(w.tg(root, "frobnicate T1.2"), Err(Error::Invalid));
    assert_eq!(w.tg(root, "get"), Err(Error::Invalid));
    assert_eq!(w.tg(root, &"x".repeat(9000)), Err(Error::TooLong));
    // The provider tool call carries the same line.
    let now = w.tick();
    let mut t = w.turn(root, now);
    assert!(w.h.tg_call(&mut t, r#"{"cmd":"list"}"#, now).unwrap().is_array());
    w.h.kernel_mut().fail(t);
    let now = w.tick();
    let mut t = w.turn(root, now);
    assert_eq!(
        w.h.tg_call(&mut t, r#"{"cmd":"list","extra":1}"#, now),
        Err(Error::Invalid)
    );
    w.h.kernel_mut().fail(t);

    // Every management operation left its event in the kernel queue.
    let kinds: Vec<ConfigEventKind> = w
        .h
        .kernel_mut()
        .drain_events()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    for kind in [
        ConfigEventKind::Created,
        ConfigEventKind::Edited,
        ConfigEventKind::Paused,
        ConfigEventKind::Resumed,
        ConfigEventKind::Revoked,
        ConfigEventKind::Stopped,
        ConfigEventKind::Deleted,
    ] {
        assert!(kinds.contains(&kind), "{kind:?} missing in {kinds:?}");
    }
}

#[test]
fn ring_exposure_follows_the_ring_and_the_management_switch() {
    let mut w = World::new();
    let (sup, leaf) = (w.sup, w.leaf);
    // Ring 2: nothing but a renewal.
    for line in [
        "list",
        "get T3",
        r#"set T3 {"input":{"blocks":[{"text":"x"}]}}"#,
        "pause T3",
        "resume T3",
        "stop T3 fire",
        "renew T3",
        "copy T3 {}",
        "delete T3",
        "grant T2 T3 text",
        "reincarnate T3 {}",
        "new T3 {}",
        "perms",
    ] {
        assert_eq!(w.tg(leaf, line), Err(Error::Denied), "{line}");
    }
    assert_eq!(w.tg(leaf, "+").unwrap(), json!(true));
    assert_eq!(w.tg(leaf, "T3+").unwrap(), json!(true));

    // Ring 1 without management: the default set and nothing else.
    for line in [
        "+",
        "T2+",
        "list",
        "get T2",
        r#"set T2 {"input":{"blocks":[{"text":"x"}]}}"#,
        "renew T2",
    ] {
        assert!(w.tg(sup, line).is_ok(), "{line}");
    }
    // pause and resume happen inside one round: a paused instance emits none.
    let now = w.tick();
    let mut t = w.turn(sup, now);
    assert_eq!(w.h.tg(&mut t, "pause T2", now).unwrap(), json!(true));
    assert!(
        w.h
            .kernel_mut()
            .trigger(
                sup,
                Event::ExternalChannel {
                    channel: "sup".to_string()
                },
                now,
                || true
            )
            .is_none()
    );
    assert_eq!(w.h.tg(&mut t, "resume T2", now).unwrap(), json!(true));
    w.h.kernel_mut().fail(t);
    for line in [
        "copy T2 {}",
        "delete T2",
        "grant T3 T2 text",
        "reincarnate T2 {}",
        "new T2 {}",
        "perms",
    ] {
        assert_eq!(w.tg(sup, line), Err(Error::Denied), "{line}");
    }
    // enable_management opens the full grammar for the rounds that follow.
    assert!(w.h.kernel_mut().enable_management(sup, true));
    w.h.allow(sup, sup, "@@text").unwrap();
    w.h.allow(sup, sup, "@text").unwrap();
    assert!(w.tg(sup, "perms").unwrap()["grants"].is_array());
    assert_eq!(
        w.tg(sup, r#"copy T2 {"limits":{"max_fires":3}}"#).unwrap(),
        json!("T5")
    );
    assert_eq!(
        w.tg(sup, &format!("new T2 {}", child_patch("child", 1000)))
            .unwrap(),
        json!("T6")
    );
    assert_eq!(w.tg(sup, "grant T3 T2 text").unwrap(), json!(true));
    assert!(w.h.kernel_mut().enable_management(sup, false));
    assert_eq!(w.tg(sup, "perms"), Err(Error::Denied));
    assert_eq!(w.tg(sup, "list").unwrap().as_array().unwrap().len(), 3);
    assert_eq!(w.tg(sup, "+").unwrap(), json!(true));
    // A Ring 0 Trigger has the full grammar without any switch.
    assert!(w.tg(w.root, "perms").unwrap()["grants"].is_array());
}

#[test]
fn three_levels_cascade_and_a_trigger_cannot_authorize_itself() {
    let mut w = World::new();
    let (root, sup, leaf, peer) = (w.root, w.sup, w.leaf, w.peer);
    let edit = r#"set T4 {"input":{"blocks":[{"text":"ok"}]}}"#;
    // The holder starts with nothing on its own prompt: no whole write, no read.
    w.h.withdraw(peer, peer, "write");
    w.h.withdraw(peer, peer, "read");
    // Host roots: Ring 0 may pass on the prompt of a Ring 1 instance.
    w.h.allow(root, peer, "@@text").unwrap();
    assert_eq!(w.tg(root, edit), Err(Error::Denied));
    assert_eq!(w.tg(peer, r#"set T1 {"input":{"blocks":[{"text":"no"}]}}"#), Err(Error::Denied));
    // manage_manage → manage → use.
    assert_eq!(w.tg(root, "grant T2 T4 text @").unwrap(), json!(true));
    assert!(w.h.kernel_mut().enable_management(sup, true));
    assert_eq!(w.tg(sup, "grant T4 T4 text").unwrap(), json!(true));
    assert!(w.h.kernel_mut().enable_management(peer, true));
    assert_eq!(w.tg(peer, edit).unwrap(), json!(true));
    // A use grant is no read grant: the holder reads only what it was given.
    w.h.allow(peer, peer, "read:source").unwrap();
    let seen = w.tg(peer, "get T4").unwrap();
    assert_eq!(seen["config"]["source"]["kind"], "external");
    assert!(seen["config"].get("input").is_none());
    // No level reaches above itself.
    assert_eq!(w.tg(sup, "grant T1 T4 text @"), Err(Error::Denied));
    assert_eq!(w.tg(sup, "grant T1 T4 text @@"), Err(Error::Denied));
    // A Trigger cannot authorize itself, whoever asks.
    assert_eq!(w.tg(root, "grant T1 T1 text"), Err(Error::Denied));
    assert_eq!(w.tg(sup, "grant T2 T2 text"), Err(Error::Denied));
    // A host root is not revocable by a Trigger.
    w.h.allow(sup, peer, "read").unwrap();
    w.h.allow(root, peer, "@read").unwrap();
    assert_eq!(w.tg(root, "revoke T2 T4 read"), Err(Error::Denied));
    assert!(w.h.has(sup, peer, "read"));
    // Ring direction: the host API itself never hands a lower Ring a grant on
    // a higher one, and a Ring 2 Trigger has no grammar to pass anything on.
    assert_eq!(w.h.allow(sup, root, "@@text"), Err(Error::Denied));
    assert_eq!(w.h.allow(leaf, sup, "@@text"), Err(Error::Denied));
    assert_eq!(w.tg(leaf, "grant T1 T2 text"), Err(Error::Denied));
    assert_eq!(w.tg(sup, "grant T3 T1 text"), Err(Error::Denied));
    // Revoking the middle grant takes everything issued under it.
    assert_eq!(w.tg(root, "revoke T2 T4 text @").unwrap(), json!(true));
    assert!(!w.h.has(sup, peer, "@text"));
    assert!(!w.h.has(peer, peer, "text"));
    assert_eq!(w.tg(peer, edit), Err(Error::Denied));
    // The host's own root still stands.
    assert_eq!(w.tg(root, "grant T2 T4 text @").unwrap(), json!(true));
}

#[test]
fn a_host_ceiling_caps_what_a_trigger_may_pass_on() {
    let mut w = World::new();
    let (root, sup, peer) = (w.root, w.sup, w.peer);
    w.h.allow(root, peer, "@@text").unwrap();
    w.h.allow(root, peer, "@text").unwrap();
    assert!(w.h.set_ceiling(sup, peer, "text", Some(Level::Use)));
    // Capped at `use`: a manage grant is refused and nothing is written.
    assert_eq!(w.tg(root, "grant T2 T4 text @"), Err(Error::Denied));
    assert!(!w.h.has(sup, peer, "@text"));
    assert_eq!(w.tg(root, "grant T2 T4 text").unwrap(), json!(true));
    assert!(w.h.has(sup, peer, "text"));
    // A ceiling on another right does not cap this one.
    assert!(w.h.set_ceiling(sup, peer, "read", Some(Level::Use)));
    assert!(w.h.set_ceiling(sup, peer, "text", None));
    assert_eq!(w.tg(root, "grant T2 T4 text @").unwrap(), json!(true));
    assert!(w.h.has(sup, peer, "@text"));
}

#[test]
fn list_get_and_perms_show_only_what_the_operator_may_read() {
    let mut w = World::new();
    let (root, leaf) = (w.root, w.leaf);
    // Nothing on T3: the answer is the same as for a Trigger that does not exist.
    assert_eq!(w.tg(root, "get T3"), Err(Error::Denied));
    assert_eq!(w.tg(root, "get T9"), Err(Error::Denied));
    // A read grant on one subtree shows that subtree and names the rest.
    w.h.allow(root, leaf, "read:source").unwrap();
    let seen = w.tg(root, "get T3").unwrap();
    assert_eq!(seen["id"], "T3");
    assert_eq!(seen["config"]["source"]["kind"], "external");
    assert!(seen["config"].get("input").is_none());
    assert!(seen["hidden"].as_array().unwrap().len() > 1);
    assert_eq!(w.tg(root, "get T3 input"), Err(Error::Denied));
    assert_eq!(
        w.tg(root, "get T3 source.kind").unwrap()["config"]["source"]["kind"],
        "external"
    );
    // list names the operator and every target it holds a grant on.
    let list = w.tg(root, "list").unwrap();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, ["T1", "T3"]);
    assert_eq!(list[0]["ring"], "system");
    assert_eq!(list[1]["ring"], "reactor");
    // perms is bounded and says how many rows it left out.
    for verb in VERBS {
        w.h.allow(root, w.sup, verb).unwrap();
        w.h.allow(root, w.sup, &format!("@@{verb}")).unwrap();
    }
    let perms = w.tg(root, "perms").unwrap();
    assert_eq!(perms["grants"].as_array().unwrap().len(), 24);
    assert_eq!(perms["more"], 16);
    let scoped = w.tg(root, "perms T3").unwrap();
    assert_eq!(scoped["grants"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["grants"][0]["right"], "read:source");
    assert_eq!(scoped["grants"][0]["root"], true);
    assert_eq!(scoped["grants"][0]["by"], "host");
    // An unknown name and a Trigger without grants look the same.
    assert_eq!(
        w.tg(root, "perms T9").unwrap()["grants"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}
#[test]
fn anchors_bind_the_prefix_and_staged_children_wait_for_the_commit() {
    let mut w = World::new();
    let root = w.root;
    w.h.allow(root, w.sup, "new").unwrap();
    let now = w.tick();
    let mut t = w.turn(root, now);
    // The round was emitted with the old prefix; the instance moved on.
    assert!(w.h.kernel_mut().retarget_prompt(root, point("moved")));
    let base = w
        .h
        .tg(
            &mut t,
            &format!("new base {}", child_patch("base", 1000)),
            now + 1,
        )
        .unwrap();
    let staged = w
        .h
        .tg(
            &mut t,
            &format!("new self {}", child_patch("self", 1000)),
            now + 2,
        )
        .unwrap();
    let other = w
        .h
        .tg(
            &mut t,
            &format!("new T2 {}", child_patch("other", 1000)),
            now + 3,
        )
        .unwrap();
    assert_eq!(base, json!("T5"));
    assert_eq!(staged, json!("T6"));
    assert_eq!(other, json!("T7"));
    let (t5, t6, t7) = (
        w.h.resolve("T5").unwrap(),
        w.h.resolve("T6").unwrap(),
        w.h.resolve("T7").unwrap(),
    );
    // Before the commit the staged child exists and is reserved, but it is
    // never emitted; the two other children fire from their own anchors.
    assert!(w.h.kernel().state(t6).is_some());
    let early = w.h.ready(5_000_000, |_| true).unwrap();
    assert_eq!(early.len(), 2);
    assert!(early.iter().all(|t| t.source() != t6));
    for t in early {
        let req = w
            .h
            .kernel()
            .responses_request(&t, 5_000_000, Window::new(1).snapshot(), |_| None)
            .unwrap();
        let input = req["input"].as_array().unwrap();
        let texts: Vec<&str> = input
            .last()
            .unwrap()["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect();
        match t.source() {
            h if h == t5 => {
                // `base` is the prefix the round was emitted with, not the
                // one the instance carries now.
                assert_eq!(input[0]["content"], "root");
                assert_eq!(texts, ["base"]);
            }
            h if h == t7 => {
                assert_eq!(input[0]["content"], "sup");
                assert_eq!(texts, ["other"]);
            }
            other => panic!("unexpected round from {other:?}"),
        }
        w.h.kernel_mut().fail(t);
    }
    // The round commits: the staged child starts with the committed prefix.
    let k = w.h.kernel_mut();
    let s = k.open_stream(t, 5_000_001).unwrap();
    k.close_stream(s, 5_000_001).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    assert!(
        k.commit_branch(
            &mut t,
            vec![json!({"role": "assistant", "content": "committed"})]
        )
        .is_some()
    );
    k.fail(t);
    let turns = w.h.ready(5_000_002, |_| true).unwrap();
    let staged_turn = turns
        .iter()
        .find(|t| t.source() == t6)
        .expect("the staged child fires after the commit");
    let req = w
        .h
        .kernel()
        .responses_request(staged_turn, 5_000_002, Window::new(1).snapshot(), |_| None)
        .unwrap();
    let input = req["input"].as_array().unwrap();
    assert_eq!(input[0]["content"], "root");
    assert_eq!(input[1]["content"], "committed");
    assert_eq!(input.last().unwrap()["content"][0]["text"], json!("self"));
    for t in turns {
        w.h.kernel_mut().fail(t);
    }

    // A staged child whose round never commits is cleaned up.
    w.clock = 5_000_002;
    let now = w.tick();
    let mut t = w.turn(root, now);
    assert_eq!(
        w.h
            .tg(
                &mut t,
                &format!("new self {}", child_patch("lost", 1000)),
                now
            )
            .unwrap(),
        json!("T8")
    );
    let lost = w.h.resolve("T8").unwrap();
    w.h.kernel_mut().fail(t);
    assert_eq!(w.h.resolve("T8"), Err(Error::Denied));
    let later = w.h.ready(9_000_000, |_| true).unwrap();
    assert!(later.iter().all(|t| t.source() != lost));
    for t in later {
        w.h.kernel_mut().fail(t);
    }
    w.clock = 9_000_000;
    let list = w.tg(root, "list").unwrap();
    assert!(list.as_array().unwrap().iter().all(|row| row["id"] != "T8"));

    // copy carries no grant, no in-flight round and no consumed round.
    let now = w.tick();
    let mut in_flight = w.turn(root, now);
    let copied = w
        .h
        .tg(
            &mut in_flight,
            &format!("copy T1 {}", child_patch("copy", 1000)),
            now,
        )
        .unwrap();
    assert_eq!(copied, json!("T8.2"));
    let t8 = w.h.resolve("T8.2").unwrap();
    // The child holds the base rights on itself and nothing else; the creator
    // holds on it what it held on the source.
    assert!(!w.h.has(t8, t8, "read"));
    assert!(!w.h.has(t8, t8, "text"));
    assert!(w.h.has(root, t8, "read"));
    assert!(w.h.has(root, t8, "new"));
    let state = w.h.kernel().state(t8).unwrap();
    assert_eq!(state.fires(), 0);
    assert_eq!(state.parts().inflight, 0);
    w.h.kernel_mut().fail(in_flight);

    // stop fire keeps every other permission; stop all ends the instance.
    assert_eq!(w.tg(root, "stop T5 fire").unwrap(), json!(true));
    assert!(!w.h.kernel().permits(t5, Rights::FIRE));
    assert!(w.h.has(root, t5, "read"));
    assert!(w.h.has(root, t5, "delete"));
    assert_eq!(w.tg(root, "stop T6 all").unwrap(), json!(true));
    assert_eq!(
        w.h.kernel().state(t6).map(|s| s.status()),
        Some(hyperreactor_kernel::contract::Status::Revoked)
    );
    assert!(!w.h.has(root, t6, "read"));
    assert_eq!(w.h.resolve("T6"), Err(Error::Denied));
}

#[test]
fn a_configuration_binds_recipe_feeds_profile_freshness_and_guards() {
    let mut k = kernel();
    k.define_tool("ledger", Offer::Direct(Builtin::Type));
    let mut c = instance("host", "hello");
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "hello".into(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Video,
            source: Some("feed:7".into()),
            preroll_ms: 300,
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Timing,
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Tools,
            params: [("names".to_string(), json!(["ledger"]))]
                .into_iter()
                .collect(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Sql,
            source: Some("sql:ledger".into()),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Text,
            text: "off".into(),
            enabled: false,
            ..Default::default()
        },
    ];
    c.capture.feeds = vec![FeedSpec {
        id: 7,
        window: FeedWindow {
            preroll_ms: Some(150),
            fps: Some(10.0),
            ..Default::default()
        },
        ..Default::default()
    }];
    c.input.tools = Tools {
        core: false,
        tail: vec!["ledger".into()],
    };
    c.inference.effort = Effort::High;
    c.inference.protocol = ConfigProtocol::Functions;
    c.inference.target_ttfa_ms = Some(900);
    c.validity.max_age_ms = Some(500);
    c.validity.skip_after_newer_success = true;
    c.validity.guards = vec![
        GuardSpec {
            kind: GuardKind::Builtin,
            entry: "click".into(),
            params: [("foreground_window".to_string(), json!("unchanged"))]
                .into_iter()
                .collect(),
        },
        GuardSpec {
            kind: GuardKind::Builtin,
            entry: "*".into(),
            params: [("target_visible".to_string(), json!(true))]
                .into_iter()
                .collect(),
        },
    ];
    let h = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(h, point("root")));

    // Feeds: the video block binds capture feed 7 it names (capture key) and
    // keeps the earliest pre-roll of the block (300 ms) and the window (150 ms);
    // a non-frame sourced block keeps its position; the referenced capture feed
    // is not appended again; the disabled block binds nothing.
    let feeds: Vec<Feed> = k.feeds(h).unwrap().collect();
    assert_eq!(
        feeds,
        [
            Feed {
                id: 7 | CAPTURE_FEED_ID_OFFSET,
                kind: Kind::Frames,
                pre_roll_us: 300_000
            },
            Feed {
                id: 4,
                kind: Kind::Text,
                pre_roll_us: 0
            },
        ]
    );
    // A capture feed never shares an id with a sourced block position: the
    // explicit video block is bound to the capture key and the referenced feed
    // is not appended twice, whatever the configuration says.
    let mut collide = instance("host", "x");
    collide.input.blocks = vec![BlockSpec {
        kind: BlockKind::Video,
        source: Some("feed:0".into()),
        ..Default::default()
    }];
    collide.capture.feeds = vec![FeedSpec {
        id: 0,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1000,
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    let other = k
        .register_config(1, Ring::System, Rights::ALL, Arc::new(collide), 0)
        .unwrap();
    assert!(k.bind_config_prompt(other, point("root")));
    let ids: Vec<u32> = k.feeds(other).unwrap().map(|f| f.id).collect();
    assert_eq!(ids, [CAPTURE_FEED_ID_OFFSET]);
    // Guards: the named entry once, `*` for every entry.
    let guards = k.guard_bindings(h).to_vec();
    assert_eq!(guards.len(), Builtin::ALL.len() + 1);
    assert!(guards.contains(&(Builtin::Click, guards[0].1.clone())));
    // A legacy whole-method callback is kept for unguarded methods only. It
    // can neither satisfy nor override these declarations.
    assert!(k.set_guard(h, Builtin::Click, |_, permit| { permit.submit(); }));
    assert!(k.next_job(300_000).unwrap().is_none());
    let allow: hyperreactor_kernel::tools::GuardCallback = Arc::new(|_, permit| {
        permit.submit();
    });
    let mut installed = Vec::new();
    for method in Builtin::ALL {
        let specs: Vec<GuardSpec> = guards
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, spec)| spec.clone())
            .collect();
        if !specs.is_empty() {
            installed.push((*method, specs, Arc::clone(&allow)));
        }
    }
    assert!(k.install_declared_guards(h, installed));
    assert!(k.declared_guards_current(h));
    assert!(k.next_job(300_000).unwrap().is_none(), "guarded work drains only inline");
    // Profile and freshness.
    let t = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "host".into(),
            },
            1,
            || true,
        )
        .unwrap();
    assert_eq!(t.profile().effort, KernelEffort::High);
    assert_eq!(t.profile().protocol, Protocol::Functions);
    assert_eq!(t.profile().target_ms.map(|n| n.get()), Some(900));
    let s = k.open_stream(t, 1).unwrap();
    k.tool_chunk(s, 1, br#"{"action":{"type":{"text":"x"}}}"#, true, 300_000)
        .unwrap();
    let (ticket, state) = k
        .dispatch_next(|| 300_000, |kernel, job, at| {
            assert_eq!(at, 300_000);
            assert!(kernel.valid_job_at(job.ticket, 500_000));
            assert!(!kernel.valid_job_at(job.ticket, 500_001));
            hyperreactor_kernel::tools::Submission::InFlight
        })
        .unwrap()
        .unwrap();
    assert_eq!(state, hyperreactor_kernel::tools::Status::Running);
    k.job_done(ticket, true, 300_001).unwrap();
    k.close_stream(s, 300_002).unwrap();
    let mut window = Window::new(1);
    let t = k.collect_stream(s, &mut window).unwrap().unwrap();
    k.fail(t);

    // The request follows the blocks and the tool policy of the configuration.
    let t = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "host".into(),
            },
            400_000,
            || true,
        )
        .unwrap();
    let mut asked = Vec::new();
    let req = k
        .responses_request(&t, 400_000, window.snapshot(), |feed| {
            asked.push(feed);
            Some(match feed.kind {
                Kind::Frames => Sample::Images(vec![format!("img-{}", feed.id)]),
                _ => Sample::Text(format!("sql-{}", feed.id)),
            })
        })
        .unwrap();
    assert_eq!(asked, feeds);
    let content = req["input"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .clone();
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(texts[0], "hello");
    assert!(texts.contains(&"sql-4"));
    assert_eq!(texts.iter().filter(|s| s.starts_with("Actions: [type]")).count(), 2);
    assert!(!texts.contains(&"off"));
    assert_eq!(
        content[1]["image_url"],
        format!("img-{}", 7 | CAPTURE_FEED_ID_OFFSET),
        "the explicit video block resolves its capture-key feed"
    );
    assert!(req["tools"].as_array().unwrap().is_empty(), "core tools are off");

    // A hot replacement rebinds the next round; the round in flight keeps the
    // recipe it was emitted with.
    let mut next = TriggerConfig::clone(k.config(h).unwrap());
    next.input.blocks[0].text = "edited".into();
    next.input.tools.core = true;
    next.validity.max_age_ms = None;
    assert!(
        k.replace_config(
            h,
            Arc::new(next),
            hyperreactor_kernel::contract::ConfigVersion::new(2).unwrap(),
            500_000
        )
        .is_ok()
    );
    let old = k
        .responses_request(&t, 500_000, window.snapshot(), |feed| {
            Some(match feed.kind {
                Kind::Frames => Sample::Images(vec!["img".into()]),
                _ => Sample::Text("sql".into()),
            })
        })
        .unwrap();
    let old_texts: Vec<String> = old["input"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|part| part["text"].as_str().map(str::to_string))
        .collect();
    assert_eq!(old_texts[0], "hello");
    k.fail(t);
    let fresh = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "host".into(),
            },
            600_000,
            || true,
        )
        .unwrap();
    let req = k
        .responses_request(&fresh, 600_000, window.snapshot(), |feed| {
            Some(match feed.kind {
                Kind::Frames => Sample::Images(vec![format!("img-{}", feed.id)]),
                _ => Sample::Text(format!("sql-{}", feed.id)),
            })
        })
        .unwrap();
    let texts: Vec<&str> = req["input"].as_array().unwrap().last().unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(texts[0], "edited");
    assert_eq!(req["tools"].as_array().unwrap().len(), 1, "core tools are back");
    k.fail(fresh);
    // The harness reports the configuration it just bound.
    let mut harness = Harness::new(k);
    harness.allow(h, h, "read").unwrap();
    let mut t = harness
        .kernel_mut()
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "host".into(),
            },
            700_000,
            || true,
        )
        .unwrap();
    let got = harness.tg(&mut t, "get T1", 700_000).unwrap();
    assert_eq!(got["config"]["input"]["blocks"][0]["text"], "edited");
    assert_eq!(got["config"]["input"]["tools"]["core"], true);
    assert_eq!(got["config"]["validity"]["max_age_ms"], Value::Null);
    harness.kernel_mut().fail(t);
}

#[test]
fn exposure_comes_before_every_spelling() {
    let mut k = kernel();
    let leaf = k
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(instance("leaf", "leaf")), 0)
        .unwrap();
    let peer = k
        .register_config(1, Ring::Reactor, Rights::ALL, Arc::new(instance("peer", "peer")), 0)
        .unwrap();
    for (h, tag) in [(leaf, "leaf"), (peer, "peer")] {
        assert!(k.bind_config_prompt(h, point(tag)));
    }
    let legacy = Trigger {
        target: Target::Llm,
        source: Source::External,
        expires_us: u64::MAX,
        max_fires: 100.try_into().unwrap(),
        policy: None,
    };
    let old = k
        .register_in_ring(Ring::Supervisor, 2, Rights::ALL, legacy)
        .unwrap();
    let old_peer = k
        .register_in_ring(Ring::Supervisor, 3, Rights::ALL, legacy)
        .unwrap();
    for h in [old, old_peer] {
        assert!(k.bind_prompt(h, point("legacy"), vec![Block::Text("legacy".into())]));
    }
    let mut h = Harness::new(k);
    // The host handed both callers the two old browser names on another
    // instance: the exposure check comes before anything else.
    h.allow(leaf, peer, "@macro").unwrap();
    h.allow(old, old_peer, "@macro").unwrap();
    h.allow(old, old_peer, "@policy").unwrap();
    let lines = [
        "list",
        "get T1",
        "get T1 source",
        r#"set T1 {"input":{"blocks":[{"text":"x"}]}}"#,
        "pause T1",
        "resume T1",
        "stop T1 fire",
        "stop T1 all",
        "delete T1",
        "renew T1",
        "copy T1 {}",
        "new T1 {}",
        "new base {}",
        "new self {}",
        r#"extend T1 {"limits":{"max_fires":2}}"#,
        r#"reincarnate T1 {"limits":{"max_fires":2}}"#,
        "perms",
        "perms T1",
        "grant T2 T2 macro",
        "revoke T2 T2 macro",
        "grant T2 T2 policy",
        "revoke T2 T2 policy",
        "grant T2 T2 text",
        "grant T2 T2 @text",
        "grant T2 T2 text @",
        "grant T2 T2 @@text",
        "revoke T2 T2 @text",
        "set T1 {bad",
        "new base {bad",
        "grant T2 T2",
        "frobnicate T1",
    ];
    for (who, event, label) in [
        (
            leaf,
            Event::ExternalChannel {
                channel: "leaf".into(),
            },
            "ring 2",
        ),
        (old, Event::External, "unmanaged ring 1"),
    ] {
        let mut t = h.kernel_mut().trigger(who, event, 1, || true).unwrap();
        for line in lines {
            assert_eq!(h.tg(&mut t, line, 1), Err(Error::Denied), "{label}: {line}");
        }
        // An over-long line is a ring error here, not a length error.
        let over = format!(
            r#"set T1 {{"input":{{"blocks":[{{"text":"{}"}}]}}}}"#,
            "x".repeat(9000)
        );
        assert_eq!(h.tg(&mut t, &over, 1), Err(Error::Denied), "{label}: over-long");
        assert_eq!(h.tg(&mut t, "+", 1).unwrap(), json!(true), "{label}");
        h.kernel_mut().fail(t);
    }
    assert!(!h.has(peer, peer, "macro"));
    assert!(!h.has(old_peer, old_peer, "macro"));
    assert!(!h.has(old_peer, old_peer, "policy"));
}

#[test]
fn a_refused_new_leaves_no_instance_and_no_event() {
    let mut k = kernel();
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(instance("host", "root")), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    // T2 carries no prompt: it cannot anchor a model child.
    let bare = k
        .register_config(1, Ring::Supervisor, Rights::ALL, Arc::new(instance("sup", "sup")), 0)
        .unwrap();
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    full(&mut h, root, bare);
    let before = h.kernel().live_instances();
    let mut t = turn_of(&mut h, root, "host", 10);
    // Adoption of the instances the host created is bookkeeping of its own;
    // what follows must leave nothing behind.
    assert!(h.tg(&mut t, "list", 10).is_ok());
    h.drain_events();
    let lines = [
        // the anchor instance has no prefix
        (format!("new T2 {}", child_patch("x", 1000)), Error::Denied),
        // admission refuses a period of one millisecond
        (
            format!(
                "new base {}",
                json!({
                    "source": {"kind": "periodic", "period_ms": 1, "first_ms": null},
                    "limits": {"budget": {"rpm_class": "reserved"}},
                    "input": {"blocks": [{"kind": "text", "text": "x"}]},
                })
            ),
            Error::Capacity,
        ),
        // the program the target names is not installed
        (
            format!(
                "new base {}",
                json!({
                    "source": {"kind": "external", "external": {"channel": "x"}},
                    "target": {"kind": "program", "program": {"id": 99, "function": "x"}},
                })
            ),
            Error::Capacity,
        ),
    ];
    for (line, expected) in lines {
        assert_eq!(h.tg(&mut t, &line, 10), Err(expected), "{line}");
        assert_eq!(h.kernel().live_instances(), before, "{line}");
        assert!(h.kernel_mut().drain_events().is_empty(), "{line}");
        assert!(h.drain_events().is_empty(), "{line}");
        assert_eq!(h.resolve("T3"), Err(Error::Denied), "{line}");
    }
    h.kernel_mut().fail(t);
}

#[test]
fn a_host_replacement_does_not_lock_the_model_out() {
    let mut w = World::new();
    let root = w.root;
    assert_eq!(
        w.tg(root, &format!("set T1 {}", text_patch("one"))).unwrap(),
        json!(true)
    );
    assert_eq!(w.tg(root, "get T1").unwrap()["version"], 2);
    // The host replaces the configuration twice behind the harness.
    for (version, text) in [(3, "host one"), (4, "host two")] {
        let mut next = TriggerConfig::clone(w.h.kernel().config(root).unwrap());
        next.input.blocks[0].text = text.to_string();
        w.h
            .kernel_mut()
            .replace_config(
                root,
                Arc::new(next),
                ConfigVersion::new(version).unwrap(),
                w.clock,
            )
            .unwrap();
    }
    let got = w.tg(root, "get T1").unwrap();
    assert_eq!(got["version"], 4, "the model sees the kernel's version");
    assert_eq!(got["text"], "host two");
    w.h.drain_events();
    // The model continues from there, and the versions stay consecutive.
    assert_eq!(
        w.tg(root, &format!("set T1 {}", text_patch("model"))).unwrap(),
        json!(true)
    );
    assert_eq!(w.tg(root, "get T1").unwrap()["version"], 5);
    assert_eq!(w.tg(root, "get T1").unwrap()["text"], "model");
    let stale = json!({"v": 4, "input": {"blocks": [{"text": "stale"}]}}).to_string();
    assert_eq!(w.tg(root, &format!("set T1 {stale}")), Err(Error::Invalid));
    let fresh = json!({"v": 5, "input": {"blocks": [{"text": "fresh"}]}}).to_string();
    assert_eq!(w.tg(root, &format!("set T1 {fresh}")).unwrap(), json!(true));
    assert_eq!(w.tg(root, "get T1").unwrap()["version"], 6);
    // The events carry the kernel's versions too.
    let edited: Vec<u64> = w
        .h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            HarnessEvent::Config(c) if c.kind == ConfigEventKind::Edited => Some(c.version.get()),
            _ => None,
        })
        .collect();
    assert_eq!(edited, [5, 6]);
}

#[test]
fn stop_fire_keeps_the_generation_and_lets_the_round_in_flight_finish() {
    let mut k = kernel();
    k.define_tool("type", Offer::Direct(Builtin::Type));
    let tools = Tools {
        core: false,
        tail: vec!["type".into()],
    };
    let mut c = instance("sup", "sup");
    c.input.tools = tools.clone();
    let sup = k
        .register_config(0, Ring::Supervisor, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    let mut c = instance("root", "root");
    c.input.tools = tools;
    let root = k
        .register_config(1, Ring::System, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(sup, point("sup")));
    assert!(k.bind_config_prompt(root, point("root")));
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    full(&mut h, root, sup);
    full(&mut h, sup, sup);
    // A round of T1 is in flight when the stop arrives.
    let round = turn_of(&mut h, sup, "sup", 1);
    let stream = h.kernel_mut().open_stream(round, 1).unwrap();
    let mut t = turn_of(&mut h, root, "root", 1);
    assert_eq!(h.tg(&mut t, "stop T1 fire", 1).unwrap(), json!(true));
    h.kernel_mut().fail(t);
    // The round in flight keeps its permissions: a tool call and the commit
    // of its context still work.
    h.kernel_mut()
        .tool_chunk(stream, 1, br#"{"action":{"type":{"text":"x"}}}"#, true, 1)
        .unwrap();
    let job = h
        .kernel_mut()
        .next_job(1)
        .unwrap()
        .expect("the effect is allowed");
    h.kernel_mut().job_done(job.ticket, true, 1).unwrap();
    h.kernel_mut().close_stream(stream, 1).unwrap();
    let mut round = h
        .kernel_mut()
        .collect_stream(stream, &mut Window::new(1))
        .unwrap()
        .unwrap();
    assert!(
        h.kernel_mut()
            .commit_branch(
                &mut round,
                vec![json!({"role": "assistant", "content": "done"})]
            )
            .is_some()
    );
    // The round ends without a Grace round.
    assert_eq!(h.finish(round), Outcome::Continued);
    assert!(h.kernel().is_stopped(sup));
    // No further emission of this generation.
    let external = || Event::ExternalChannel {
        channel: "sup".to_string(),
    };
    assert!(h.kernel_mut().trigger(sup, external(), 2, || true).is_none());
    assert_eq!(h.kernel().next_due_us(sup), None);
    assert!(h.ready(2, |_| true).unwrap().is_empty());
    // It stays addressable, with status `stopped` and its grants.
    let mut t = turn_of(&mut h, root, "root", 2);
    let got = h.tg(&mut t, "get T1", 2).unwrap();
    assert_eq!(got["state"]["status"], "stopped");
    assert_eq!(got["paused"], false);
    assert!(!h.tg(&mut t, "perms T1", 2).unwrap()["grants"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(
        h.tg(&mut t, "list", 2)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "T1" && row["status"] == "stopped")
    );
    assert!(h.has(sup, sup, "read"));
    // `resume` does not undo it.
    assert_eq!(h.tg(&mut t, "resume T1", 2).unwrap(), json!(true));
    assert!(h.kernel_mut().trigger(sup, external(), 3, || true).is_none());
    // Only a new generation emits again.
    assert_eq!(
        h.tg(&mut t, &format!("reincarnate T1 {}", text_patch("next")), 3)
            .unwrap(),
        json!("T1.2")
    );
    h.kernel_mut().fail(t);
    let next = h.resolve("T1.2").unwrap();
    assert!(h.kernel_mut().trigger(next, external(), 4, || true).is_some());
}

#[test]
fn stop_all_cancels_the_program_in_flight_and_delete_removes_the_routes() {
    let mut k = kernel();
    install_program(&mut k, 17);
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(instance("root", "root")), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    let program = || {
        let mut c = instance("unused", "");
        c.source.kind = SourceKind::Signal;
        c.source.signal = Some(SignalSpec { name: "*".into() });
        c.source.external = None;
        c.target.kind = TargetKind::Program;
        c.target.program = Some(ProgramRef {
            id: 17,
            version: None,
            function: "predict".into(),
        });
        c.limits.budget.rpm_class = RpmClass::Shared;
        c.schedule.max_inflight = Some(2);
        c
    };
    let prog = k
        .register_config(1, Ring::Reactor, Rights::ALL, Arc::new(program()), 0)
        .unwrap();
    let prog2 = k
        .register_config(2, Ring::Reactor, Rights::ALL, Arc::new(program()), 0)
        .unwrap();
    let executor = |k: &mut Kernel, slot: usize, dest: Handle| {
        k.register_executor(
            slot,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
            CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap(),
            vec![Block::Text("go".into())],
            vec![("invoice".to_string(), dest)],
        )
        .unwrap()
    };
    let exec = executor(&mut k, 3, prog);
    let exec2 = executor(&mut k, 4, prog2);
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    full(&mut h, root, prog);
    full(&mut h, root, prog2);
    let predict = h.kernel().resolve(17, "predict").unwrap();
    // An invocation of T2 is in flight, and an executor reaches its endpoint.
    let inv = h
        .kernel_mut()
        .trigger(
            prog,
            Event::Signal {
                name: "*".to_string(),
            },
            1,
            || panic!("no model round"),
        )
        .unwrap();
    h.kernel_mut()
        .enqueue_program(Invocation { turn: inv, event: 0 })
        .unwrap();
    let run = h.kernel_mut().next_program(17, 2, |_| panic!()).unwrap();
    assert!(h.kernel_mut().set_call_grant(exec, predict, true));
    let mut et = h
        .kernel_mut()
        .trigger(exec, Event::External, 2, || true)
        .unwrap();
    let child = h
        .kernel_mut()
        .run_macro(&mut et, r#"{"op":"invoice"}"#, 2, |_, _| true, || true)
        .expect("the executor reaches its endpoint");
    h.kernel_mut().fail(child);
    h.kernel_mut().fail(et);
    // stop all: every permission goes, the program in flight is cancelled at
    // its commit point, and the instance retires.
    let mut t = turn_of(&mut h, root, "root", 3);
    assert_eq!(h.tg(&mut t, "stop T2 all", 3).unwrap(), json!(true));
    assert!(
        h.kernel_mut()
            .program_effect(&run.turn, Action::Display { text: "x".into() }, 3)
            .is_err()
    );
    assert_eq!(h.tg(&mut t, "get T2", 3), Err(Error::Denied));
    assert!(h.tg(&mut t, "perms T2", 3).unwrap()["grants"]
        .as_array()
        .unwrap()
        .is_empty());
    h.kernel_mut().fail(t);
    h.kernel_mut().fail(run.turn);
    assert!(!h.kernel().is_stopped(prog));
    assert_eq!(h.resolve("T2"), Err(Error::Denied));
    assert!(
        h.kernel()
            .state(prog)
            .is_none_or(|s| s.status() == Status::Revoked)
    );
    // delete takes the route of an executor with it.
    assert!(h.kernel_mut().set_call_grant(exec2, predict, true));
    let mut t = turn_of(&mut h, root, "root", 4);
    assert_eq!(h.tg(&mut t, "delete T3", 4).unwrap(), json!(true));
    h.kernel_mut().fail(t);
    let mut et = h
        .kernel_mut()
        .trigger(exec2, Event::External, 5, || true)
        .unwrap();
    let req = h
        .kernel()
        .responses_request(&et, 5, Window::new(1).snapshot(), |_| None)
        .unwrap();
    // With its only route gone the executor offers no operation at all.
    assert!(
        req["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["name"] != "run")
    );
    assert!(
        h.kernel_mut()
            .run_macro(&mut et, r#"{"op":"invoice"}"#, 5, |_, _| true, || true)
            .is_none()
    );
    h.kernel_mut().fail(et);
}

#[test]
fn every_operation_leaves_the_event_it_owes() {
    let mut w = World::new();
    let root = w.root;
    w.full(root, w.sup);
    w.h.allow(root, w.leaf, "@@text").unwrap();
    // Adoption of the instances the host created is bookkeeping of its own;
    // the sequence below starts after it.
    assert!(w.tg(root, "list").is_ok());
    w.h.drain_events();
    fn kinds(w: &mut World) -> Vec<String> {
        w.h
            .drain_events()
            .into_iter()
            .map(|e| match e {
                HarnessEvent::Config(c) => format!("{:?}", c.kind),
                HarnessEvent::GrantChanged { granted, .. } => format!("grant:{granted}"),
                HarnessEvent::Renewed { .. } => "renewed".to_string(),
            })
            .collect()
    }
    // A renewal is its own event; a read leaves nothing.
    assert_eq!(w.tg(root, "+").unwrap(), json!(true));
    assert_eq!(kinds(&mut w), ["renewed"]);
    for line in ["list", "get T1", "perms", "perms T1"] {
        assert!(w.tg(root, line).is_ok(), "{line}");
        assert!(kinds(&mut w).is_empty(), "{line}");
    }
    // A change reports a configuration event.
    assert_eq!(
        w.tg(root, &format!("new base {}", child_patch("child", 1000)))
            .unwrap(),
        json!("T5")
    );
    assert!(kinds(&mut w).contains(&"Created".to_string()));
    assert_eq!(
        w.tg(root, &format!("set T5 {}", text_patch("edited")))
            .unwrap(),
        json!(true)
    );
    assert_eq!(kinds(&mut w), ["Edited"]);
    assert_eq!(w.tg(root, "pause T5").unwrap(), json!(true));
    assert_eq!(kinds(&mut w), ["Paused"]);
    assert_eq!(w.tg(root, "resume T5").unwrap(), json!(true));
    assert_eq!(kinds(&mut w), ["Resumed"]);
    assert_eq!(
        w.tg(root, r#"extend T5 {"limits":{"max_fires":7}}"#).unwrap(),
        json!(true)
    );
    assert_eq!(kinds(&mut w), ["Edited"]);
    // A permission change reports a grant event.
    assert_eq!(w.tg(root, "grant T2 T3 text @").unwrap(), json!(true));
    assert_eq!(kinds(&mut w), ["grant:true"]);
    assert_eq!(w.tg(root, "revoke T2 T3 text @").unwrap(), json!(true));
    assert_eq!(kinds(&mut w), ["grant:false"]);
    assert_eq!(w.tg(root, "stop T5 fire").unwrap(), json!(true));
    assert_eq!(kinds(&mut w), ["Revoked"]);
    assert_eq!(
        w.tg(root, &format!("new T2 {}", child_patch("anchored", 1000)))
            .unwrap(),
        json!("T6")
    );
    assert!(kinds(&mut w).contains(&"Created".to_string()));
    assert_eq!(w.tg(root, "stop T6 all").unwrap(), json!(true));
    assert!(kinds(&mut w).contains(&"Stopped".to_string()));
    // The slot of the stopped instance is free again: the next id is its next
    // generation.
    let copied = w
        .tg(root, &format!("copy T1 {}", child_patch("copy", 1000)))
        .unwrap();
    assert_eq!(copied, json!("T6.2"));
    assert_eq!(
        w.tg(root, &format!("delete {}", copied.as_str().unwrap()))
            .unwrap(),
        json!(true)
    );
    assert!(kinds(&mut w).contains(&"Deleted".to_string()));
    assert_eq!(
        w.tg(root, &format!("reincarnate T1 {}", text_patch("next")))
            .unwrap(),
        json!("T1.2")
    );
    let kinds = kinds(&mut w);
    assert!(kinds.contains(&"Created".to_string()));
    assert!(kinds.contains(&"Deleted".to_string()));
}

#[test]
fn staged_child_reincarnation_checks_authority_and_waits_for_the_creating_turn() {
    for cancel in [false, true] {
        let mut w = World::new();
        let now = w.tick();
        let mut parent = w.turn(w.root, now);
        let new = format!("new self {}", child_patch("pending", 1000));
        assert_eq!(w.h.tg(&mut parent, &new, now), Ok(json!("T5")));
        let child = w.h.resolve("T5").unwrap();
        let change = format!("reincarnate T5 {}", text_patch("updated"));
        assert!(w.h.kernel_mut().enable_management(w.sup, true));
        assert_eq!(w.tg(w.sup, &change), Err(Error::Denied));
        w.full(w.sup, child);
        assert_eq!(w.tg(w.sup, &change), Err(Error::Capacity));
        assert_eq!(w.h.resolve("T5"), Ok(child));
        assert_eq!(w.h.kernel().config_version(child), Some(1));
        assert!(w.h.ready(1_500_000, |_| true).unwrap().is_empty());
        w.clock = 1_500_001;
        let k = w.h.kernel_mut();
        if cancel {
            assert!(k.revoke(None, w.root, Rights::COMMIT, |_, _, _| true));
        }
        let stream = k.open_stream(parent, w.clock).unwrap();
        k.close_stream(stream, w.clock).unwrap();
        let mut parent = k.collect_stream(stream, &mut Window::new(1)).unwrap().unwrap();
        let committed = k.commit_branch(&mut parent, vec![json!({"role":"assistant","content":"done"})]);
        assert_eq!(committed.is_some(), !cancel);
        k.fail(parent);
        if cancel {
            assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
            assert_eq!(w.tg(w.sup, &change), Err(Error::Denied));
        } else {
            assert_eq!(w.tg(w.sup, &change), Ok(json!("T5.2")));
            assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
            assert!(w.h.resolve("T5.2").is_ok());
        }
    }
}

#[test]
fn a_refused_reincarnate_leaves_the_old_generation_exactly_as_it_was() {
    let mut k = kernel();
    install_program(&mut k, 17);
    let mut c = instance("host", "root");
    c.source.kind = SourceKind::Periodic;
    c.source.external = None;
    c.source.period_ms = Some(1000);
    c.limits.budget.rpm_class = RpmClass::Reserved;
    c.limits.expires_at_us = Some(2_500_000);
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    let sup = k
        .register_config(1, Ring::Supervisor, Rights::ALL, Arc::new(instance("sup", "sup")), 0)
        .unwrap();
    assert!(k.bind_config_prompt(sup, point("sup")));
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    full(&mut h, root, sup);
    full(&mut h, sup, sup);
    let now = 1_000_000;
    // The issuing round of T1 and an unrelated round of T2 are in flight.
    let mut t = h
        .kernel_mut()
        .trigger(root, Event::Timer, now, || true)
        .unwrap();
    let other = h
        .kernel_mut()
        .trigger(
            sup,
            Event::ExternalChannel {
                channel: "sup".into(),
            },
            now,
            || true,
        )
        .unwrap();
    assert!(h.tg(&mut t, "list", now).is_ok());
    h.drain_events();
    let instances = h.kernel().live_instances();
    let version = h.tg(&mut t, "get T1", now).unwrap()["version"].clone();
    let text = json!({"input": {"blocks": [{"text": "x"}]}});
    // Every pre-check, one failing case each: six forced, the rest by input.
    let cases: Vec<(&str, Option<HarnessFault>, String, Error)> = vec![
        (
            "anchor",
            Some(HarnessFault::Anchor),
            format!("reincarnate T1 {text}"),
            Error::Denied,
        ),
        (
            "bind",
            Some(HarnessFault::Bind),
            format!("reincarnate T1 {text}"),
            Error::Invalid,
        ),
        (
            "slot",
            Some(HarnessFault::Slot),
            format!("reincarnate T1 {text}"),
            Error::Capacity,
        ),
        (
            "ring",
            Some(HarnessFault::Ring),
            format!("reincarnate T1 {text}"),
            Error::Denied,
        ),
        (
            "adopt",
            Some(HarnessFault::Adopt),
            format!("reincarnate T1 {text}"),
            Error::Capacity,
        ),
        (
            "commit",
            Some(HarnessFault::Commit),
            format!("reincarnate T1 {text}"),
            Error::Invalid,
        ),
        (
            "protocol",
            None,
            format!(
                "reincarnate T1 {}",
                json!({"inference": {"protocol": "compact"}})
            ),
            Error::Invalid,
        ),
        (
            "never fires",
            None,
            format!("reincarnate T1 {}", json!({"source": {"period_ms": 2000}})),
            Error::Capacity,
        ),
        (
            "admission",
            None,
            format!(
                "reincarnate T1 {}",
                json!({"source": {"period_ms": 1}, "limits": {"budget": {"rpm_class": "reserved"}}})
            ),
            Error::Capacity,
        ),
        (
            "target",
            None,
            format!(
                "reincarnate T1 {}",
                json!({"target": {"kind": "program", "program": {"id": 99, "function": "x"}}, "limits": {"budget": {"rpm_class": "shared"}}})
            ),
            Error::Capacity,
        ),
        (
            "function",
            None,
            format!(
                "reincarnate T1 {}",
                json!({"target": {"kind": "program", "program": {"id": 17, "function": "missing"}}, "limits": {"budget": {"rpm_class": "shared"}}})
            ),
            Error::Capacity,
        ),
        (
            "policy",
            None,
            format!(
                "reincarnate T1 {}",
                json!({"target": {"kind": "program", "program": {"id": 17, "function": "reset"}, "policy": "parallel"}, "limits": {"budget": {"rpm_class": "shared"}}})
            ),
            Error::Capacity,
        ),
        (
            "expired",
            None,
            format!("reincarnate T1 {}", json!({"limits": {"expires_at_us": 1}})),
            Error::Capacity,
        ),
        (
            "generation busy",
            None,
            format!("reincarnate T2 {text}"),
            Error::Capacity,
        ),
    ];
    for (name, fault, line, expected) in cases {
        h.inject_fault(fault);
        let got = h.tg(&mut t, &line, now);
        h.inject_fault(None);
        assert_eq!(got, Err(expected), "{name}");
        println!(
            "matrix {name:<16} -> {got:?}; T1 addressable={} T1.2={:?} instances={} grants={} events={} version={}",
            h.resolve("T1").is_ok(),
            h.resolve("T1.2").err(),
            h.kernel().live_instances(),
            VERBS.iter().all(|v| h.has(root, root, v) && h.has(root, root, &format!("@@{v}"))),
            h.drain_events().len(),
            h.tg(&mut t, "get T1", now).unwrap()["version"],
        );
        // The old generation is still there, addressable and not stopped.
        assert!(h.resolve("T1").is_ok(), "{name}");
        assert_eq!(h.resolve("T1.2"), Err(Error::Denied), "{name}");
        assert_eq!(h.resolve("T2.2"), Err(Error::Denied), "{name}");
        assert_eq!(h.kernel().live_instances(), instances, "{name}");
        assert!(!h.kernel().is_stopped(root), "{name}");
        // Every grant is still there, the host roots included.
        for verb in VERBS {
            assert!(h.has(root, root, verb), "{name}: {verb}");
            assert!(h.has(root, root, &format!("@@{verb}")), "{name}: @@{verb}");
        }
        for verb in ["fire", "renew", "commit"] {
            assert!(h.has(root, root, verb), "{name}: {verb}");
        }
        // Neither event queue moved and the kernel version did not.
        assert!(h.drain_events().is_empty(), "{name}");
        assert_eq!(
            h.tg(&mut t, "get T1", now).unwrap()["version"],
            version,
            "{name}"
        );
    }
    // Nothing was consumed: the same command goes through once nothing is wrong.
    assert_eq!(
        h.tg(&mut t, &format!("reincarnate T1 {text}"), now).unwrap(),
        json!("T1.2")
    );
    h.kernel_mut().fail(t);
    h.kernel_mut().fail(other);
}

#[test]
fn derived_watcher_requires_live_sampling_rights_at_creation() {
    let patch = json!({
        "source":{"kind":"frame_change", "external":null, "frame_change":{"feed":1}},
        "capture":{"feeds":[{"id":1,"formats":["raw"],"window":{"latest":{"count":1,"max_age_ms":1000}}}]}
    });
    for command in ["new base", "copy T3", "reincarnate T3"] {
        for lost in [None, Some(Rights::VIEW), Some(Rights::CAPTURE)] {
            let mut w = World::new();
            let root = w.root;
            w.full(root, w.leaf);
            let now = w.tick();
            let mut turn = w.turn(root, now);
            w.h.tg(&mut turn, "list", now).unwrap();
            w.h.drain_events();
            let instances = w.h.kernel().live_instances();
            if let Some(right) = lost {
                assert!(w.h.kernel_mut().revoke(None, root, right, |_, _, _| true));
            }
            let result = w.h.tg(&mut turn, &format!("{command} {patch}"), now);
            if lost.is_some() {
                assert_eq!(result, Err(Error::Denied), "{command} after losing {lost:?}");
                assert_eq!(w.h.kernel().live_instances(), instances);
                assert_eq!(w.h.resolve("T3"), Ok(w.leaf));
                assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
                assert_eq!(w.h.kernel().config(w.leaf).unwrap().source.kind, SourceKind::External);
                assert!(w.h.drain_events().is_empty());
                assert!(w.h.has(root, w.leaf, "new"));
                // The same caller can still create work that does not sample.
                assert_eq!(w.h.tg(&mut turn, &format!("new base {}", child_patch("timer", 1000)), now), Ok(json!("T5")));
            } else {
                let result = result.unwrap_or_else(|e| panic!("{command}: {e:?}"));
                let child = w.h.resolve(result.as_str().unwrap()).unwrap();
                assert_eq!(w.h.kernel().config(child).unwrap().source.kind, SourceKind::FrameChange);
                assert!(w.h.kernel().permits(child, Rights::VIEW | Rights::CAPTURE));
            }
            w.h.kernel_mut().fail(turn);
        }
    }
}

#[test]
fn a_refused_new_or_copy_leaves_no_trace() {
    let mut w = World::new();
    let root = w.root;
    let now = w.tick();
    let mut t = w.turn(root, now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let instances = w.h.kernel().live_instances();
    let line = format!("new base {}", child_patch("x", 1000));
    let copy = format!("copy T1 {}", child_patch("x", 1000));
    let cases = [
        ("anchor", HarnessFault::Anchor, &line, Error::Denied),
        ("bind", HarnessFault::Bind, &line, Error::Invalid),
        ("slot", HarnessFault::Slot, &line, Error::Capacity),
        ("adopt", HarnessFault::Adopt, &line, Error::Capacity),
        ("commit", HarnessFault::Commit, &line, Error::Invalid),
        ("ring", HarnessFault::Ring, &copy, Error::Denied),
    ];
    for (name, fault, line, expected) in cases {
        w.h.inject_fault(Some(fault));
        let got = w.h.tg(&mut t, line, now);
        w.h.inject_fault(None);
        assert_eq!(got, Err(expected), "{name}");
        assert_eq!(w.h.resolve("T5"), Err(Error::Denied), "{name}");
        assert_eq!(w.h.kernel().live_instances(), instances, "{name}");
        assert!(w.h.drain_events().is_empty(), "{name}");
        for verb in VERBS {
            assert!(w.h.has(root, root, verb), "{name}: {verb}");
        }
    }
    w.h.kernel_mut().fail(t);
}

#[test]
fn a_deadline_that_has_come_always_makes_progress() {
    const HOUR: u64 = 3_600_000_000;
    let mut w = World::new();
    let (root, sup, peer) = (w.root, w.sup, w.peer);
    w.full(root, sup);
    w.full(root, peer);
    fn progress(h: &mut Harness, now: u64) -> bool {
        let before = h.kernel().live_instances();
        let turns = h.ready(now, |_| true).unwrap();
        let moved = !turns.is_empty() || h.kernel().live_instances() != before;
        for t in turns {
            h.kernel_mut().fail(t);
        }
        moved
    }
    fn check(h: &mut Harness, now: u64, label: &str) {
        if let Some(d) = h.deadline()
            && d <= now
        {
            assert!(
                progress(h, now),
                "{label}: the deadline {d} has come at {now} and nothing moved"
            );
        }
    }
    let now = w.tick();
    // A due timer starts a round.
    assert_eq!(
        w.tg(root, &format!("new base {}", child_patch("child", 1000)))
            .unwrap(),
        json!("T5")
    );
    check(&mut w.h, now + 1_000_000, "due timer");
    assert_eq!(w.tg(root, "delete T5").unwrap(), json!(true));
    // A round that ends without a renewal leaves a Grace round pending.
    let round = w.turn(sup, now + 2_000_000);
    assert_eq!(w.h.finish(round), Outcome::ScheduleGrace);
    check(&mut w.h, now + 2_000_000, "pending grace");
    // Another instance stops the emission of T4 while its Grace round is pending.
    let round = w.turn(peer, now + 3_000_000);
    assert_eq!(w.h.finish(round), Outcome::ScheduleGrace);
    let mut t = w.turn(root, now + 3_000_000);
    assert_eq!(w.h.tg(&mut t, "stop T4 fire", now + 3_000_000).unwrap(), json!(true));
    w.h.kernel_mut().fail(t);
    assert!(w.h.kernel().is_stopped(peer));
    // The scheduler has nothing to wake for, and says so.
    for step in 1..=5 {
        let at = now + 3_000_000 + step;
        assert!(w.h.ready(at, |_| true).unwrap().is_empty());
        assert!(w.h.deadline().is_none_or(|d| d > at), "step {step}");
    }
    // At its expiry the stopped instance ends: that is progress too.
    check(&mut w.h, HOUR, "stopped at expiry");
    assert_eq!(w.h.resolve("T4"), Err(Error::Denied));
}

#[test]
fn a_limit_only_edit_keeps_the_host_retarget_to_a_program() {
    let mut w = World::with_leaf(instance("leaf", "leaf"));
    let (root, leaf) = (w.root, w.leaf);
    w.h.allow(root, leaf, "write:limits.max_fires").unwrap();
    w.tg(root, "list").unwrap();
    let now = w.tick();
    let old = w.turn(leaf, now);
    let mut next = (**w.h.kernel().config(leaf).unwrap()).clone();
    next.target.kind = TargetKind::Program;
    next.target.program = Some(ProgramRef {
        id: 17,
        version: Some(1),
        function: "predict".into(),
    });
    next.limits.budget.rpm_class = RpmClass::Shared;
    w.h.kernel_mut()
        .replace_config(leaf, Arc::new(next), ConfigVersion::new(2).unwrap(), now)
        .unwrap();
    w.tg(root, r#"set T3 {"v":2,"limits":{"max_fires":12}}"#)
        .unwrap();
    assert_eq!(w.h.kernel().state(leaf).unwrap().status(), Status::Draining);
    assert_eq!(w.h.kernel().target(leaf), Some(Target::Llm));
    w.h.kernel_mut().fail(old);

    let target = w.h.kernel().resolve(17, "predict").unwrap();
    let now = w.tick();
    let k = w.h.kernel_mut();
    assert_eq!(k.config_version(leaf), Some(3));
    assert_eq!(k.config(leaf).unwrap().limits.max_fires, Some(12));
    let turn = k
        .trigger(
            leaf,
            Event::ExternalChannel {
                channel: "leaf".into(),
            },
            now,
            || panic!("stale model dispatch"),
        )
        .unwrap();
    k.enqueue_program(Invocation { turn, event: 37 }).unwrap();
    let run = k
        .next_program(17, now, |_| panic!("unexpected rejection"))
        .unwrap();
    assert_eq!(run.turn.target(), target);
    assert_eq!(run.event, 37);
    k.fail(run.turn);
    assert_eq!(k.state(leaf).unwrap().inflight(), 0);
}

#[test]
fn stop_fire_keeps_the_replacement_the_host_parked() {
    let mut k = kernel();
    install_program(&mut k, 17);
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(instance("host", "root")), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    let sup = k
        .register_config(1, Ring::Supervisor, Rights::ALL, Arc::new(instance("sup", "sup")), 0)
        .unwrap();
    assert!(k.bind_config_prompt(sup, point("sup")));
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    full(&mut h, root, sup);
    full(&mut h, sup, sup);
    // A round of T2 is in flight; the host parks a replacement of its target.
    let round = turn_of(&mut h, sup, "sup", 1);
    let mut next = TriggerConfig::clone(h.kernel().config(sup).unwrap());
    next.target.kind = TargetKind::Program;
    next.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".into(),
    });
    next.limits.budget.rpm_class = RpmClass::Shared;
    h.kernel_mut()
        .replace_config(sup, Arc::new(next), ConfigVersion::new(2).unwrap(), 1)
        .unwrap();
    assert_eq!(h.kernel().target(sup), Some(Target::Llm));
    // The model stops the emission while the replacement is parked.
    let mut t = turn_of(&mut h, root, "host", 1);
    assert_eq!(h.tg(&mut t, "stop T2 fire", 1).unwrap(), json!(true));
    h.kernel_mut().fail(t);
    // The round returns: the parked replacement takes effect, and the instance
    // stays stopped.
    h.kernel_mut().fail(round);
    assert_eq!(
        h.kernel().target(sup),
        Some(h.kernel().resolve(17, "predict").unwrap())
    );
    assert!(h.kernel().is_stopped(sup));
}

#[test]
fn an_event_of_an_ended_instance_carries_the_kernel_version() {
    let mut w = World::new();
    let root = w.root;
    for name in ["one", "two"] {
        assert!(w.tg(root, &format!("new base {}", child_patch(name, 1000))).is_ok());
    }
    let (t5, t6) = (w.h.resolve("T5").unwrap(), w.h.resolve("T6").unwrap());
    for h in [t5, t6] {
        // The model edits once (kernel version 2), then the host replaces the
        // configuration behind the harness (kernel version 3).
        let mut next = TriggerConfig::clone(w.h.kernel().config(h).unwrap());
        next.input.blocks[0].text = "model".into();
        w.h.kernel_mut()
            .replace_config(h, Arc::new(next), ConfigVersion::new(2).unwrap(), w.clock)
            .unwrap();
        let mut next = TriggerConfig::clone(w.h.kernel().config(h).unwrap());
        next.input.blocks[0].text = "host".into();
        w.h.kernel_mut()
            .replace_config(h, Arc::new(next), ConfigVersion::new(3).unwrap(), w.clock)
            .unwrap();
    }
    w.h.drain_events();
    assert_eq!(w.tg(root, "delete T5").unwrap(), json!(true));
    assert_eq!(w.tg(root, "stop T6 all").unwrap(), json!(true));
    let versions: Vec<(ConfigEventKind, u64)> = w
        .h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            HarnessEvent::Config(c) => Some((c.kind, c.version.get())),
            _ => None,
        })
        .collect();
    assert_eq!(
        versions,
        [
            (ConfigEventKind::Deleted, 3),
            (ConfigEventKind::Stopped, 3)
        ]
    );
}

#[test]
fn adopting_an_instance_reports_the_rights_it_gets_on_itself() {
    let mut w = World::new();
    let root = w.root;
    assert!(w.tg(root, "list").is_ok());
    w.h.drain_events();
    // The host registers another instance; a read-only command adopts it.
    let extra = w
        .h
        .kernel_mut()
        .register_config(
            4,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(instance("extra", "extra")),
            0,
        )
        .unwrap();
    assert!(w.h.kernel_mut().bind_config_prompt(extra, point("extra")));
    assert!(w.tg(root, "list").is_ok());
    let granted: Vec<(String, String)> = w
        .h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            HarnessEvent::GrantChanged {
                holder,
                right,
                granted: true,
                ..
            } => Some((holder, right)),
            _ => None,
        })
        .collect();
    assert!(granted.contains(&("T5".to_string(), "fire".to_string())));
    assert!(granted.contains(&("T5".to_string(), "stop".to_string())));
    assert!(w.h.has(extra, extra, "fire"));
}

#[test]
fn the_first_management_command_respects_prior_self_grant_withdrawal() {
    let mut w = World::new();
    let root = w.root;
    assert!(w.h.has(root, root, "pause"));
    w.h.withdraw(root, root, "pause");
    assert!(!w.h.has(root, root, "pause"));
    assert_eq!(w.tg(root, "pause T1"), Err(Error::Denied));
    assert_eq!(w.h.kernel().state(root).unwrap().status(), Status::Running);
    assert!(w.h.has(root, root, "fire"));
    assert!(!w.h.has(root, root, "resume"));
    w.h.allow(root, root, "pause").unwrap();
    w.tg(root, "pause T1").unwrap();
    assert_eq!(w.h.kernel().state(root).unwrap().status(), Status::Paused);
}

#[test]
fn a_restored_host_revision_keeps_withdrawals_until_the_generation_changes() {
    use hyperreactor_kernel::checkpoint::resume_restored_trigger;

    let mut w = World::new();
    let root = w.root;
    let extra =
        w.h.kernel_mut()
            .register_config(
                4,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(instance("extra", "extra")),
                0,
            )
            .unwrap();
    w.tg(root, "list").unwrap();
    assert!(w.h.has(extra, extra, "new"));
    w.h.withdraw(extra, extra, "new");
    let mut edited = (**w.h.kernel().config(extra).unwrap()).clone();
    edited.limits.max_fires = Some(7);
    w.h.kernel_mut()
        .replace_config(
            extra,
            Arc::new(edited),
            ConfigVersion::new(2).unwrap(),
            w.clock,
        )
        .unwrap();

    // Save before the next management command has observed the host revision.
    w.h = checkpoint_copy(&w, "host edit");
    assert!(resume_restored_trigger(w.h.kernel_mut(), root));
    assert!(resume_restored_trigger(w.h.kernel_mut(), extra));
    assert!(w.h.kernel_mut().bind_config_prompt(root, point("root")));
    w.h.drain_events();
    w.tg(root, "list").unwrap();
    assert!(!w.h.has(extra, extra, "new"));
    assert!(w.h.has(extra, extra, "stop"));
    assert!(!w.h.drain_events().iter().any(|e| matches!(e,
        HarnessEvent::GrantChanged { holder, granted: true, .. } if holder == "T5"
    )));
    assert!(
        w.h.kernel_mut()
            .revoke(None, extra, Rights::FIRE, |_, _, _| true)
    );
    let replacement =
        w.h.kernel_mut()
            .register_config(
                4,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(instance("extra", "extra")),
                w.clock,
            )
            .unwrap();
    assert_ne!(replacement, extra);
    w.tg(root, "list").unwrap();
    assert!(w.h.has(replacement, replacement, "new"));
    assert!(!w.h.has(extra, extra, "new"));
}

#[test]
fn a_capture_feed_id_that_collides_with_block_positions_is_refused() {
    let mut k = kernel();
    let feed = |id: u32| FeedSpec {
        id,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1000,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut c = instance("host", "root");
    c.capture.feeds = vec![feed(1 << 31)];
    // The binding check answers for any configuration, and registration
    // refuses the same configuration.
    assert_eq!(
        k.check_config_binding(&c, &point("root")),
        Err(BindError::FeedId(1 << 31))
    );
    assert_eq!(
        k.register_config(0, Ring::System, Rights::ALL, Arc::new(c.clone()), 0),
        Err(RegisterError::Binding(BindError::FeedId(1 << 31)))
    );
    // Ids below the bit bind, and two such feeds never share an id.
    c.capture.feeds = vec![feed(0), feed((1 << 31) - 1)];
    assert_eq!(k.check_config_binding(&c, &point("root")), Ok(()));
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    let ids: Vec<u32> = k.feeds(root).unwrap().map(|f| f.id).collect();
    assert_eq!(ids, [CAPTURE_FEED_ID_OFFSET, u32::MAX]);
    // Through tg the same configuration is refused, and nothing is created.
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    let mut t = turn_of(&mut h, root, "host", 1);
    assert!(h.tg(&mut t, "list", 1).is_ok());
    h.drain_events();
    let patch = json!({
        "source": {"kind": "external", "external": {"channel": "x"}},
        "input": {"blocks": [{"kind": "text", "text": "x"}]},
        "capture": {"feeds": [{"id": 1 << 31, "window": {"latest": {"count": 1, "max_age_ms": 1000}}}]},
    });
    let instances = h.kernel().live_instances();
    assert_eq!(
        h.tg(&mut t, &format!("new base {patch}"), 1),
        Err(Error::Invalid)
    );
    assert_eq!(h.kernel().live_instances(), instances);
    assert!(h.drain_events().is_empty());
    h.kernel_mut().fail(t);
}

#[test]
fn a_reincarnated_generation_is_deleted_under_its_kernel_version() {
    let mut w = World::new();
    let root = w.root;
    let now = w.tick();
    let mut t = w.turn(root, now);
    // The host replaces the configuration behind the harness: the kernel is
    // at version 2, the store the reducer reads still says 1.
    let mut next = TriggerConfig::clone(w.h.kernel().config(root).unwrap());
    next.input.blocks[0].text = "host".into();
    w.h.kernel_mut()
        .replace_config(root, Arc::new(next), ConfigVersion::new(2).unwrap(), now)
        .unwrap();
    w.h.drain_events();
    assert_eq!(
        w.h.tg(&mut t, &format!("reincarnate T1 {}", text_patch("next")), now)
            .unwrap(),
        json!("T1.2")
    );
    let events: Vec<(ConfigEventKind, String, u64)> = w
        .h
        .drain_events()
        .into_iter()
        .filter_map(|e| match e {
            HarnessEvent::Config(c) => Some((
                c.kind,
                c.after
                    .as_ref()
                    .or(c.before.as_ref())
                    .map(|x| x.identity.id.clone())
                    .unwrap_or_default(),
                c.version.get(),
            )),
            _ => None,
        })
        .collect();
    // The old generation goes under the kernel version it had, not under the
    // store's; the new one starts at 1.
    assert!(events.contains(&(ConfigEventKind::Deleted, "T1".to_string(), 2)), "{events:?}");
    assert!(events.contains(&(ConfigEventKind::Created, "T1.2".to_string(), 1)), "{events:?}");
    w.h.kernel_mut().fail(t);
}

#[test]
fn a_capture_feed_id_that_collides_is_refused_on_replacement() {
    let mut k = kernel();
    let feed = |id: u32| FeedSpec {
        id,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1000,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut c = instance("host", "root");
    c.capture.feeds = vec![feed(0)];
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    let mut t = turn_of(&mut h, root, "host", 1);
    assert!(h.tg(&mut t, "list", 1).is_ok());
    // The host replaces the configuration: the colliding id is refused and
    // the effective configuration stays what it was.
    let mut next = TriggerConfig::clone(h.kernel().config(root).unwrap());
    next.capture.feeds = vec![feed(0), feed(1 << 31)];
    assert_eq!(
        h.kernel_mut()
            .replace_config(root, Arc::new(next), ConfigVersion::new(2).unwrap(), 1),
        Err(ReplaceError::FeedId(1 << 31))
    );
    let ids: Vec<u32> = h.kernel().feeds(root).unwrap().map(|f| f.id).collect();
    assert_eq!(ids, [CAPTURE_FEED_ID_OFFSET]);
    // The same through `set`: refused, nothing changes, no event.
    h.drain_events();
    let window = json!({"latest": {"count": 1, "max_age_ms": 1000}});
    let patch = json!({"capture": {"feeds": [
        {"id": 0, "window": window},
        {"id": 2147483648u32, "window": window},
    ]}});
    assert_eq!(
        h.tg(&mut t, &format!("set T1 {patch}"), 2),
        Err(Error::Invalid)
    );
    assert!(h.drain_events().is_empty());
    assert_eq!(h.tg(&mut t, "get T1", 2).unwrap()["version"], 1);
    let ids: Vec<u32> = h.kernel().feeds(root).unwrap().map(|f| f.id).collect();
    assert_eq!(ids, [CAPTURE_FEED_ID_OFFSET]);
    h.kernel_mut().fail(t);
}

#[test]
fn a_caller_without_authority_learns_nothing() {
    let mut w = World::new();
    let root = w.root;
    let sup = w.sup;
    // A caller with no grant at all, in the Ring that has the whole grammar.
    let stranger = w
        .h
        .kernel_mut()
        .register_config(
            4,
            Ring::System,
            Rights::ALL,
            Arc::new(instance("stranger", "stranger")),
            0,
        )
        .unwrap();
    assert!(w.h.kernel_mut().bind_config_prompt(stranger, point("stranger")));
    let now = w.tick();
    let mut t = turn_of(&mut w.h, stranger, "stranger", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    // Not even what an instance has on itself: this caller holds no grant.
    for op in ["new", "commit"] {
        w.h.withdraw(stranger, stranger, op);
    }
    // T2 has a round in flight, T1 and T3 do not, T9 does not exist, C7 is an
    // anchor the kernel cannot resolve.
    let busy = w.turn(sup, now);
    let patch = child_patch("x", 1000);
    for line in [
        format!("new base {patch}"),
        format!("new self {patch}"),
        format!("new T1 {patch}"),
        format!("new T2 {patch}"),
        format!("new T3 {patch}"),
        format!("new T9 {patch}"),
        format!("new C7 {patch}"),
        format!("copy T1 {patch}"),
        format!("copy T2 {patch}"),
        format!("copy T9 {patch}"),
        format!("reincarnate T1 {}", text_patch("x")),
        format!("reincarnate T2 {}", text_patch("x")),
        format!("reincarnate T3 {}", text_patch("x")),
        format!("reincarnate T9 {}", text_patch("x")),
    ] {
        assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied), "{line}");
    }
    w.h.kernel_mut().fail(t);
    w.h.kernel_mut().fail(busy);
    // The same caller with the rights gets the real answers.
    w.full(root, stranger);
    for op in ["new", "commit"] {
        w.h.allow(stranger, stranger, op).unwrap();
    }
    let now = w.tick();
    let mut t = turn_of(&mut w.h, stranger, "stranger", now);
    assert_eq!(
        w.h.tg(&mut t, &format!("new base {patch}"), now).unwrap(),
        json!("T6")
    );
    assert_eq!(
        w.h.tg(&mut t, &format!("new T9 {patch}"), now),
        Err(Error::Denied)
    );
    w.h.kernel_mut().fail(t);
}

#[test]
fn the_command_anchor_decides_the_prefix() {
    let mut w = World::new();
    let root = w.root;
    let sup = w.sup;
    for verb in VERBS {
        w.h.allow(root, sup, verb).unwrap();
    }
    let now = w.tick();
    let mut t = w.turn(root, now);
    // Both patches rewrite the anchor of the child; the prefix still comes
    // from the command: T2's own.
    let patch = |tag: &str| {
        json!({
            "source": {"kind": "external", "external": {"channel": tag}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
            "input": {"blocks": [{"kind": "text", "text": tag}]},
            "context": {"anchor": "self"},
        })
        .to_string()
    };
    let a = w.h.tg(&mut t, &format!("new T2 {}", patch("a")), now + 1).unwrap();
    let b = w.h.tg(&mut t, &format!("copy T2 {}", patch("b")), now + 2).unwrap();
    assert_eq!(a, json!("T5"));
    assert_eq!(b, json!("T6"));
    w.h.kernel_mut().fail(t);
    let a = w.h.resolve(a.as_str().unwrap()).unwrap();
    let b = w.h.resolve(b.as_str().unwrap()).unwrap();
    for (id, channel) in [(a, "a"), (b, "b")] {
        let turn = turn_of(&mut w.h, id, channel, now + 3);
        let req = w
            .h
            .kernel()
            .responses_request(&turn, now + 3, Window::new(1).snapshot(), |_| None)
            .unwrap();
        assert_eq!(req["input"][0]["content"], "sup", "{channel}");
        w.h.kernel_mut().fail(turn);
    }
    // `new base` keeps the prefix of the issuing round, whatever the patch says.
    w.clock = 100;
    let now = w.tick();
    let mut t = w.turn(root, now);
    let c = w.h.tg(&mut t, &format!("new base {}", patch("c")), now).unwrap();
    w.h.kernel_mut().fail(t);
    let c = w.h.resolve(c.as_str().unwrap()).unwrap();
    let turn = turn_of(&mut w.h, c, "c", now + 1);
    let req = w
        .h
        .kernel()
        .responses_request(&turn, now + 1, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(req["input"][0]["content"], "root");
    w.h.kernel_mut().fail(turn);
}

#[test]
fn a_forced_commit_failure_belongs_to_creation_commands_only() {
    let mut w = World::new();
    let root = w.root;
    let sup = w.sup;
    for verb in VERBS {
        w.h.allow(root, sup, verb).unwrap();
        w.h.allow(root, sup, &format!("@@{verb}")).unwrap();
    }
    let now = w.tick();
    let mut t = w.turn(root, now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    w.h.inject_fault(Some(HarnessFault::Commit));
    // `set`, `pause`, `resume` and `stop` commit whatever passed their checks.
    assert_eq!(
        w.h.tg(&mut t, &format!("set T2 {}", text_patch("x")), now),
        Ok(json!(true))
    );
    assert_eq!(w.h.tg(&mut t, "pause T2", now), Ok(json!(true)));
    assert_eq!(w.h.tg(&mut t, "resume T2", now), Ok(json!(true)));
    assert_eq!(w.h.tg(&mut t, "stop T2 fire", now), Ok(json!(true)));
    // A creation command does not start its commit.
    assert_eq!(
        w.h.tg(&mut t, &format!("new base {}", child_patch("x", 1000)), now),
        Err(Error::Invalid)
    );
    assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
    w.h.inject_fault(None);
    w.h.kernel_mut().fail(t);
}

#[test]
fn only_model_rounds_are_charged() {
    let mut k = Kernel::with_limits(
        4,
        Limits {
            base_rpm: 1,
            hard_rpm: 1,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        },
    )
    .expect("valid limits");
    install_program(&mut k, 17);
    let trigger = |target| Trigger {
        target,
        source: Source::External,
        expires_us: u64::MAX,
        max_fires: 100.try_into().unwrap(),
        policy: None,
    };
    let entry = k.resolve(17, "predict").expect("the exported entry");
    let program = k.register_trigger(1, Rights::ALL, trigger(entry)).unwrap();
    let model = k.register_trigger(2, Rights::ALL, trigger(Target::Llm)).unwrap();
    assert_eq!(k.admission_charges(), (0, 0));
    let round = k.trigger(program, Event::External, 1, || true).unwrap();
    k.fail(round);
    assert_eq!(k.admission_charges(), (0, 0), "a program round is never charged");
    let first = k.trigger(model, Event::External, 2, || true).unwrap();
    assert_eq!(k.admission_charges(), (1, 0));
    assert!(k.trigger(model, Event::External, 3, || true).is_none());
    assert_eq!(k.admission_charges(), (1, 1), "the refused model round is counted");
    k.fail(first);
    // A kernel without limits charges nothing and refuses nothing.
    assert_eq!(Kernel::new(1).admission_charges(), (0, 0));
}

#[test]
fn a_capture_feed_id_that_collides_is_refused_on_registration() {
    let mut k = kernel();
    let feed = |id: u32| FeedSpec {
        id,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 1,
                max_age_ms: 1000,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut c = instance("host", "root");
    c.capture.feeds = vec![feed(0), feed(1 << 31)];
    // Registration refuses what a replacement refuses.
    assert_eq!(
        k.register_config(0, Ring::System, Rights::ALL, Arc::new(c.clone()), 0),
        Err(RegisterError::Binding(BindError::FeedId(1 << 31)))
    );
    assert_eq!(k.live_instances(), 0);
    // Ids below the bit register and bind.
    c.capture.feeds = vec![feed(0), feed((1 << 31) - 1)];
    let root = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(c), 0)
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    // The same through tg: a child that names such a feed is refused, and
    // nothing is created.
    let mut h = Harness::new(k);
    full(&mut h, root, root);
    let mut t = turn_of(&mut h, root, "host", 1);
    assert!(h.tg(&mut t, "list", 1).is_ok());
    let window = json!({"latest": {"count": 1, "max_age_ms": 1000}});
    let patch = json!({
        "source": {"kind": "external", "external": {"channel": "x"}},
        "input": {"blocks": [{"kind": "text", "text": "x"}]},
        "capture": {"feeds": [{"id": 2147483648u32, "window": window}]},
    });
    assert_eq!(
        h.tg(&mut t, &format!("new base {patch}"), 1),
        Err(Error::Invalid)
    );
    assert_eq!(h.kernel().live_instances(), 1);
    h.kernel_mut().fail(t);
}
#[test]
fn every_trigger_leaf_round_trips_through_tg_delegation_and_cascade() {
    use hyperreactor_kernel::contract::field::FIELDS;
    for field in FIELDS {
        for verb in ["read", "write"] {
            if verb == "write" && !field.verbs.write {
                continue;
            }
            // One independent authority tree per verb and leaf. No broad
            // grants on the target can mask an accidental sibling grant.
            let mut w = World::new();
            let (root, sup, leaf, peer) = (w.root, w.sup, w.leaf, w.peer);
            assert!(w.h.kernel_mut().enable_management(sup, true));
            let path = field.path.replace("[*]", "[0]");
            let right = format!("{verb}:{path}");
            let authority = format!("@@{right}");
            w.h.allow(root, leaf, &authority).unwrap_or_else(|e| panic!("{authority}: {e:?}"));
            assert!(!w.h.has(root, leaf, &right), "{right}");
            assert_eq!(w.tg(root, &format!("grant T2 T3 {right} @")), Ok(json!(true)), "{right}");
            assert!(w.h.has(sup, leaf, &format!("@{right}")), "{right}");
            assert!(!w.h.has(sup, leaf, &right), "{right}");
            assert_eq!(w.tg(sup, &format!("grant T4 T3 {right}")), Ok(json!(true)), "{right}");
            assert!(w.h.has(peer, leaf, &right), "{right}");
            assert!(!w.h.has(peer, leaf, &format!("@{right}")), "{right}");
            assert!(w.h.kernel_mut().enable_management(peer, true));
            let expected = hyperreactor_kernel::contract::delta::leaves_of(
                &w.h.kernel().config(leaf).unwrap().to_value(),
            ).into_iter().filter(|(key, _)| key.to_string() == path).collect::<Vec<_>>();
            let seen = w.tg(peer, "get T3");
            if verb == "read" && !expected.is_empty() {
                let receipt = seen.unwrap_or_else(|e| panic!("{right}: {e:?}"));
                assert_eq!(
                    hyperreactor_kernel::contract::delta::leaves_of(&receipt["config"]),
                    expected, "{right}",
                );
            } else {
                // A write-only grant cannot read. An optional absent branch
                // contributes no leaves and must not reveal any sibling either.
                assert_eq!(seen, Err(Error::Denied), "{right}");
            }
            let opposite = if verb == "read" { "write" } else { "read" };
            assert!(!w.h.has(peer, leaf, &format!("{opposite}:{path}")), "{right}");
            for other in FIELDS {
                let sibling = other.path.replace("[*]", "[0]");
                if sibling != path {
                    assert!(!w.h.has(peer, leaf, &format!("{verb}:{sibling}")), "{right} reached {sibling}");
                }
            }
            if path.contains("[0]") {
                let sibling = path.replace("[0]", "[1]");
                assert!(!w.h.has(peer, leaf, &format!("{verb}:{sibling}")), "{right} reached {sibling}");
            }
            assert_eq!(w.tg(root, &format!("revoke T2 T3 {right} @")), Ok(json!(true)), "{right}");
            assert_eq!(w.tg(peer, "get T3"), Err(Error::Denied), "{right}");
            assert!(!w.h.has(peer, leaf, &right), "{right}");
            assert!(!w.h.has(sup, leaf, &format!("@{right}")), "{right}");
            assert!(w.h.has(root, leaf, &authority), "{right}");
        }
    }
}

fn checkpoint_copy(w: &World, path: &str) -> Harness {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};
    let source = w.h.kernel();
    let saved = (
        export_kernel(source).unwrap(),
        w.h.checkpoint_export().unwrap(),
        w.h.checkpoint_permissions(),
    );
    let bytes = serde_json::to_vec(&saved).unwrap();
    let (kernel_cp, harness_cp, permissions) = serde_json::from_slice(&bytes).unwrap();
    let mut fresh = kernel();
    restore_kernel(&mut fresh, &kernel_cp).unwrap_or_else(|e| panic!("{path}: {e:?}"));
    let mut restored = Harness::new(fresh);
    restored.checkpoint_restore(&harness_cp, &permissions).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert_eq!(serde_json::to_value(restored.checkpoint_export().unwrap().configs).unwrap(),
        serde_json::to_value(harness_cp.configs).unwrap(), "{path}: configuration history");
    restored
}

fn verify_edited_checkpoint(w: &World, path: &str) {
    let restored = checkpoint_copy(w, path);
    let source = w.h.kernel();
    let after = restored.kernel();
    assert_eq!(after.config(w.leaf).unwrap().to_value(), source.config(w.leaf).unwrap().to_value(), "{path}");
    assert_eq!(after.state(w.leaf).unwrap().version(), source.state(w.leaf).unwrap().version(), "{path}");
    assert_eq!(after.state(w.leaf).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "{path}");
    let right = format!("write:{}", path.replace("[*]", "[0]"));
    assert!(restored.has(w.root, w.leaf, &right), "{path}: field grant not restored");
}

#[test]
fn every_hot_field_is_editable_through_tg_and_reaches_the_registered_instance() {
    use hyperreactor_kernel::contract::{
        delta::apply_delta,
        field::{ChangeClass, FIELDS},
    };
    let mut failures = Vec::new();
    for field in FIELDS.iter().filter(|field| field.change == ChangeClass::Hot) {
        let path = field.path;
        let mut seed = instance("leaf", "leaf").to_value();
        if path.starts_with("source.condition.") {
            seed["source"] = json!({"kind":"condition","condition":{"ref":"ready"}});
        } else if path.starts_with("source.signal.") || path == "source.call_only" {
            seed["source"] = json!({"kind":"signal","signal":{"name":"*"}});
        } else if path.starts_with("source.frame_change.") {
            seed["source"] = json!({"kind":"frame_change","frame_change":{"feed":1}});
            seed["capture"]["feeds"] = json!([{"id":1,"window":{"latest":{}}},{"id":2,"window":{"latest":{}}}]);
        } else if path == "source.at_ms" {
            seed["source"] = json!({"kind":"once","at_ms":500});
        } else if matches!(path, "source.first_ms" | "source.period_ms" | "source.jitter_ms" | "schedule.max_catch_up") {
            seed["source"] = json!({"kind":"periodic","period_ms":500});
            seed["limits"]["budget"]["rpm_class"] = json!("reserved");
            if path == "schedule.max_catch_up" {
                seed["schedule"] = json!({"missed":"catch_up","max_catch_up":2});
            }
        }
        let value = match path {
            "identity.group" | "source.condition.ref" | "source.signal.name" | "source.external.channel"
                | "inference.provider" | "inference.model" | "input.blocks[*].text" => json!("updated"),
            "identity.labels" | "output.macros" => json!(["updated"]),
            "source.at_ms" | "source.first_ms" | "source.period_ms" => json!(800),
            "source.jitter_ms" | "source.condition.cooldown_ms" => json!(10),
            "source.condition.edge" => json!("falling"),
            "source.frame_change.feed" => json!(2),
            "source.frame_change.settle_ms" | "source.frame_change.cooldown_ms" => json!(70),
            "source.frame_change.max_wait_ms" => json!(900),
            "source.frame_change.noise_filter" => json!("strict"),
            "source.call_only" | "view.enabled" => json!(true),
            "schedule.priority" | "schedule.max_inflight" | "schedule.max_catch_up" => json!(3),
            "schedule.missed" => json!("coalesce"),
            "limits.max_fires" => json!(17),
            "limits.expires_at_us" => json!(1_000_000),
            "inference.effort" => json!("low"),
            "inference.max_output" => json!(128),
            "inference.target_ttfa_ms" => json!(75),
            "inference.tool_search" => json!("on"),
            "context.anchor" => json!("T3"),
            "context.follow" | "input.blocks[*].enabled" | "output.free_text" | "lifecycle.enabled" => json!(false),
            "context.rewind_after" | "context.rewind_gate.tokens" | "context.rewind_gate.bytes"
                | "context.rewind_gate.turns" | "view.max_ttl_turns" | "view.max_pure_rounds" => json!(4),
            "view.modes" => json!(["wide"]),
            "view.max_fps" => json!(15.0),
            "view.max_window_ms" | "view.max_ttl_ms" => json!(1000),
            "output.actions" => json!(["click"]),
            "output.lifecycle" => json!(["renew"]),
            "output.max_actions" => json!(10),
            "lifecycle.renew_mode" => json!("auto"),
            _ => panic!("add a hot edit case for {path}"),
        };
        let patch = path.rsplit('.').fold(value, |child, key| {
            if let Some(list) = key.strip_suffix("[*]") {
                json!({(list):[child]})
            } else {
                json!({(key):child})
            }
        });
        let initial = TriggerConfig::from_value(&seed).unwrap_or_else(|e| panic!("{path}: {e:?}"));
        let mut w = World::with_leaf(initial);
        let (root, leaf) = (w.root, w.leaf);
        let initial = w.h.kernel().config(leaf).unwrap();
        let (expected, _) = apply_delta(initial, &patch).unwrap_or_else(|e| panic!("{path}: {e:?}"));
        let command = format!("set T3 {patch}");
        let right = format!("write:{}", path.replace("[*]", "[0]"));
        assert_eq!(w.tg(root, &command), Err(Error::Denied), "{path}");
        w.h.allow(root, leaf, &right).unwrap();
        match w.tg(root, &command) {
            Ok(_) => {
                let current = w.h.kernel().config(leaf).unwrap();
                verify_edited_checkpoint(&w, path);
                if current.to_value() != expected.to_value() {
                    failures.push(format!("{path}: registered config differs"));
                }
            }
            Err(error) => failures.push(format!("{path}: {error:?}")),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn every_drain_field_is_editable_through_tg_when_the_instance_is_idle() {
    use hyperreactor_kernel::contract::{
        delta::apply_delta,
        field::{self, ChangeClass, FieldPath, FIELDS},
        manage::named_leaves,
    };
    // The protocol is bound to the immutable prefix and recipe; the old sweep
    // wrongly expected a set to switch it. It is no longer a drain field, so
    // the registry-driven loop below does not try it. The refusal and the
    // unchanged config/recipe/menu are covered end to end by protocol_rebind.
    let protocol = field::lookup(&FieldPath::parse("inference.protocol").expect("canonical path"))
        .expect("inference.protocol is registered");
    assert_eq!(protocol.change, ChangeClass::Immutable);
    assert!(!protocol.change.editable_in_delta());
    assert!(!protocol.verbs.write);
    let mut failures = Vec::new();
    for field in FIELDS.iter().filter(|field| field.change == ChangeClass::Drain) {
        let path = field.path;
        let mut seed = instance("leaf", "leaf").to_value();
        if path.starts_with("target.macro.") {
            seed["target"] = json!({"kind":"macro","macro":{"id":11}});
        } else if path.starts_with("target.") && path != "target.kind" {
            seed["target"] = json!({"kind":"program","program":{"id":17,"function":"predict"}});
        } else if path.starts_with("capture.feeds") || path.starts_with("input.blocks") {
            let window = match path {
                "capture.feeds[*].window.at_ms" => json!({"at_ms":-100}),
                "capture.feeds[*].window.range_ms" => json!({"range_ms":[-200,0],"fps":10.0}),
                "capture.feeds[*].window.preroll_ms" | "capture.feeds[*].window.fps" =>
                    json!({"preroll_ms":500,"fps":10.0}),
                _ => json!({"latest":{}}),
            };
            seed["capture"]["feeds"] = json!([
                {"id":1,"window":window,"roi":{"x":1,"y":1,"w":40,"h":40}},
                {"id":2,"window":{"latest":{}}}
            ]);
            if path.starts_with("input.blocks") {
                seed["input"]["blocks"] = json!([{"kind":"image","source":"feed:1"}]);
            }
        } else if path.starts_with("validity.guards") {
            seed["validity"]["guards"] = json!([{"kind":"builtin","entry":"click","params":{"target_visible":true}}]);
        } else if path == "limits.budget.burst_ttl_ms" {
            seed["limits"]["budget"]["burst"] = json!(5);
        }
        let value = match path {
            "source.kind" | "limits.budget.rpm_class" => json!("periodic"),
            "limits.budget.burst" => json!(3),
            "limits.budget.burst_ttl_ms" => json!(200),
            "target.kind" => json!("program"),
            "target.program.id" => json!(18),
            "target.program.function" => json!("reset"),
            "target.program.version" | "target.macro.version" => json!(1),
            "target.macro.id" => json!(12),
            "target.policy" => json!("latest"),
            "target.exclusive_instance" | "validity.skip_after_newer_success" => json!(true),
            "context.edit" => json!([{"Keep":1}]),
            "input.blocks[*].kind" => json!("video"),
            "input.blocks[*].source" => json!("feed:2"),
            "input.blocks[*].params" => json!({"label":"near"}),
            "input.blocks[*].preroll_ms" | "input.blocks[*].max_age_ms" | "validity.max_age_ms" => json!(200),
            "input.blocks[*].sample_at" => json!("event"),
            "input.tools.core" => json!(false),
            "input.tools.tail" => json!(["click"]),
            "capture.feeds[*].id" | "capture.feeds[*].window.latest.count" => json!(3),
            "capture.feeds[*].roi.x" | "capture.feeds[*].roi.y" => json!(2),
            "capture.feeds[*].roi.w" | "capture.feeds[*].roi.h" => json!(25),
            "capture.feeds[*].scale" => json!("css"),
            "capture.feeds[*].window.latest.max_age_ms" | "capture.feeds[*].window.preroll_ms" => json!(300),
            "capture.feeds[*].window.at_ms" => json!(-250),
            "capture.feeds[*].window.range_ms" => json!([-500,0]),
            "capture.feeds[*].window.fps" => json!(20.0),
            "capture.feeds[*].formats" => json!(["raw","grid"]),
            "capture.feeds[*].quality" => json!(75),
            "capture.feeds[*].detail" => json!("low"),
            "capture.feeds[*].max_frames" | "capture.budget.max_images" => json!(8),
            "capture.feeds[*].max_bytes" | "capture.budget.max_bytes" => json!(1048576),
            "capture.budget.max_tokens" => json!(2048),
            "validity.guards[*].kind" => json!("program"),
            "validity.guards[*].entry" => json!("move"),
            "validity.guards[*].params" => json!({"foreground_window":"unchanged"}),
            _ => panic!("add a drain edit case for {path}"),
        };
        let patch = match path {
            "source.kind" | "limits.budget.rpm_class" => json!({
                "source":{"kind":"periodic","period_ms":500,"external":null},
                "limits":{"budget":{"rpm_class":"reserved"}}
            }),
            "target.kind" => json!({"target":{"kind":"program","program":{"id":17,"function":"predict"}}}),
            "validity.guards[*].kind" => json!({"validity":{"guards":[{"kind":"program","params":{"program":"P17.predict"}}]}}),
            _ => path.rsplit('.').fold(value, |child, key| {
                if let Some(list) = key.strip_suffix("[*]") {
                    json!({(list):[child]})
                } else {
                    json!({(key):child})
                }
            }),
        };
        let initial = TriggerConfig::from_value(&seed).unwrap_or_else(|e| panic!("{path}: {e:?}"));
        let mut w = World::with_leaf(initial);
        let (root, leaf) = (w.root, w.leaf);
        let initial = w.h.kernel().config(leaf).unwrap();
        let (expected, changes) = match apply_delta(initial, &patch) {
            Ok(pair) => pair,
            Err(e) => { failures.push(format!("{path}: delta {e:?}")); continue; }
        };
        let concrete = path.replace("[*]", "[0]");
        assert!(changes.iter().any(|change| change.path.to_string() == concrete), "{path}");
        let named = named_leaves(initial, &patch).unwrap();
        let command = format!("set T3 {patch}");
        for key in named {
            if key.to_string() != concrete {
                w.h.allow(root, leaf, &format!("write:{key}")).unwrap();
            }
        }
        assert_eq!(w.tg(root, &command), Err(Error::Denied), "{path}");
        w.h.allow(root, leaf, &format!("write:{concrete}")).unwrap();
        match w.tg(root, &command) {
            Ok(_) => {
                let current = w.h.kernel().config(leaf).unwrap();
                verify_edited_checkpoint(&w, path);
                if current.to_value() != expected.to_value() {
                    failures.push(format!("{path}: registered config differs"));
                }
            }
            Err(error) => failures.push(format!("{path}: {error:?}")),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

#[test]
fn private_management_requires_the_creator_or_system_and_an_actual_grant() {
    use hyperreactor_kernel::contract::config::Scope;
    let mut private = instance("leaf", "leaf");
    private.identity.scope = Scope::Private;
    private.identity.owner = "T2".to_owned();
    let mut w = World::with_leaf(private);
    let (root, sup, leaf, peer) = (w.root, w.sup, w.leaf, w.peer);
    for actor in [sup, peer] {
        assert!(w.h.kernel_mut().enable_management(actor, true));
    }
    let edit = r#"set T3 {"input":{"blocks":[{"text":"updated"}]}}"#;
    // Scope is an additional ceiling, never a grant.
    assert_eq!(w.tg(root, edit), Err(Error::Denied));
    assert_eq!(w.tg(sup, edit), Err(Error::Denied));
    w.full(peer, leaf);
    w.h.allow(peer, leaf, "@text").unwrap();
    assert_eq!(w.tg(peer, "get T3").unwrap()["text"], "leaf");
    for line in [
        edit, "pause T3", "resume T3", "stop T3 fire", "stop T3 all", "delete T3",
        "grant T2 T3 text", r#"reincarnate T3 {"identity":{"scope":"shared"}}"#, "extend T3 {\"limits\":{\"max_fires\":9}}",
    ] {
        assert_eq!(w.tg(peer, line), Err(Error::Denied), "{line}");
    }
    assert_eq!(w.tg(peer, "get T3").unwrap()["version"], 1);
    w.h.allow(sup, leaf, "text").unwrap();
    assert_eq!(w.tg(sup, edit), Ok(json!(true)));
    w.h.allow(root, leaf, "pause").unwrap();
    assert_eq!(w.tg(root, "pause T3"), Ok(json!(true)));
    assert_eq!(w.tg(peer, "get T3").unwrap()["text"], "updated");
}

#[test]
fn identity_fields_only_change_on_a_successful_generation_switch() {
    let mut w = World::new();
    let root = w.root;
    let patch = r#"{"identity":{"ring":"supervisor","owner":"T1","scope":"private"}}"#;
    assert!(w.tg(root, &format!("set T1 {patch}")).is_err());
    assert!(w.tg(root, r#"reincarnate T1 {"identity":{"owner":"T2"}}"#).is_err());
    assert_eq!(w.tg(root, &format!("reincarnate T1 {patch}")), Ok(json!("T1.2")));
    let new = w.h.resolve("T1.2").unwrap();
    let identity = &w.h.kernel().config(new).unwrap().identity;
    assert_eq!(identity.owner, "T1");
    assert_eq!(identity.scope, hyperreactor_kernel::contract::config::Scope::Private);
    assert_eq!(w.h.kernel().ring(new), Some(Ring::Supervisor));
    assert!(w.h.kernel().state(root).is_none());
    let restored = checkpoint_copy(&w, "identity");
    assert_eq!(restored.resolve("T1.2"), Ok(new));
    assert_eq!(restored.kernel().ring(new), Some(Ring::Supervisor));
    assert_eq!(&restored.kernel().config(new).unwrap().identity, identity);
    assert!(restored.kernel().state(root).is_none());
}

#[test]
fn group_pause_and_resume_use_visible_members_and_require_individual_grants() {
    let mut w = World::new();
    let (root, sup, peer, leaf) = (w.root, w.sup, w.peer, w.leaf);
    for (target, name) in [(sup, "T2"), (leaf, "T3"), (peer, "T4")] {
        for right in ["write:identity.group", "write:identity.labels"] {
            w.h.allow(root, target, right).unwrap();
        }
        assert_eq!(w.tg(root, &format!("set {name} {}", json!({
            "identity":{"group":"watch","labels":["vision"]}
        }))), Ok(json!(true)));
    }
    for target in [sup, leaf] {
        w.h.allow(root, target, "read:identity.group").unwrap();
    }
    w.h.allow(root, sup, "read:identity.labels").unwrap();
    w.h.allow(root, sup, "pause").unwrap();
    let list = w.tg(root, "list").unwrap();
    let row = |id: &str| list.as_array().unwrap().iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(row("T2")["group"], "watch");
    assert_eq!(row("T2")["labels"], json!(["vision"]));
    assert!(row("T3").get("labels").is_none());
    assert!(row("T4").get("group").is_none());
    let enabled = |w: &World, target| w.h.kernel().config(target).unwrap().lifecycle.enabled;
    // Seeing an unauthorized second member prevents a partial change.
    assert_eq!(w.tg(root, "pause group:watch"), Err(Error::Denied));
    assert!(enabled(&w, sup) && enabled(&w, leaf));
    w.h.allow(root, leaf, "pause").unwrap();
    assert!(w.tg(root, "pause group:watch").is_ok());
    assert!(!enabled(&w, sup) && !enabled(&w, leaf) && enabled(&w, peer));
    assert!(w.tg(root, "pause group:watch").is_ok());
    assert!(w.tg(root, r#"set T3 {"identity":{"group":"moved"}}"#).is_ok());
    assert!(w.tg(root, "resume group:watch").is_ok());
    assert!(enabled(&w, sup) && !enabled(&w, leaf));
    assert!(w.tg(root, "resume group:moved").is_ok());
    assert!(enabled(&w, leaf));
    assert!(w.tg(root, "pause group:").is_err());
    assert_eq!(w.tg(root, "pause group:invisible"), Err(Error::Denied));
    assert!(w.tg(root, "delete group:watch").is_err());
}

#[test]
fn group_receipts_report_live_member_counts_and_repeats_do_not_bump_versions() {
    let mut w = World::new();
    let (root, sup, leaf, peer) = (w.root, w.sup, w.leaf, w.peer);
    for (target, name) in [(sup, "T2"), (leaf, "T3"), (peer, "T4")] {
        w.h.allow(root, target, "write:identity.group").unwrap();
        assert_eq!(
            w.tg(
                root,
                &format!("set {name} {}", json!({"identity": {"group": "watch"}}))
            ),
            Ok(json!(true))
        );
    }
    for target in [sup, leaf] {
        w.h.allow(root, target, "read:identity.group").unwrap();
        w.h.allow(root, target, "pause").unwrap();
    }
    w.h.allow(root, sup, "stop").unwrap();
    // A revoked member still carries the group name and read grant, but the
    // group command skips terminated instances. The unreadable peer is skipped
    // by visibility, so only the live readable leaf is matched.
    assert_eq!(w.tg(root, "stop T2 fire").unwrap(), json!(true));
    assert_eq!(w.h.kernel().state(sup).unwrap().status(), Status::Revoked);
    let version = |who: &World, target| who.h.kernel().state(target).unwrap().version().get();
    let enabled = |who: &World, target| who.h.kernel().config(target).unwrap().lifecycle.enabled;
    let sup_version = version(&w, sup);
    let leaf_version = version(&w, leaf);
    let peer_version = version(&w, peer);

    assert_eq!(
        w.tg(root, "pause group:watch").unwrap(),
        json!({"ok": true, "members": 1, "changed": 1})
    );
    assert_eq!(version(&w, leaf), leaf_version + 1);
    assert!(!enabled(&w, leaf));
    assert_eq!(version(&w, sup), sup_version);
    assert!(enabled(&w, sup));
    assert_eq!(version(&w, peer), peer_version);
    assert!(enabled(&w, peer));
    // Repeating an already-applied group command reports zero changed members
    // and leaves every member's version untouched.
    assert_eq!(
        w.tg(root, "pause group:watch").unwrap(),
        json!({"ok": true, "members": 1, "changed": 0})
    );
    assert_eq!(version(&w, leaf), leaf_version + 1);
    assert_eq!(
        w.tg(root, "resume group:watch").unwrap(),
        json!({"ok": true, "members": 1, "changed": 1})
    );
    assert_eq!(version(&w, leaf), leaf_version + 2);
    assert!(enabled(&w, leaf));
    assert_eq!(
        w.tg(root, "resume group:watch").unwrap(),
        json!({"ok": true, "members": 1, "changed": 0})
    );
    assert_eq!(version(&w, leaf), leaf_version + 2);
    assert_eq!(version(&w, sup), sup_version);
    assert_eq!(version(&w, peer), peer_version);
}
