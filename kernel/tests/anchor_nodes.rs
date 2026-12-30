#![cfg(feature = "sqlite")]
//! History node anchors end to end: `new C<id>`, `new node:<id>`, `copy` and
//! `set context.anchor` resolve a node in the archive, bind the context before
//! it as the prefix of the instance, and refuse every node the caller may not
//! read without leaving a trace.
use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring, Turn,
    contract::{
        TriggerConfig,
        config::Ring as ConfigRing,
        tg::{self, Anchor, ErrorCode, Exposure, TgCommand},
    },
    harness::{AnchorEvent, AnchorRefusal, AnchorTrim, Error, Harness, schema},
    history::{Archive, Op, Principal, Scope, Verb},
    inference::Protocol,
    programs,
    entries::{Access, Entry},
    prompt::CachePoint,
    timing::Window,
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

#[path = "test_helpers/harness_fixtures.rs"]
mod harness_fixtures;

use harness_fixtures::{instance, kernel, turn_of};

const VERBS: &[&str] = &[
    "read", "write", "new", "copy", "reincarnate", "pause", "resume", "stop", "delete",
];

fn temp(tag: &str) -> PathBuf {
    // A directory of its own in the system temp area, removed when the test
    // ends: the archive is still open while the harness is dropped.
    let dir = std::env::temp_dir().join(format!(
        "hyperreact-anchor-{tag}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("a directory for the archive");
    dir
}
/// A prefix that speaks Functions and carries the `tg` tool.
fn point(items: Vec<Value>) -> Arc<CachePoint> {
    CachePoint::committed(items, vec![schema()], Protocol::Functions).expect("a committed prefix")
}
fn system(text: &str) -> Value {
    json!({"role": "system", "content": text})
}
fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}
fn assistant(text: &str) -> Value {
    json!({"role": "assistant", "content": text})
}
/// An external model child with one text block.
fn child_patch(text: &str) -> String {
    json!({
        "source": {"kind": "external", "external": {"channel": text}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
        "input": {"blocks": [{"kind": "text", "text": text}]},
    })
    .to_string()
}
fn gate_patch(text: &str, gate: Value) -> String {
    json!({
        "source": {"kind": "external", "external": {"channel": text}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
        "input": {"blocks": [{"kind": "text", "text": text}]},
        "context": {"rewind_gate": gate},
    })
    .to_string()
}
/// An external model child whose configuration records `anchor`.
fn child_patch_anchored(text: &str, anchor: &str) -> String {
    json!({
        "source": {"kind": "external", "external": {"channel": text}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
        "input": {"blocks": [{"kind": "text", "text": text}]},
        "context": {"anchor": anchor},
    })
    .to_string()
}
/// The trailing user message a round injects.
fn suffix(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "input_text", "text": text}]})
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
    assert!(
        k.export(
            id,
            "predict",
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .is_some()
    );
}
/// The request a round sends: every item of its prefix, then the suffix.
fn request(h: &Harness, t: &Turn, now: u64) -> Vec<Value> {
    h.kernel()
        .responses_request(t, now, Window::new(1).snapshot(), |_| None)
        .expect("the request is built")["input"]
        .as_array()
        .expect("an array of items")
        .clone()
}
/// One committed round of `who` on the prefix it is bound to.
fn round(w: &mut World, who: Handle, channel: &str, delta: Vec<Value>) -> Arc<CachePoint> {
    let now = w.tick();
    let k = w.h.kernel_mut();
    let t = turn_of_channel(k, who, channel, now);
    let s = k.open_stream(t, now).unwrap();
    k.close_stream(s, now).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let p = k.commit_branch(&mut t, delta).expect("the round commits");
    k.fail(t);
    p
}
fn turn_of_channel(k: &mut Kernel, who: Handle, channel: &str, now: u64) -> Turn {
    k.trigger(
        who,
        Event::ExternalChannel {
            channel: channel.to_string(),
        },
        now,
        || true,
    )
    .expect("the round starts")
}
/// The parent the archive records for a node, read through a second connection.
fn parent_of(path: &Path, id: i64) -> Option<i64> {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT parent FROM checkpoints WHERE id=?", [id], |r| r.get(0))
        .unwrap()
}
/// Every checkpoint row, read through a second connection.
fn rows(path: &Path) -> Vec<String> {
    let raw = rusqlite::Connection::open(path).unwrap();
    let mut stmt = raw
        .prepare("SELECT id,parent,edited_from,edited_into,catalog,run,trigger_id,turn_no,ring,creator,clearance,created FROM checkpoints ORDER BY id")
        .unwrap();
    let out: Vec<String> = stmt
        .query_map([], |r| {
            (0..12)
                .map(|i| r.get::<_, rusqlite::types::Value>(i).map(|v| format!("{v:?}")))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .map(|row| row.unwrap().join("|"))
        .collect();
    out
}

/// Four contract instances, one per channel, each with a bound prompt and
/// host roots on itself, and an archive attached to the harness.
struct World {
    h: Harness,
    root: Handle,
    sup: Handle,
    leaf: Handle,
    peer: Handle,
    clock: u64,
    /// The directory the archive lives in; it goes when the test ends.
    dir: PathBuf,
    path: PathBuf,
}
impl World {
    fn new(tag: &str) -> Self {
        let dir = temp(tag);
        let path = dir.join("archive.sqlite");
        let mut k = kernel();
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
                Arc::new(instance("leaf", "leaf")),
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
            assert!(k.bind_config_prompt(h, point(vec![system(tag)])));
        }
        let mut w = World {
            h: Harness::new(k),
            root,
            sup,
            leaf,
            peer,
            clock: 0,
            dir,
            path,
        };
        for who in [w.root, w.sup, w.leaf, w.peer] {
            w.full(who, who);
        }
        let db = Archive::open(&w.path).unwrap();
        assert!(w.h.set_archive(Some(db)).is_none());
        w
    }
    /// A harness without an archive: no node anchor resolves.
    fn without_archive(tag: &str) -> Self {
        let mut w = World::new(tag);
        let db = w.h.set_archive(None).expect("an archive was attached");
        drop(db);
        w
    }
    fn full(&mut self, who: Handle, target: Handle) {
        for verb in VERBS {
            self.h.allow(who, target, verb).unwrap();
            self.h.allow(who, target, &format!("@@{verb}")).unwrap();
        }
    }
    fn tick(&mut self) -> u64 {
        self.clock += 1_000_000;
        self.clock
    }
    fn archive(&mut self) -> &mut Archive {
        self.h.archive_mut().expect("an archive is attached")
    }
    /// Save a point the host committed and return its node.
    fn save(&mut self, p: &Arc<CachePoint>) -> i64 {
        self.archive().save(p).unwrap()
    }
    /// Commit one round of a child and save it; returns the new node.
    fn commit(&mut self, child: Handle, channel: &str, delta: Vec<Value>) -> i64 {
        let now = self.tick();
        let turn = turn_of(&mut self.h, child, channel, now);
        self.commit_turn(turn, now, delta)
    }
    /// Commit the round `turn` carries and save it; returns the new node.
    fn commit_turn(&mut self, turn: Turn, now: u64, delta: Vec<Value>) -> i64 {
        let k = self.h.kernel_mut();
        let s = k.open_stream(turn, now).unwrap();
        k.close_stream(s, now).unwrap();
        let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
        let p = k.commit_branch(&mut t, delta).expect("the round commits");
        k.fail(t);
        self.save(&p)
    }
}
impl Drop for World {
    fn drop(&mut self) {
        // Close the archive before the directory goes.
        let _ = self.h.set_archive(None);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The archive of the anchor tests: `a1` is a root the host saved; `a2` a
/// Ring 1 round on it; `a3` a Ring 2 round on `a2`; `a4` a second Ring 1
/// round on `a2`; `e` an edit of `a2`; `b1` another root and `b2` a Ring 0
/// round on it.
struct Chain {
    a1: i64,
    a2: i64,
    a3: i64,
    a4: i64,
    e: i64,
    b1: i64,
    b2: i64,
}
/// What `a3` and `a4` were committed on top of.
fn before_a3() -> Vec<Value> {
    vec![system("stable"), user("u0"), user("q1"), assistant("a1")]
}
fn chain(w: &mut World) -> Chain {
    let base = point(vec![system("stable"), user("u0")]);
    let a1 = w.save(&base);
    assert!(w.h.kernel_mut().retarget_prompt(w.sup, base.clone()));
    let p2 = round(
        w,
        w.sup,
        "sup",
        vec![user("q1"), assistant("a1")],
    );
    let a2 = w.save(&p2);
    assert!(w.h.kernel_mut().retarget_prompt(w.leaf, p2.clone()));
    let p3 = round(w, w.leaf, "leaf", vec![assistant("a2")]);
    let a3 = w.save(&p3);
    assert!(w.h.kernel_mut().retarget_prompt(w.sup, p2));
    let p4 = round(w, w.sup, "sup", vec![assistant("a3")]);
    let a4 = w.save(&p4);
    let e = w
        .archive()
        .edit(a2, &[Op::Keep(2), Op::Delete(1), Op::Edit(1, "summary".into())])
        .unwrap();
    let other = point(vec![json!({"role": "developer", "content": "audit"})]);
    let b1 = w.save(&other);
    assert!(w.h.kernel_mut().retarget_prompt(w.root, other));
    let p = round(w, w.root, "host", vec![assistant("ledger")]);
    let b2 = w.save(&p);
    Chain {
        a1,
        a2,
        a3,
        a4,
        e,
        b1,
        b2,
    }
}
fn grant_branch(w: &mut World, holder: &str, node: i64) {
    w.archive()
        .grant(&Principal::host(), holder, Verb::Read, Scope::Branch, node, None)
        .unwrap();
}
fn grant_node(w: &mut World, holder: &str, node: i64, fields: Option<&[&str]>) {
    w.archive()
        .grant(&Principal::host(), holder, Verb::Read, Scope::Node, node, fields)
        .unwrap();
}
fn refused(trigger: &str, anchor: String, reason: AnchorRefusal) -> AnchorEvent {
    AnchorEvent::Refused {
        trigger: Some(trigger.to_string()),
        anchor,
        reason,
    }
}
fn bound(trigger: Option<&str>, anchor: String, node: i64, prefix: Vec<i64>) -> AnchorEvent {
    AnchorEvent::Bound {
        trigger: trigger.map(str::to_string),
        anchor,
        node,
        prefix,
        trimmed: None,
    }
}

#[test]
fn an_authorized_node_binds_the_context_before_it() {
    let mut w = World::new("bound");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    let before = rows(&w.path);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    // `node:<id>` and `C<id>` name the same node.
    let first = w
        .h
        .tg(&mut t, &format!("new node:{} {}", c.a3, child_patch("first")), now)
        .unwrap();
    assert_eq!(first, json!("T5"));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(
            Some("T1"),
            format!("node:{}", c.a3),
            c.a3,
            vec![c.a1, c.a2]
        )]
    );
    let second = w
        .h
        .tg(&mut t, &format!("new C{} {}", c.a3, child_patch("second")), now)
        .unwrap();
    assert_eq!(second, json!("T6"));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(Some("T1"), format!("C{}", c.a3), c.a3, vec![c.a1, c.a2])]
    );
    // `get` shows the anchor the instance carries.
    let got = w.h.tg(&mut t, "get T5", now).unwrap();
    assert_eq!(got["anchor"], format!("node:{}", c.a3));
    assert_eq!(got["config"]["context"]["anchor"], format!("node:{}", c.a3));
    assert!(got.get("anchor_pending").is_none());
    w.h.kernel_mut().fail(t);

    // The prefix is the context before the node, item by item, and nothing of
    // the node's own delta is in it.
    let child = w.h.resolve("T5").unwrap();
    let now = w.tick();
    let turn = turn_of(&mut w.h, child, "first", now);
    let mut expected = before_a3();
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "first"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    // The round commits: the new node is a sibling of the anchor node, on a
    // lineage of its own; the anchor node and its branch are untouched.
    let k = w.h.kernel_mut();
    let s = k.open_stream(turn, now).unwrap();
    k.close_stream(s, now).unwrap();
    let mut turn = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let committed = k
        .commit_branch(&mut turn, vec![assistant("r1")])
        .expect("the round commits");
    k.fail(turn);
    let n1 = w.save(&committed);
    assert_eq!(parent_of(&w.path, n1), Some(c.a2));
    assert_eq!(w.h.archive().unwrap().chain(n1).unwrap(), vec![c.a1, c.a2, n1]);
    assert_eq!(
        w.h.archive().unwrap().chain(c.a3).unwrap(),
        vec![c.a1, c.a2, c.a3]
    );
    assert_eq!(parent_of(&w.path, c.a3), Some(c.a2));
    // A second round continues the new lineage, never the anchor's.
    assert!(w.h.kernel_mut().retarget_prompt(child, committed));
    let n2 = w.commit(child, "first", vec![assistant("r2")]);
    assert_eq!(parent_of(&w.path, n2), Some(n1));
    assert_eq!(
        w.h.archive().unwrap().chain(n2).unwrap(),
        vec![c.a1, c.a2, n1, n2]
    );
    assert_eq!(
        w.h.archive().unwrap().chain(c.a3).unwrap(),
        vec![c.a1, c.a2, c.a3]
    );
    // Every row that existed before is the same row.
    let after = rows(&w.path);
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(after.len(), before.len() + 2);

    // The other child, anchored with `C<id>`, starts from the same context.
    let other = w.h.resolve("T6").unwrap();
    let now = w.tick();
    let turn = turn_of(&mut w.h, other, "second", now);
    let mut expected = before_a3();
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "second"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
}

#[test]
fn an_edit_node_continues_from_its_own_context() {
    let mut w = World::new("edit");
    let c = chain(&mut w);
    // A grant on the node itself is enough: it has nothing before it.
    grant_node(&mut w, "T1", c.e, None);
    let before = rows(&w.path);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    let id = w
        .h
        .tg(&mut t, &format!("new node:{} {}", c.e, child_patch("after")), now)
        .unwrap();
    assert_eq!(id, json!("T5"));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(Some("T1"), format!("node:{}", c.e), c.e, vec![c.e])]
    );
    w.h.kernel_mut().fail(t);
    // The edit node has no earlier delta: its own items are the context.
    let child = w.h.resolve("T5").unwrap();
    let now = w.tick();
    let turn = turn_of(&mut w.h, child, "after", now);
    let mut expected = vec![system("stable"), user("u0"), user("summary")];
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "after"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    // The next commit is a child of the edit node: a branch of its own, and
    // neither the edit node nor the node it was edited from changes.
    let n = w.commit_turn(turn, now, vec![assistant("r1")]);
    assert_eq!(parent_of(&w.path, n), Some(c.e));
    assert_eq!(w.h.archive().unwrap().chain(n).unwrap(), vec![c.e, n]);
    assert_eq!(parent_of(&w.path, c.e), None);
    assert_eq!(
        w.h.archive().unwrap().node(c.e).unwrap().unwrap().edited_from,
        Some(c.a2)
    );
    let after = rows(&w.path);
    assert_eq!(after[..before.len()], before[..]);
}

#[test]
fn refused_anchors_leave_the_world_untouched() {
    let mut w = World::new("refused");
    let c = chain(&mut w);
    // T2 may read the other branch, whose round was committed in Ring 0.
    grant_branch(&mut w, "T2", c.b1);
    w.full(w.root, w.sup);
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.sup, "sup", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    w.h.drain_anchor_events();
    let instances = w.h.kernel().live_instances();
    let perms = w.h.tg(&mut t, "perms", now).unwrap();
    let version = w.h.tg(&mut t, "get T2", now).unwrap()["version"].clone();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    let patch = child_patch("x");
    let cases: [(String, String, AnchorRefusal); 9] = [
        // No grant at all.
        (
            format!("new node:{} {patch}", c.a3),
            format!("node:{}", c.a3),
            AnchorRefusal::Denied,
        ),
        // No grant on that branch, whatever the spelling of the anchor.
        (
            format!("new C{} {patch}", c.a4),
            format!("C{}", c.a4),
            AnchorRefusal::Denied,
        ),
        // No such node.
        (
            format!("new node:999 {patch}"),
            "node:999".to_string(),
            AnchorRefusal::NotFound,
        ),
        (
            format!("new C999 {patch}"),
            "C999".to_string(),
            AnchorRefusal::NotFound,
        ),
        (
            format!("new node:abc {patch}"),
            "node:abc".to_string(),
            AnchorRefusal::NotFound,
        ),
        // The caller may read it, but a Ring 1 Trigger does not manage Ring 0.
        (
            format!("new node:{} {patch}", c.b2),
            format!("node:{}", c.b2),
            AnchorRefusal::Ring,
        ),
        // The patch names a node the command does not.
        (
            format!(
                "new base {{\"source\":{{\"kind\":\"external\",\"external\":{{\"channel\":\"x\"}}}},\"context\":{{\"anchor\":\"node:{}\"}}}}",
                c.a3
            ),
            format!("node:{}", c.a3),
            AnchorRefusal::Denied,
        ),
        (
            format!("copy T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.a3),
            format!("node:{}", c.a3),
            AnchorRefusal::Denied,
        ),
        (
            format!("set T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.a3),
            format!("node:{}", c.a3),
            AnchorRefusal::Denied,
        ),
    ];
    for (line, anchor, reason) in cases {
        assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied), "{line}");
        // The reason is a diagnostic; the contract's events stay empty.
        assert_eq!(
            w.h.drain_anchor_events(),
            vec![refused("T2", anchor, reason)],
            "{line}"
        );
        assert!(w.h.drain_events().is_empty(), "{line}");
        assert!(w.h.kernel_mut().drain_events().is_empty(), "{line}");
        assert_eq!(w.h.kernel().live_instances(), instances, "{line}");
        assert_eq!(w.h.resolve("T5"), Err(Error::Denied), "{line}");
        assert_eq!(w.h.tg(&mut t, "perms", now).unwrap(), perms, "{line}");
        assert_eq!(
            w.h.tg(&mut t, "get T2", now).unwrap()["version"],
            version,
            "{line}"
        );
        assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest, "{line}");
        assert_eq!(rows(&w.path), before, "{line}");
    }
    assert_eq!(w.h.drain_anchor_events(), vec![]);

    // A node grant on the anchor and nothing else is still not enough: the
    // prefix would hand over nodes the caller may not read.
    grant_node(&mut w, "T2", c.a3, None);
    let line = format!("new node:{} {patch}", c.a3);
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T2", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    // Neither is a grant restricted to some fields.
    grant_node(&mut w, "T2", c.a1, Some(&["role"]));
    grant_node(&mut w, "T2", c.a2, Some(&["role"]));
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T2", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    assert!(w.h.drain_events().is_empty());
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert_eq!(rows(&w.path), before);
    // The branch grant covers the node and everything before it.
    grant_branch(&mut w, "T2", c.a1);
    assert_eq!(
        w.h.tg(&mut t, &line, now).unwrap(),
        json!("T5"),
        "a branch grant resolves the anchor"
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(
            Some("T2"),
            format!("node:{}", c.a3),
            c.a3,
            vec![c.a1, c.a2]
        )]
    );
    w.h.kernel_mut().fail(t);
}

#[test]
fn clearance_gates_a_node_and_its_prefix() {
    let mut w = World::new("clearance");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    w.archive().label(c.a2, None, Some(1)).unwrap();
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let line = format!("new node:{} {}", c.a3, child_patch("x"));
    // The prefix holds a node labelled clearance 1; the caller reaches 0.
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T1", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    assert!(w.h.drain_events().is_empty());
    assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
    // The host raises what the caller reaches.
    w.h.set_clearance(w.root, 1);
    assert_eq!(w.h.tg(&mut t, &line, now).unwrap(), json!("T5"));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(
            Some("T1"),
            format!("node:{}", c.a3),
            c.a3,
            vec![c.a1, c.a2]
        )]
    );
    w.h.kernel_mut().fail(t);
}

#[test]
fn without_an_archive_no_node_anchor_resolves() {
    let mut w = World::without_archive("no-archive");
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let line = format!("new node:1 {}", child_patch("x"));
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T1", "node:1".into(), AnchorRefusal::NoArchive)]
    );
    assert!(w.h.drain_events().is_empty());
    assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
    w.h.kernel_mut().fail(t);
}

/// Four nodes of one branch, one user item each and nothing protected.
struct Line {
    m: [i64; 4],
}
fn line(w: &mut World) -> Line {
    let m1 = point(vec![user("x1")]);
    let mut m = [w.save(&m1), 0, 0, 0];
    let mut previous = m1;
    for (index, text) in ["x2", "x3", "x4"].into_iter().enumerate() {
        assert!(w.h.kernel_mut().retarget_prompt(w.peer, previous.clone()));
        let p = round(w, w.peer, "peer", vec![user(text)]);
        m[index + 1] = w.save(&p);
        previous = p;
    }
    Line { m }
}

#[test]
fn the_budget_cuts_the_oldest_segments_and_reports_it() {
    let mut w = World::new("budget");
    let l = line(&mut w);
    grant_branch(&mut w, "T1", l.m[0]);
    let before = rows(&w.path);
    // The amounts the gates count, by hand: 30 bytes and 7 tokens an item.
    assert_eq!(user("x1").to_string().len(), 30);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let prefix = [l.m[0], l.m[1], l.m[2]];
    let kept = |ids: &[i64]| -> Vec<Value> {
        ids.iter()
            .map(|id| {
                let index = l.m.iter().position(|node| node == id).expect("a node of the line");
                user(["x1", "x2", "x3", "x4"][index])
            })
            .collect()
    };
    let cases: [(&str, Value, Vec<i64>, Option<AnchorTrim>); 7] = [
        // No gate: the prefix is bound as the archive records it.
        ("none", json!(null), prefix.to_vec(), None),
        // Enough budget: nothing is cut.
        ("enough", json!({"turns": 3}), prefix.to_vec(), None),
        (
            "turns",
            json!({"turns": 2}),
            vec![l.m[1], l.m[2]],
            Some(AnchorTrim {
                gate: "turns",
                budget: 2,
                before: 3,
                after: 2,
                cut: vec![l.m[0]],
                reason: "turns gate 2: 3 before the cut".into(),
            }),
        ),
        (
            "bytes",
            json!({"bytes": 60}),
            vec![l.m[1], l.m[2]],
            Some(AnchorTrim {
                gate: "bytes",
                budget: 60,
                before: 90,
                after: 60,
                cut: vec![l.m[0]],
                reason: "bytes gate 60: 90 before the cut".into(),
            }),
        ),
        // 61 bytes is enough for the two newest segments; 59 is not.
        (
            "bytes-plus",
            json!({"bytes": 61}),
            vec![l.m[1], l.m[2]],
            Some(AnchorTrim {
                gate: "bytes",
                budget: 61,
                before: 90,
                after: 60,
                cut: vec![l.m[0]],
                reason: "bytes gate 61: 90 before the cut".into(),
            }),
        ),
        (
            "bytes-less",
            json!({"bytes": 59}),
            vec![l.m[2]],
            Some(AnchorTrim {
                gate: "bytes",
                budget: 59,
                before: 90,
                after: 30,
                cut: vec![l.m[0], l.m[1]],
                reason: "bytes gate 59: 90 before the cut".into(),
            }),
        ),
        (
            "tokens",
            json!({"tokens": 14}),
            vec![l.m[1], l.m[2]],
            Some(AnchorTrim {
                gate: "tokens",
                budget: 14,
                before: 21,
                after: 14,
                cut: vec![l.m[0]],
                reason: "tokens gate 14: 21 before the cut".into(),
            }),
        ),
    ];
    for (tag, gate, expect_prefix, expect_trim) in cases {
        let patch = if gate.is_null() {
            child_patch(tag)
        } else {
            gate_patch(tag, gate)
        };
        let id = w
            .h
            .tg(&mut t, &format!("new node:{} {patch}", l.m[3]), now)
            .unwrap_or_else(|e| panic!("{tag}: {e:?}"));
        let anchor = format!("node:{}", l.m[3]);
        let event = AnchorEvent::Bound {
            trigger: Some("T1".into()),
            anchor,
            node: l.m[3],
            prefix: expect_prefix.clone(),
            trimmed: expect_trim.clone(),
        };
        assert_eq!(w.h.drain_anchor_events(), vec![event], "{tag}");
        let child = w.h.resolve(id.as_str().unwrap()).unwrap();
        let now = w.tick();
        let turn = turn_of(&mut w.h, child, tag, now);
        let mut expected = kept(&expect_prefix);
        expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": tag}]}));
        assert_eq!(request(&w.h, &turn, now), expected, "{tag}");
        // A cut prefix is a new root that holds the kept items: the commit
        // never hangs off the anchor's lineage, and no old row changes.
        let node = w.commit_turn(turn, now, vec![assistant("r")]);
        let chain = w.h.archive().unwrap().chain(node).unwrap();
        if expect_trim.is_some() {
            assert_eq!(chain.len(), 2, "{tag}");
            assert_eq!(parent_of(&w.path, chain[0]), None, "{tag}");
            assert_eq!(parent_of(&w.path, chain[1]), Some(chain[0]), "{tag}");
            let root_items: Vec<Value> = w
                .h
                .archive()
                .unwrap()
                .load(chain[0])
                .unwrap()
                .items()
                .cloned()
                .collect();
            assert_eq!(root_items, kept(&expect_prefix), "{tag}");
        } else {
            assert_eq!(chain, vec![l.m[0], l.m[1], l.m[2], node], "{tag}");
            assert_eq!(parent_of(&w.path, node), Some(l.m[2]), "{tag}");
        }
    }
    let after = rows(&w.path);
    assert_eq!(after[..before.len()], before[..]);
    w.h.kernel_mut().fail(t);
}

#[test]
fn a_budget_that_cannot_be_met_refuses_the_anchor() {
    let mut w = World::new("unfit");
    let peer = w.peer;
    // A root the archive protects, two rounds on it, and a tool call whose
    // result is in the next node.
    let root = point(vec![system("stable")]);
    let n1 = w.save(&root);
    assert!(w.h.kernel_mut().retarget_prompt(w.peer, root));
    let p2 = round(&mut w, peer, "peer", vec![user("q")]);
    let n2 = w.save(&p2);
    assert!(w.h.kernel_mut().retarget_prompt(w.peer, p2.clone()));
    let p3 = round(
        &mut w,
        peer,
        "peer",
        vec![json!({"type": "function_call", "call_id": "c1", "name": "demo", "arguments": "{}"})],
    );
    let n3 = w.save(&p3);
    assert!(w.h.kernel_mut().retarget_prompt(w.peer, p3.clone()));
    let p4 = round(
        &mut w,
        peer,
        "peer",
        vec![json!({"type": "function_call_output", "call_id": "c1", "output": "ok"})],
    );
    let n4 = w.save(&p4);
    assert!(w.h.kernel_mut().retarget_prompt(w.peer, p4));
    let p5 = round(&mut w, peer, "peer", vec![user("after")]);
    let n5 = w.save(&p5);
    grant_branch(&mut w, "T1", n1);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let instances = w.h.kernel().live_instances();
    let before = rows(&w.path);
    // The root is protected and stays; cutting the round after it is not
    // enough for 10 bytes. The caller is told that the budget refused it.
    let line = format!("new node:{n3} {}", gate_patch("tiny", json!({"bytes": 10})));
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Capacity));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T1", format!("node:{n3}"), AnchorRefusal::Budget)]
    );
    // A call and its result are never separated: the round between the root
    // and the call is cut, and both nodes of the pair stay.
    let line = format!("new node:{n5} {}", gate_patch("pair", json!({"turns": 3})));
    let id = w.h.tg(&mut t, &line, now).unwrap();
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![AnchorEvent::Bound {
            trigger: Some("T1".into()),
            anchor: format!("node:{n5}"),
            node: n5,
            prefix: vec![n1, n3, n4],
            trimmed: Some(AnchorTrim {
                gate: "turns",
                budget: 3,
                before: 4,
                after: 3,
                cut: vec![n2],
                reason: format!(
                    "turns gate 3: 4 before the cut; [{n1}] stays: protected items or a tool call whose partner stays"
                ),
            }),
        }]
    );
    // The cut prefix holds the pair whole and nothing of the round before it.
    let child = w.h.resolve(id.as_str().unwrap()).unwrap();
    let later = w.tick();
    let turn = turn_of(&mut w.h, child, "pair", later);
    let mut expected = vec![
        system("stable"),
        json!({"type": "function_call", "call_id": "c1", "name": "demo", "arguments": "{}"}),
        json!({"type": "function_call_output", "call_id": "c1", "output": "ok"}),
    ];
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "pair"}]}));
    assert_eq!(request(&w.h, &turn, later), expected);
    w.h.kernel_mut().fail(turn);
    // With one turn less, nothing more may go: the prefix cannot be cut to
    // two turns without separating the call from its result.
    w.h.drain_anchor_events();
    w.h.drain_events();
    let line = format!("new node:{n5} {}", gate_patch("one", json!({"turns": 2})));
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Capacity));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T1", format!("node:{n5}"), AnchorRefusal::Budget)]
    );
    assert!(w.h.drain_events().is_empty());
    assert_eq!(w.h.kernel().live_instances(), instances + 1);
    assert_eq!(w.h.resolve("T6"), Err(Error::Denied));
    assert_eq!(rows(&w.path), before);
    w.h.kernel_mut().fail(t);
}

fn pending_node_prefix(w: &mut World, select: impl FnOnce(&Chain) -> i64) -> (Turn, String) {
    let c = chain(w);
    grant_branch(w, "T1", c.a1);
    w.full(w.root, w.sup);
    let now = w.tick();
    let inflight = turn_of(&mut w.h, w.sup, "sup", now);
    let anchor = format!("node:{}", select(&c));
    let mut editor = turn_of(&mut w.h, w.root, "host", now);
    let patch = json!({"context":{"anchor":anchor}});
    assert_eq!(w.h.tg(&mut editor, &format!("set T2 {patch}"), now), Ok(json!(true)));
    assert_eq!(w.h.tg(&mut editor, "get T2", now).unwrap()["anchor_pending"], anchor);
    w.h.kernel_mut().fail(editor);
    (inflight, anchor)
}

#[test]
fn cancelled_node_prefix_cannot_reappear_when_the_host_reuses_the_anchor_text() {
    check_dropped_node_prefix(false);
}

#[test]
fn a_superseded_node_prefix_cannot_survive_an_intervening_drain() {
    check_dropped_node_prefix(true);
}

fn check_dropped_node_prefix(park_another: bool) {
    use hyperreactor_kernel::contract::ConfigVersion;
    let mut w = World::new("cancel-node");
    let (inflight, anchor) = pending_node_prefix(&mut w, |c| c.e);
    let now = w.tick();
    let before = request(&w.h, &inflight, now);
    let effective = w.h.kernel().config(w.sup).unwrap().clone();
    let mut replacement = (*effective).clone();
    if park_another {
        replacement.validity.max_age_ms = Some(500);
    }
    w.h.kernel_mut()
        .replace_config(w.sup, Arc::new(replacement), ConfigVersion::new(3).unwrap(), now)
        .unwrap();
    // A trusted configuration edit does not resolve an archive node.
    // Reusing the text cannot consume the cancelled command's binding.
    let mut next = (*effective).clone();
    next.context.anchor = anchor;
    let now = w.tick();
    w.h.kernel_mut().replace_config(w.sup, Arc::new(next), ConfigVersion::new(4).unwrap(), now).unwrap();
    w.h.kernel_mut().fail(inflight);
    let turn = turn_of(&mut w.h, w.sup, "sup", now);
    assert_eq!(request(&w.h, &turn, now), before);
    w.h.kernel_mut().fail(turn);
}

#[test]
fn a_host_edit_cannot_reuse_a_parked_node_prefix_under_a_different_gate() {
    use hyperreactor_kernel::{contract::ConfigVersion, triggers::ReplaceError};
    let mut w = World::new("node-gate");
    let (inflight, anchor) = pending_node_prefix(&mut w, |c| c.e);
    let now = w.tick();
    let mut next = (**w.h.kernel().config(w.sup).unwrap()).clone();
    next.context.anchor = anchor;
    next.context.rewind_gate.bytes = Some(1);
    let revision = ConfigVersion::new(3).unwrap();
    let result = w.h.kernel_mut().replace_config(w.sup, Arc::new(next), revision, now);
    assert!(matches!(result, Err(ReplaceError::Budget(_))), "{result:?}");
    // The refused update consumes neither the version nor the parked prefix.
    w.h.kernel_mut().fail(inflight);
    let now = w.tick();
    assert_eq!(w.h.kernel().state(w.sup).unwrap().version().get(), 2);
    let turn = turn_of(&mut w.h, w.sup, "sup", now);
    let items = request(&w.h, &turn, now);
    assert_eq!(&items[..3], &[system("stable"), user("u0"), user("summary")]);
    w.h.kernel_mut().fail(turn);
}

#[test]
fn a_host_edit_preserving_a_parked_node_prefix_still_waits_for_the_active_round() {
    use hyperreactor_kernel::contract::{ConfigVersion, Status};
    let mut w = World::new("extend-node");
    let (inflight, anchor) = pending_node_prefix(&mut w, |c| c.e);
    let now = w.tick();
    let mut next = (**w.h.kernel().config(w.sup).unwrap()).clone();
    next.context.anchor = anchor.clone();
    next.schedule.priority = 7;
    w.h.kernel_mut().replace_config(w.sup, Arc::new(next), ConfigVersion::new(3).unwrap(), now).unwrap();
    assert_eq!(w.h.kernel().state(w.sup).unwrap().status(), Status::Draining);
    assert_eq!(w.h.kernel().config(w.sup).unwrap().context.anchor, "base");
    w.h.kernel_mut().fail(inflight);
    let now = w.tick();
    let installed = w.h.kernel().config(w.sup).unwrap();
    assert_eq!(installed.context.anchor, anchor);
    assert_eq!(installed.schedule.priority, 7);
    let turn = turn_of(&mut w.h, w.sup, "sup", now);
    let items = request(&w.h, &turn, now);
    assert_eq!(&items[..3], &[system("stable"), user("u0"), user("summary")]);
    w.h.kernel_mut().fail(turn);
}

#[test]
fn a_manager_can_rebind_the_parked_node_prefix_with_a_new_rewind_gate() {
    let mut w = World::new("node-rebind");
    let (inflight, anchor) = pending_node_prefix(&mut w, |c| c.a3);
    let now = w.tick();
    let old = request(&w.h, &inflight, now);
    let mut editor = turn_of(&mut w.h, w.root, "host", now);
    w.h.drain_anchor_events();
    let set_gate = |gate: Value| format!("set T2 {}", json!({"v":2,"context":{"rewind_gate":gate}}));
    let too_small = set_gate(json!({"bytes":1}));
    assert_eq!(w.h.tg(&mut editor, &too_small, now), Err(Error::Capacity));
    assert_eq!(w.h.drain_anchor_events(), vec![refused("T1", anchor.clone(), AnchorRefusal::Budget)]);
    let trimmed = set_gate(json!({"turns":1}));
    assert_eq!(w.h.tg(&mut editor, &trimmed, now), Ok(json!(true)));
    assert!(matches!(
        w.h.drain_anchor_events().as_slice(),
        [AnchorEvent::Bound { trimmed: Some(AnchorTrim { before: 2, after: 1, .. }), .. }]
    ));
    assert_eq!(request(&w.h, &inflight, now), old);
    w.h.kernel_mut().fail(editor);
    w.h.kernel_mut().fail(inflight);
    let now = w.tick();
    assert_eq!(w.h.kernel().state(w.sup).unwrap().version().get(), 3);
    assert_eq!(w.h.kernel().config(w.sup).unwrap().context.anchor, anchor);
    let turn = turn_of(&mut w.h, w.sup, "sup", now);
    let items = request(&w.h, &turn, now);
    assert_eq!(&items[..2], &[system("stable"), user("u0")]);
    assert_eq!(items.len(), 3, "two prefix items and the live suffix");
    w.h.kernel_mut().fail(turn);
}

#[test]
fn set_context_anchor_takes_effect_after_the_rounds_in_flight_drain() {
    let mut w = World::new("drain");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    w.full(w.root, w.sup);
    let before = rows(&w.path);
    // T2 has a round in flight on its own prefix.
    let now = w.tick();
    let inflight = turn_of(&mut w.h, w.sup, "sup", now);
    let old = request(&w.h, &inflight, now);
    assert_eq!(&old[..4], &before_a3()[..]);
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("set T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.e),
            now
        ),
        Ok(json!(true))
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(Some("T1"), format!("node:{}", c.e), c.e, vec![c.e])]
    );
    // The round in flight keeps the prefix it was emitted with.
    assert_eq!(request(&w.h, &inflight, now), old);
    // The anchor in effect is still the old one; the new one waits.
    let got = w.h.tg(&mut t, "get T2", now).unwrap();
    assert_eq!(got["anchor"], "base");
    assert_eq!(got["anchor_pending"], format!("node:{}", c.e));
    // No new round starts while the replacement is parked.
    assert!(
        w.h.kernel_mut()
            .trigger(
                w.sup,
                Event::ExternalChannel {
                    channel: "sup".into()
                },
                now,
                || true
            )
            .is_none()
    );
    w.h.kernel_mut().fail(t);
    // The round drains: the new prefix takes effect.
    w.h.kernel_mut().fail(inflight);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    let got = w.h.tg(&mut t, "get T2", now).unwrap();
    assert_eq!(got["anchor"], format!("node:{}", c.e));
    assert_eq!(got["config"]["context"]["anchor"], format!("node:{}", c.e));
    assert!(got.get("anchor_pending").is_none());
    w.h.kernel_mut().fail(t);
    let now = w.tick();
    let turn = turn_of(&mut w.h, w.sup, "sup", now);
    let mut expected = vec![system("stable"), user("u0"), user("summary")];
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "sup"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    // The round of T2 commits as a child of the edit node it was anchored to.
    let node = w.commit_turn(turn, now, vec![assistant("r")]);
    assert_eq!(parent_of(&w.path, node), Some(c.e));
    assert_eq!(w.h.archive().unwrap().chain(node).unwrap(), vec![c.e, node]);
    // With no round in flight the next anchor takes effect at once.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("set T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.a3),
            now
        ),
        Ok(json!(true))
    );
    w.h.kernel_mut().fail(t);
    let now = w.tick();
    let turn = turn_of(&mut w.h, w.sup, "sup", now);
    let mut expected = before_a3();
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "sup"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    // A sibling of the anchor node, on a lineage of its own.
    let node = w.commit_turn(turn, now, vec![assistant("r")]);
    assert_eq!(parent_of(&w.path, node), Some(c.a2));
    assert_eq!(
        w.h.archive().unwrap().chain(node).unwrap(),
        vec![c.a1, c.a2, node]
    );
    // A refused `set` changes nothing: no version, no event, no row.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    w.h.drain_events();
    w.h.drain_anchor_events();
    let version = w.h.tg(&mut t, "get T2", now).unwrap()["version"].clone();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let snapshot = rows(&w.path);
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("set T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.b2),
            now
        ),
        Err(Error::Denied)
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T1", format!("node:{}", c.b2), AnchorRefusal::Denied)]
    );
    assert!(w.h.drain_events().is_empty());
    assert!(w.h.kernel_mut().drain_events().is_empty());
    assert_eq!(
        w.h.tg(&mut t, "get T2", now).unwrap()["version"],
        version
    );
    assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest);
    assert_eq!(rows(&w.path), snapshot);
    w.h.kernel_mut().fail(t);
    let after = rows(&w.path);
    assert_eq!(after[..before.len()], before[..]);
}

#[test]
fn copy_takes_the_prefix_of_a_node_anchor() {
    let mut w = World::new("copy");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    w.full(w.root, w.sup);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    // Without a node anchor a copy inherits the prefix its source is bound to.
    let plain = w.h.tg(&mut t, "copy T2", now).unwrap();
    assert_eq!(plain, json!("T5"));
    assert!(w.h.drain_anchor_events().is_empty());
    // With one, the prefix is the context before that node.
    let anchored = w
        .h
        .tg(
            &mut t,
            &format!("copy T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.e),
            now,
        )
        .unwrap();
    assert_eq!(anchored, json!("T6"));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(Some("T1"), format!("node:{}", c.e), c.e, vec![c.e])]
    );
    w.h.kernel_mut().fail(t);
    let now = w.tick();
    let plain_child = w.h.resolve("T5").unwrap();
    let turn = turn_of(&mut w.h, plain_child, "sup", now);
    // T2 is bound to the node it committed on the host root.
    let mut expected = before_a3();
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "sup"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
    let now = w.tick();
    let anchored_child = w.h.resolve("T6").unwrap();
    let turn = turn_of(&mut w.h, anchored_child, "sup", now);
    let mut expected = vec![system("stable"), user("u0"), user("summary")];
    expected.push(json!({"role": "user", "content": [{"type": "input_text", "text": "sup"}]}));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
}

#[test]
fn base_self_and_trigger_anchors_still_bind_what_they_bound() {
    let mut w = World::new("existing");
    w.full(w.root, w.sup);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    let patch = |tag: &str| {
        json!({
            "source": {"kind": "external", "external": {"channel": tag}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
            "input": {"blocks": [{"kind": "text", "text": tag}]},
            "context": {"anchor": "self"},
        })
        .to_string()
    };
    // The patch rewrites the anchor of every child; the command still decides.
    let a = w.h.tg(&mut t, &format!("new T2 {}", patch("a")), now).unwrap();
    let b = w.h.tg(&mut t, &format!("new base {}", patch("b")), now).unwrap();
    let staged = w.h.tg(&mut t, &format!("new self {}", patch("c")), now).unwrap();
    assert_eq!((a, b, staged), (json!("T5"), json!("T6"), json!("T7")));
    assert!(w.h.drain_anchor_events().is_empty());
    let (t5, t6, t7) = (
        w.h.resolve("T5").unwrap(),
        w.h.resolve("T6").unwrap(),
        w.h.resolve("T7").unwrap(),
    );
    // The staged child waits for the commit of the round that created it.
    assert!(w.h.kernel().state(t7).is_some());
    assert!(
        w.h.kernel_mut()
            .trigger(
                t7,
                Event::ExternalChannel {
                    channel: "c".into()
                },
                now,
                || true
            )
            .is_none()
    );
    let k = w.h.kernel_mut();
    let s = k.open_stream(t, now).unwrap();
    k.close_stream(s, now).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    assert!(
        k.commit_branch(&mut t, vec![assistant("committed")])
            .is_some()
    );
    k.fail(t);
    for (child, tag, first) in [(t5, "a", "sup"), (t6, "b", "root"), (t7, "c", "root")] {
        let turn = turn_of(&mut w.h, child, tag, now);
        let input = request(&w.h, &turn, now);
        assert_eq!(input[0], system(first), "{tag}");
        if child == t7 {
            assert_eq!(input[1], assistant("committed"), "{tag}");
        }
        w.h.kernel_mut().fail(turn);
    }
}

#[test]
fn the_host_root_is_not_restricted() {
    let mut w = World::new("host");
    let c = chain(&mut w);
    let config = TriggerConfig::default();
    // No grant, no Ring: the host may start a round from any existing node.
    let prefix = w
        .h
        .host_prefix(&Anchor::Node(c.a3.to_string()), &config)
        .unwrap();
    assert_eq!(prefix.items().cloned().collect::<Vec<_>>(), before_a3());
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(None, format!("node:{}", c.a3), c.a3, vec![c.a1, c.a2])]
    );
    assert!(matches!(
        w.h.host_prefix(&Anchor::Checkpoint(9999), &config),
        Err(Error::Denied)
    ));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![AnchorEvent::Refused {
            trigger: None,
            anchor: "C9999".into(),
            reason: AnchorRefusal::NotFound
        }]
    );
    // A checkpoint number that fits no node id is not an anchor at all.
    assert!(matches!(
        w.h.host_prefix(&Anchor::Checkpoint(9223372036854775808), &config),
        Err(Error::Invalid)
    ));
    assert!(w.h.drain_anchor_events().is_empty());
}

#[test]
fn the_grammar_takes_a_node_anchor_only_through_the_node_entry() {
    let full = Exposure::complete(ConfigRing::System);
    let line = "new node:7 {\"limits\":{\"max_fires\":1}}";
    // `parse` itself keeps refusing the anchor.
    assert_eq!(
        tg::parse(line, full).unwrap_err().code(),
        ErrorCode::Syntax
    );
    assert_eq!(
        tg::parse_node_new(line, full).unwrap(),
        TgCommand::New {
            anchor: Anchor::Node("7".into()),
            patch: json!({"limits": {"max_fires": 1}}),
        }
    );
    // The Ring gate and the shape of the line are the ones of `parse`.
    assert_eq!(
        tg::parse_node_new(line, Exposure::for_ring(ConfigRing::Supervisor))
            .unwrap_err()
            .code(),
        ErrorCode::Ring
    );
    assert_eq!(
        tg::parse_node_new(line, Exposure::for_ring(ConfigRing::Reactor))
            .unwrap_err()
            .code(),
        ErrorCode::Ring
    );
    assert!(tg::parse_node_new("new node:7", full).is_err());
    assert!(tg::parse_node_new("new node:7 {} extra", full).is_err());
    assert!(tg::parse_node_new(&format!("new node:7 {{\"a\":\"{}\"}}", "x".repeat(9000)), full).is_err());
    // Every other line comes back as `parse` returns it.
    for other in [
        "new base {\"limits\":{\"max_fires\":1}}",
        "new C7 {\"limits\":{\"max_fires\":1}}",
        "new T2 {\"limits\":{\"max_fires\":1}}",
        "set T2 {\"context\":{\"anchor\":\"node:7\"}}",
        "list",
        "new node: {}",
    ] {
        assert_eq!(tg::parse_node_new(other, full), tg::parse(other, full), "{other}");
    }
}

#[test]
fn a_padded_checkpoint_number_binds_and_an_impossible_one_is_refused() {
    let mut w = World::new("padded");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    grant_branch(&mut w, "T1", c.b1);
    w.full(w.root, w.peer);
    w.full(w.root, w.leaf);
    w.full(w.root, w.sup);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    // `C003` names node 3.
    let padded = format!("C{:03}", c.a3);
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("set T4 {{\"context\":{{\"anchor\":\"{padded}\"}}}}"),
            now
        ),
        Ok(json!(true))
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(
            Some("T1"),
            padded.clone(),
            c.a3,
            vec![c.a1, c.a2]
        )]
    );
    assert_eq!(w.h.tg(&mut t, "get T4", now).unwrap()["anchor"], padded);
    // The next round of T4 starts from the context before node 3.
    let turn = turn_of(&mut w.h, w.peer, "peer", now);
    let mut expected = before_a3();
    expected.push(suffix("peer"));
    assert_eq!(request(&w.h, &turn, now), expected);
    let node = w.commit_turn(turn, now, vec![assistant("r")]);
    assert_eq!(parent_of(&w.path, node), Some(c.a2));
    // `node:007` likewise names node 7.
    assert_eq!(
        w.h.tg(&mut t, "set T4 {\"context\":{\"anchor\":\"node:007\"}}", now),
        Ok(json!(true))
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(Some("T1"), "node:007".into(), c.b2, vec![c.b1])]
    );
    let turn = turn_of(&mut w.h, w.peer, "peer", now);
    let mut expected = vec![json!({"role": "developer", "content": "audit"})];
    expected.push(suffix("peer"));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
    // In flight: the padded spelling drains into effect like any other.
    let inflight = turn_of(&mut w.h, w.leaf, "leaf", now);
    let old = request(&w.h, &inflight, now);
    let padded_edit = format!("C{:03}", c.e);
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("set T3 {{\"context\":{{\"anchor\":\"{padded_edit}\"}}}}"),
            now
        ),
        Ok(json!(true))
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(Some("T1"), padded_edit.clone(), c.e, vec![c.e])]
    );
    w.h.kernel_mut().fail(t);
    assert_eq!(request(&w.h, &inflight, now), old);
    w.h.kernel_mut().fail(inflight);
    let now = w.tick();
    let turn = turn_of(&mut w.h, w.leaf, "leaf", now);
    let mut expected = vec![system("stable"), user("u0"), user("summary")];
    expected.push(suffix("leaf"));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
    // A checkpoint number no archive can hold is refused, and nothing changes.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    w.h.drain_events();
    let version = w.h.tg(&mut t, "get T4", now).unwrap()["version"].clone();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let snapshot = rows(&w.path);
    let line = "set T4 {\"context\":{\"anchor\":\"C99999999999999999999\"}}";
    assert_eq!(w.h.tg(&mut t, line, now), Err(Error::Invalid));
    assert!(w.h.drain_anchor_events().is_empty());
    assert!(w.h.drain_events().is_empty());
    assert!(w.h.kernel_mut().drain_events().is_empty());
    let got = w.h.tg(&mut t, "get T4", now).unwrap();
    assert_eq!(got["version"], version);
    assert_eq!(got["anchor"], "node:007");
    assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest);
    assert_eq!(rows(&w.path), snapshot);
    // 2^63 fits no node id either: every command says `invalid`, and leaves
    // the world as it was.
    let instances = w.h.kernel().live_instances();
    let huge = "C9223372036854775808";
    for line in [
        format!("set T4 {{\"context\":{{\"anchor\":\"{huge}\"}}}}"),
        format!("new {huge} {}", child_patch("x")),
        // The patch writes a valid anchor into the configuration; the anchor
        // of the command is still spelled in the line.
        format!(
            "new {huge} {{\"source\":{{\"kind\":\"external\",\"external\":{{\"channel\":\"x\"}}}},\"context\":{{\"anchor\":\"node:{}\"}}}}",
            c.a3
        ),
        format!("copy T2 {{\"context\":{{\"anchor\":\"{huge}\"}}}}"),
        format!("reincarnate T2 {{\"context\":{{\"anchor\":\"{huge}\"}}}}"),
    ] {
        assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Invalid), "{line}");
        assert!(w.h.drain_anchor_events().is_empty(), "{line}");
        assert!(w.h.drain_events().is_empty(), "{line}");
        assert!(w.h.kernel_mut().drain_events().is_empty(), "{line}");
        assert_eq!(w.h.kernel().live_instances(), instances, "{line}");
        assert!(w.h.resolve("T2").is_ok(), "{line}");
        assert_eq!(w.h.resolve("T2.2"), Err(Error::Denied), "{line}");
        let got = w.h.tg(&mut t, "get T4", now).unwrap();
        assert_eq!(got["version"], version, "{line}");
        assert_eq!(got["anchor"], "node:007", "{line}");
        assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest, "{line}");
        assert_eq!(rows(&w.path), snapshot, "{line}");
    }
    w.h.kernel_mut().fail(t);
}

#[test]
fn a_node_derived_prefix_changes_hands_only_to_an_authorized_creator() {
    let mut w = World::new("inherited");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    // T1 anchors two children at node a3. One records another anchor in its
    // configuration: the prefix is node-derived whatever the text says. A
    // Supervisor child may manage itself.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    let src_patch = json!({
        "source": {"kind": "external", "external": {"channel": "src"}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
        "input": {"blocks": [{"kind": "text", "text": "src"}]},
        "context": {"anchor": "base"},
        "identity": {"ring": "supervisor"},
    })
    .to_string();
    let source = w
        .h
        .tg(&mut t, &format!("new node:{} {src_patch}", c.a3), now)
        .unwrap();
    assert_eq!(source, json!("T5"));
    let named = w
        .h
        .tg(
            &mut t,
            &format!(
                "new node:{} {}",
                c.a3,
                child_patch_anchored("named", &format!("node:{}", c.a3))
            ),
            now,
        )
        .unwrap();
    assert_eq!(named, json!("T6"));
    // The text of the second one stops naming the node; its prefix does not.
    assert_eq!(
        w.h.tg(&mut t, "set T6 {\"context\":{\"anchor\":\"base\"}}", now),
        Ok(json!(true))
    );
    w.h.kernel_mut().fail(t);
    let src = w.h.resolve("T5").unwrap();
    let named = w.h.resolve("T6").unwrap();
    // The first one advances its prefix the way a host does.
    let committed = round(&mut w, src, "src", vec![assistant("r")]);
    assert!(w.h.kernel_mut().retarget_prompt(src, committed));
    // It passes its own context on with `new base`.
    assert!(w.h.kernel_mut().enable_management(src, true));
    let now = w.tick();
    let mut t = turn_of(&mut w.h, src, "src", now);
    let from_base = w
        .h
        .tg(
            &mut t,
            &format!("new base {}", child_patch_anchored("frombase", "base")),
            now,
        )
        .unwrap();
    assert_eq!(from_base, json!("T7"));
    w.h.kernel_mut().fail(t);
    let from_base = w.h.resolve("T7").unwrap();
    // T2 may manage every source in every tg respect and reads nothing in
    // the archive.
    for target in [src, named, from_base] {
        w.full(w.sup, target);
    }
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.sup, "sup", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    w.h.drain_anchor_events();
    let instances = w.h.kernel().live_instances();
    let perms = w.h.tg(&mut t, "perms", now).unwrap();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    let anchor = format!("node:{}", c.a3);
    let cases = [
        "copy T5".to_string(),
        format!("new T5 {}", child_patch_anchored("viaT", "base")),
        "reincarnate T5 {\"input\":{\"blocks\":[{\"text\":\"x\"}]}}".to_string(),
        "copy T6".to_string(),
        "copy T7".to_string(),
    ];
    for line in cases {
        assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied), "{line}");
        assert_eq!(
            w.h.drain_anchor_events(),
            vec![refused("T2", anchor.clone(), AnchorRefusal::Denied)],
            "{line}"
        );
        assert!(w.h.drain_events().is_empty(), "{line}");
        assert!(w.h.kernel_mut().drain_events().is_empty(), "{line}");
        assert_eq!(w.h.kernel().live_instances(), instances, "{line}");
        assert!(w.h.resolve("T5").is_ok(), "{line}");
        assert_eq!(w.h.resolve("T8"), Err(Error::Denied), "{line}");
        assert_eq!(w.h.tg(&mut t, "perms", now).unwrap(), perms, "{line}");
        assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest, "{line}");
        assert_eq!(rows(&w.path), before, "{line}");
    }
    // With the branch grant T2 may take the prefix over.
    grant_branch(&mut w, "T2", c.a1);
    let copied = w.h.tg(&mut t, "copy T5", now).unwrap();
    assert_eq!(copied, json!("T8"));
    let created = w
        .h
        .tg(
            &mut t,
            &format!("new T5 {}", child_patch_anchored("viaT", "base")),
            now,
        )
        .unwrap();
    assert_eq!(created, json!("T9"));
    assert!(w.h.drain_anchor_events().is_empty());
    w.h.kernel_mut().fail(t);
    // Both start from the prefix of T5, item by item.
    for (id, tag) in [(copied, "src"), (created, "viaT")] {
        let child = w.h.resolve(id.as_str().unwrap()).unwrap();
        let now = w.tick();
        let turn = turn_of(&mut w.h, child, tag, now);
        let mut expected = before_a3();
        expected.push(assistant("r"));
        expected.push(suffix(tag));
        assert_eq!(request(&w.h, &turn, now), expected, "{tag}");
        w.h.kernel_mut().fail(turn);
    }
    // A source whose prefix the archive knows nothing of is handed on as
    // before. T4's prefix never entered the archive.
    assert!(w.h.kernel_mut().enable_management(w.peer, true));
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.peer, "peer", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_anchor_events();
    assert_eq!(w.h.tg(&mut t, "copy T4", now).unwrap(), json!("T10"));
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("new T4 {}", child_patch_anchored("plain", "self")),
            now
        )
        .unwrap(),
        json!("T11")
    );
    assert_eq!(
        w.h.tg(
            &mut t,
            &format!("new base {}", child_patch_anchored("own", "self")),
            now
        )
        .unwrap(),
        json!("T12")
    );
    assert!(w.h.drain_anchor_events().is_empty());
    w.h.kernel_mut().fail(t);
}

#[test]
fn a_prefix_reloaded_from_the_archive_keeps_its_lineage() {
    let mut w = World::new("reload");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    // T1 anchors a child at node a3.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    let source = w
        .h
        .tg(
            &mut t,
            &format!("new node:{} {}", c.a3, child_patch_anchored("src", "base")),
            now,
        )
        .unwrap();
    assert_eq!(source, json!("T5"));
    w.h.kernel_mut().fail(t);
    let src = w.h.resolve("T5").unwrap();
    w.full(w.sup, src);
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    // The host reloads the prefix of T5 from the archive: another chain of
    // points, the same nodes.
    let reloaded = w.h.archive().unwrap().load(c.a2).unwrap();
    assert!(w.h.kernel_mut().retarget_prompt(src, reloaded));
    // T2 reads nothing in the archive: the prefix still changes hands only
    // to a creator that may read the nodes it holds.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.sup, "sup", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    w.h.drain_anchor_events();
    let instances = w.h.kernel().live_instances();
    let perms = w.h.tg(&mut t, "perms", now).unwrap();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    for line in [
        "copy T5".to_string(),
        format!("new T5 {}", child_patch_anchored("viaT", "base")),
    ] {
        assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied), "{line}");
        // No node was recorded: the diagnostic names the newest node of the
        // chain the prefix holds.
        assert_eq!(
            w.h.drain_anchor_events(),
            vec![refused("T2", format!("node:{}", c.a2), AnchorRefusal::Denied)],
            "{line}"
        );
        assert!(w.h.drain_events().is_empty(), "{line}");
        assert!(w.h.kernel_mut().drain_events().is_empty(), "{line}");
        assert_eq!(w.h.kernel().live_instances(), instances, "{line}");
        assert_eq!(w.h.resolve("T6"), Err(Error::Denied), "{line}");
        assert_eq!(w.h.tg(&mut t, "perms", now).unwrap(), perms, "{line}");
        assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest, "{line}");
        assert_eq!(rows(&w.path), before, "{line}");
    }
    // With the branch grant it may.
    grant_branch(&mut w, "T2", c.a1);
    let copied = w.h.tg(&mut t, "copy T5", now).unwrap();
    assert_eq!(copied, json!("T6"));
    assert!(w.h.drain_anchor_events().is_empty());
    w.h.kernel_mut().fail(t);
    let child = w.h.resolve("T6").unwrap();
    let now = w.tick();
    let turn = turn_of(&mut w.h, child, "src", now);
    let mut expected = before_a3();
    expected.push(suffix("src"));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
    // A prefix the archive knows nothing of is what the host says it is. T4
    // reads nothing in the archive.
    w.full(w.peer, src);
    assert!(w.h.kernel_mut().enable_management(w.peer, true));
    let fresh = point(vec![system("fresh")]);
    assert!(w.h.kernel_mut().retarget_prompt_from(src, fresh.clone(), Some(c.a3)));
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.peer, "peer", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_anchor_events();
    assert_eq!(w.h.tg(&mut t, "copy T5", now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T4", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    // Without the node the same prefix counts as plain, and the copy
    // succeeds: that is what a host that omits the node gets.
    assert!(w.h.kernel_mut().retarget_prompt_from(src, fresh, None));
    assert_eq!(w.h.tg(&mut t, "copy T5", now).unwrap(), json!("T7"));
    assert!(w.h.drain_anchor_events().is_empty());
    w.h.kernel_mut().fail(t);
}

#[test]
fn every_source_of_a_prefix_has_to_be_readable() {
    let mut w = World::new("sources");
    let c = chain(&mut w);
    grant_branch(&mut w, "T1", c.a1);
    // T1 anchors a child at node a3 and lets its configuration name that node.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    let source = w
        .h
        .tg(
            &mut t,
            &format!(
                "new node:{} {}",
                c.a3,
                child_patch_anchored("src", &format!("node:{}", c.a3))
            ),
            now,
        )
        .unwrap();
    assert_eq!(source, json!("T5"));
    w.h.kernel_mut().fail(t);
    let src = w.h.resolve("T5").unwrap();
    w.full(w.sup, src);
    w.full(w.peer, src);
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    assert!(w.h.kernel_mut().enable_management(w.peer, true));
    // The host reloads the prefix of T5 from another branch of the archive
    // and says which node it came from. The prefix now has three sources: the
    // node the recipe records, the node the configuration names, and the
    // chain it holds.
    let reloaded = w.h.archive().unwrap().load(c.b2).unwrap();
    assert!(w.h.kernel_mut().retarget_prompt_from(src, reloaded, Some(c.a3)));
    // T2 may read the named node and nothing of the chain the prefix holds.
    // Both commands take the prefix of T5 over: `new Tn` always does, `copy`
    // does once its configuration stops naming a node of its own.
    grant_branch(&mut w, "T2", c.a1);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.sup, "sup", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    w.h.drain_anchor_events();
    let instances = w.h.kernel().live_instances();
    let perms = w.h.tg(&mut t, "perms", now).unwrap();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    for line in [
        format!("new T5 {}", child_patch_anchored("viaT", "base")),
        "copy T5 {\"context\":{\"anchor\":\"base\"}}".to_string(),
    ] {
        assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied), "{line}");
        assert_eq!(
            w.h.drain_anchor_events(),
            vec![refused("T2", format!("node:{}", c.b2), AnchorRefusal::Denied)],
            "{line}"
        );
        assert!(w.h.drain_events().is_empty(), "{line}");
        assert!(w.h.kernel_mut().drain_events().is_empty(), "{line}");
        assert_eq!(w.h.kernel().live_instances(), instances, "{line}");
        assert_eq!(w.h.resolve("T6"), Err(Error::Denied), "{line}");
        assert_eq!(w.h.tg(&mut t, "perms", now).unwrap(), perms, "{line}");
        assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest, "{line}");
        assert_eq!(rows(&w.path), before, "{line}");
    }
    // The other way round: T4 reads the chain the prefix holds and not the
    // node it names.
    grant_branch(&mut w, "T4", c.b1);
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    let instances = w.h.kernel().live_instances();
    let now = w.tick();
    let mut t4 = turn_of(&mut w.h, w.peer, "peer", now);
    assert!(w.h.tg(&mut t4, "list", now).is_ok());
    w.h.drain_events();
    w.h.drain_anchor_events();
    let line = format!("new T5 {}", child_patch_anchored("viaT", "base"));
    assert_eq!(w.h.tg(&mut t4, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T4", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    assert!(w.h.drain_events().is_empty());
    assert!(w.h.kernel_mut().drain_events().is_empty());
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert_eq!(w.h.resolve("T6"), Err(Error::Denied));
    assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest);
    assert_eq!(rows(&w.path), before);
    w.h.kernel_mut().fail(t4);
    // With every source readable the prefix changes hands.
    grant_branch(&mut w, "T2", c.b1);
    let copied = w
        .h
        .tg(&mut t, "copy T5 {\"context\":{\"anchor\":\"base\"}}", now)
        .unwrap();
    assert_eq!(copied, json!("T6"));
    let created = w
        .h
        .tg(
            &mut t,
            &format!("new T5 {}", child_patch_anchored("viaT", "base")),
            now,
        )
        .unwrap();
    assert_eq!(created, json!("T7"));
    assert!(w.h.drain_anchor_events().is_empty());
    w.h.kernel_mut().fail(t);
    for (id, tag) in [(copied, "src"), (created, "viaT")] {
        let child = w.h.resolve(id.as_str().unwrap()).unwrap();
        let now = w.tick();
        let turn = turn_of(&mut w.h, child, tag, now);
        let mut expected = vec![
            json!({"role": "developer", "content": "audit"}),
            assistant("ledger"),
        ];
        expected.push(suffix(tag));
        assert_eq!(request(&w.h, &turn, now), expected, "{tag}");
        w.h.kernel_mut().fail(turn);
    }
}

#[test]
fn a_generation_can_be_anchored_at_a_node() {
    let mut w = World::new("reincarnate");
    let c = chain(&mut w);
    w.full(w.root, w.sup);
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    let now = w.tick();
    // T2 reads nothing in the archive: its own next generation is refused.
    let mut t = turn_of(&mut w.h, w.sup, "sup", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let instances = w.h.kernel().live_instances();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    let line = format!("reincarnate T2 {{\"context\":{{\"anchor\":\"node:{}\"}}}}", c.a3);
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T2", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    assert!(w.h.drain_events().is_empty());
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert!(w.h.resolve("T2").is_ok());
    assert_eq!(w.h.resolve("T2.2"), Err(Error::Denied));
    assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest);
    assert_eq!(rows(&w.path), before);
    w.h.kernel_mut().fail(t);
    // T1 may read the branch: the next generation starts from the context
    // before the node.
    grant_branch(&mut w, "T1", c.a1);
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    let id = w.h.tg(&mut t, &line, now).unwrap();
    assert_eq!(id, json!("T2.2"));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![bound(
            Some("T1"),
            format!("node:{}", c.a3),
            c.a3,
            vec![c.a1, c.a2]
        )]
    );
    w.h.kernel_mut().fail(t);
    assert_eq!(w.h.resolve("T2"), Err(Error::Denied));
    let next = w.h.resolve("T2.2").unwrap();
    let now = w.tick();
    let turn = turn_of(&mut w.h, next, "sup", now);
    let mut expected = before_a3();
    expected.push(suffix("sup"));
    assert_eq!(request(&w.h, &turn, now), expected);
    w.h.kernel_mut().fail(turn);
}

#[test]
fn the_host_prefix_obeys_the_same_budget() {
    let mut w = World::new("host-gate");
    let c = chain(&mut w);
    let mut config = TriggerConfig::default();
    config.context.rewind_gate.turns = Some(1);
    let prefix = w
        .h
        .host_prefix(&Anchor::Node(c.a3.to_string()), &config)
        .unwrap();
    assert_eq!(
        prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("u0")]
    );
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![AnchorEvent::Bound {
            trigger: None,
            anchor: format!("node:{}", c.a3),
            node: c.a3,
            prefix: vec![c.a1],
            trimmed: Some(AnchorTrim {
                gate: "turns",
                budget: 1,
                before: 2,
                after: 1,
                cut: vec![c.a2],
                reason: format!(
                    "turns gate 1: 2 before the cut; [{}] stays: protected items or a tool call whose partner stays",
                    c.a1
                ),
            }),
        }]
    );
    // The root alone is over a 10 byte gate: the host is told the budget
    // refused it.
    config.context.rewind_gate.turns = None;
    config.context.rewind_gate.bytes = Some(10);
    assert!(matches!(
        w.h.host_prefix(&Anchor::Node(c.a3.to_string()), &config),
        Err(Error::Capacity)
    ));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![AnchorEvent::Refused {
            trigger: None,
            anchor: format!("node:{}", c.a3),
            reason: AnchorRefusal::Budget
        }]
    );
}

#[test]
fn a_program_target_resolves_its_node_anchor_without_binding_a_prefix() {
    let mut w = World::new("program");
    let c = chain(&mut w);
    install_program(w.h.kernel_mut(), 7);
    grant_branch(&mut w, "T1", c.a1);
    assert!(w.h.kernel_mut().enable_management(w.sup, true));
    let patch = json!({
        "source": {"kind": "external", "external": {"channel": "p"}},
        "target": {"kind": "program", "program": {"id": 7, "function": "predict"}},
    })
    .to_string();
    let line = format!("new node:{} {patch}", c.a3);
    // T2 reads nothing in the archive.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.sup, "sup", now);
    assert!(w.h.tg(&mut t, "list", now).is_ok());
    w.h.drain_events();
    let instances = w.h.kernel().live_instances();
    let digest = w.h.archive().unwrap().digest().unwrap();
    let before = rows(&w.path);
    assert_eq!(w.h.tg(&mut t, &line, now), Err(Error::Denied));
    assert_eq!(
        w.h.drain_anchor_events(),
        vec![refused("T2", format!("node:{}", c.a3), AnchorRefusal::Denied)]
    );
    assert!(w.h.drain_events().is_empty());
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert_eq!(w.h.resolve("T5"), Err(Error::Denied));
    assert_eq!(w.h.archive().unwrap().digest().unwrap(), digest);
    assert_eq!(rows(&w.path), before);
    w.h.kernel_mut().fail(t);
    // T1 may: the instance exists and binds no prefix, so nothing is
    // reported as bound.
    let now = w.tick();
    let mut t = turn_of(&mut w.h, w.root, "host", now);
    assert_eq!(w.h.tg(&mut t, &line, now).unwrap(), json!("T5"));
    assert!(w.h.drain_anchor_events().is_empty());
    w.h.kernel_mut().fail(t);
    let child = w.h.resolve("T5").unwrap();
    assert!(w.h.kernel().feeds(child).is_none());
}
