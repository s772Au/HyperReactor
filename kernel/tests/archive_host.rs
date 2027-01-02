#![cfg(feature = "sqlite")]
//! Archive host: error classes, Keep / Delete / Edit semantics, ACL refusals,
//! read-your-writes, the four SQL states and the context-budget relation.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights, Ring, Turn,
    archive_host::{ArchiveEvent, ArchiveHost, EditOp, Error as HostError, RoundRef},
    budget::{
        self, CompactionPolicy, Detail, HistoryShape, ImageShape, Item, ModelLimits, Part,
        RequestShape, Role, Segment,
    },
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, SourceKind},
    },
    harness::Harness,
    history::{Archive, Grant, Principal, Scope, Verb},
    inference::Protocol,
    prompt::{CachePoint, Feed, Kind},
    sql_source::{Program, SqlBlock, SqlText, State},
    timing::Window,
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CHANNEL: &str = "bridge";
const LATEST: &str =
    "SELECT json_extract(body,'$.content') FROM items ORDER BY cp DESC,pos DESC LIMIT 1";
const NEWEST_ITEMS: &str =
    "SELECT json_extract(body,'$.content') FROM items WHERE cp = (SELECT max(id) FROM checkpoints) ORDER BY pos";

fn temp(tag: &str) -> PathBuf {
    let dir = Path::new("target").join("archive-host");
    std::fs::create_dir_all(&dir).expect("the scratch directory of the test build");
    dir.join(format!(
        "hyperreact-archive-host-{tag}-{}-{}.sqlite",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn cleanup(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

fn external(blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: CHANNEL.to_owned(),
    });
    c.input.blocks = blocks;
    c
}

fn sql_block(name: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Sql,
        source: Some(format!("sql:{name}")),
        ..Default::default()
    }
}

fn root_point() -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role":"system","content":"stable"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap()
}

fn reg(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
    let h = k
        .register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .unwrap();
    assert!(k.bind_config_prompt(h, root_point()));
    h
}

fn text_feed(id: u32) -> Feed {
    Feed {
        id,
        kind: Kind::Text,
        pre_roll_us: 0,
    }
}

fn sql_of(feed: u32) -> SqlBlock {
    SqlBlock::of(text_feed(feed))
}

/// One extra connection used to inspect the archive independently of the
/// host under test.
fn inspect(path: &Path) -> Archive {
    Archive::open(path).unwrap()
}

fn counts(path: &Path) -> (i64, i64) {
    let db = rusqlite::Connection::open(path).unwrap();
    let checkpoints = db
        .query_row("SELECT count(*) FROM checkpoints", [], |r| r.get::<_, i64>(0))
        .unwrap();
    let grants = db
        .query_row("SELECT count(*) FROM grants", [], |r| r.get::<_, i64>(0))
        .unwrap();
    (checkpoints, grants)
}

fn grant(path: &Path, holder: &str, verb: Verb, scope: Scope, node: i64, fields: Option<&[&str]>) {
    inspect(path)
        .grant(&Principal::host(), holder, verb, scope, node, fields)
        .unwrap();
}

/// Make the next insert into `checkpoints` slow so the writer is alive but
/// busy. The returned connection owns the trigger; drop it after WAL write.
fn stall_inserts(path: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER slow BEFORE INSERT ON checkpoints BEGIN \
         SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 2000000) SELECT x FROM c); END;",
    )
    .unwrap();
    db
}

#[derive(Debug, PartialEq)]
struct Snapshot {
    digest: u64,
    checkpoints: i64,
    grants: i64,
    t1_grants: Vec<Grant>,
    t2_grants: Vec<Grant>,
}

fn snapshot(path: &Path) -> Snapshot {
    let archive = inspect(path);
    let (checkpoints, grants) = counts(path);
    Snapshot {
        digest: archive.digest().unwrap(),
        checkpoints,
        grants,
        t1_grants: archive.grants_of("T1").unwrap(),
        t2_grants: archive.grants_of("T2").unwrap(),
    }
}

struct World {
    k: Kernel,
    host: ArchiveHost,
    path: PathBuf,
    /// Slot 0 of the kernel: the identity is `T1`.
    source: Handle,
    /// Slot 1 of the kernel: the identity is `T2`.
    consumer: Handle,
    now: u64,
}

impl World {
    fn new(tag: &str, blocks: Vec<BlockSpec>) -> Self {
        let path = temp(tag);
        let host = ArchiveHost::open(&path).unwrap();
        let mut k = Kernel::new(8);
        let source = reg(&mut k, 0, external(vec![]));
        let consumer = reg(&mut k, 1, external(blocks));
        Self {
            k,
            host,
            path,
            source,
            consumer,
            now: 0,
        }
    }

    /// A live round of `h` that has not been collected or committed.
    fn turn(&mut self, h: Handle) -> Turn {
        self.now += 1000;
        self.k
            .trigger(
                h,
                Event::ExternalChannel {
                    channel: CHANNEL.to_owned(),
                },
                self.now,
                || true,
            )
            .unwrap()
    }

    /// One successful kernel round of `h`, without the archive.
    fn round(&mut self, h: Handle, delta: Vec<Value>) -> Arc<CachePoint> {
        self.now += 1000;
        let t = self
            .k
            .trigger(
                h,
                Event::ExternalChannel {
                    channel: CHANNEL.to_owned(),
                },
                self.now,
                || true,
            )
            .unwrap();
        let s = self.k.open_stream(t, self.now).unwrap();
        self.k.close_stream(s, self.now + 1).unwrap();
        let mut t = self
            .k
            .collect_stream(s, &mut Window::new(1))
            .unwrap()
            .unwrap();
        let cp = self.k.commit_branch(&mut t, delta).unwrap();
        self.k.finish(t, Decision::Renew);
        cp
    }

    /// Commit one point through the host's asynchronous writer, wait for it
    /// and return the node mapped to the source Trigger.
    fn commit_point(&mut self, point: Arc<CachePoint>) -> i64 {
        self.host.commit(Some(self.source), point).unwrap();
        assert!(self.host.await_writes(Duration::from_secs(10)));
        self.host
            .head(Some(self.source))
            .expect("a committed point is mapped to its node")
    }

    fn commit_round(&mut self, delta: Vec<Value>) -> i64 {
        let cp = self.round(self.source, delta);
        self.commit_point(cp)
    }

    fn close(self) {
        let World { host, path, .. } = self;
        host.close().unwrap();
        cleanup(&path);
    }
}

fn system(text: &str) -> Value {
    json!({"role":"system","content":text})
}
fn user(text: &str) -> Value {
    json!({"role":"user","content":text})
}
fn assistant(text: &str) -> Value {
    json!({"role":"assistant","content":text})
}
fn point(items: Vec<Value>) -> Arc<CachePoint> {
    CachePoint::committed(items, vec![], Protocol::Functions).unwrap()
}

fn rendered_rows(rows: &[&str]) -> SqlText {
    let mut text = format!("[sql] rows: {}\n", rows.len());
    for row in rows {
        text.push_str(&format!("[\"{row}\"]\n"));
    }
    SqlText::Rows {
        text,
        truncated: false,
    }
}

#[test]
fn the_six_outcome_classes_are_distinguishable() {
    let mut w = World::new(
        "outcomes",
        vec![sql_block("latest"), sql_block("broken")],
    );
    let mut unwired = ArchiveHost::unwired();

    // No archive: edit says NoArchive; a block query says NotWired with the
    // no-archive reason (never an empty success and never an old value).
    assert_eq!(
        unwired
            .edit(&RoundRef::host(1), &[EditOp::Keep(1)])
            .unwrap_err(),
        HostError::NoArchive
    );
    let t = w.turn(w.consumer);
    let unwired_text = unwired.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(
        unwired_text,
        SqlText::NotWired("no archive is wired into this host".into())
    );
    assert_eq!(unwired_text.state(), State::NotWired);

    // NotWired: the archive is wired but the Program has not been registered.
    let unregistered = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(
        unregistered,
        SqlText::NotWired("no SQL Program named latest is registered".into())
    );
    assert_eq!(unregistered.state(), State::NotWired);
    assert_ne!(unwired_text.text(), unregistered.text());

    // Normal: a registered query over an empty archive is Empty.
    w.host
        .register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    w.host
        .register("broken", Program::new("SELECT * FROM missing").unwrap())
        .unwrap();
    let empty = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(empty, SqlText::Empty);
    assert_eq!(empty.text(), "[sql] empty");
    w.k.fail(t);

    let root = w.commit_round(vec![assistant("hello")]);

    // NotAuthorized: the round's principal has no read grant on the archive.
    let t = w.turn(w.consumer);
    let denied = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(denied, SqlText::Failed("not authorized".into()));
    assert_eq!(denied.text(), "[sql] failed: not authorized");
    assert_eq!(denied.state(), State::Failed);
    w.k.fail(t);
    assert_eq!(
        w.host
            .edit(
                &RoundRef::trigger(w.consumer, Ring::Reactor, root),
                &[EditOp::Keep(1)],
            )
            .unwrap_err(),
        HostError::NotAuthorized
    );

    grant(&w.path, "T2", Verb::Read, Scope::Branch, root, None);

    // Normal: Rows with the bounded rendering.
    let t = w.turn(w.consumer);
    let rows = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(rows, rendered_rows(&["hello"]));
    assert_eq!(rows.state(), State::Rows);

    // QueryFailed: the SQL surface reports the failure, not Empty.
    let failed = w.host.query(&t, sql_of(1), Duration::ZERO);
    assert_eq!(
        failed,
        SqlText::Failed("query failed: no such table: missing".into())
    );
    assert_eq!(failed.state(), State::Failed);
    assert_ne!(failed.text(), denied.text());

    // NotWired: a block position that does not exist is not a query failure.
    let missing = w.host.query(&t, sql_of(9), Duration::ZERO);
    assert_eq!(
        missing,
        SqlText::NotWired("input.blocks has no block at position 9".into())
    );
    w.k.fail(t);

    // UnknownNode: explicit node ids are checked before any edit.
    assert_eq!(
        w.host
            .edit(&RoundRef::host(9999), &[EditOp::Keep(1)])
            .unwrap_err(),
        HostError::UnknownNode(9999)
    );

    // Rejected: deleting the system item is refused and writes nothing.
    let before = snapshot(&w.path);
    let rejected = w
        .host
        .edit(&RoundRef::host(root), &[EditOp::Delete(1)])
        .unwrap_err();
    assert!(
        matches!(&rejected, HostError::Rejected(reason) if reason.contains("protected")),
        "unexpected refusal: {rejected:?}"
    );
    assert_eq!(snapshot(&w.path), before);

    // Normal: a host-root Keep succeeds and returns the new node.
    let kept = w
        .host
        .edit(&RoundRef::host(root), &[EditOp::Keep(2)])
        .unwrap();
    assert_ne!(kept.node, root);
    assert_eq!(kept.source, root);
    assert_eq!(kept.prefix_items, 2);

    w.close();
}

#[test]
fn keep_pins_the_current_context_as_a_new_checkpoint() {
    let mut w = World::new("keep", vec![]);
    let items = vec![system("stable"), user("hello"), assistant("done")];
    let original = point(items.clone());
    let root = w.commit_point(original.clone());
    let (nodes_before, grants_before) = counts(&w.path);

    let outcome = w
        .host
        .edit(&RoundRef::host(root), &[EditOp::Keep(3)])
        .unwrap();

    assert_eq!(outcome.source, root);
    assert_ne!(outcome.node, root);
    assert_eq!(outcome.branch, root);
    assert_eq!(outcome.previous_branch, root);
    assert!(!outcome.rebranched());
    assert_eq!(outcome.actor, "host");
    assert_eq!(outcome.source_items, 3);
    assert_eq!(outcome.prefix_items, 3);
    let got: Vec<Value> = outcome.prefix.items().cloned().collect();
    assert_eq!(got, items);

    // The old prefix value and the source node did not change.
    let old_prefix: Vec<Value> = original.items().cloned().collect();
    assert_eq!(old_prefix, items);
    let archive = inspect(&w.path);
    assert_eq!(
        archive
            .load(root)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        items
    );
    assert_eq!(archive.chain(root).unwrap(), vec![root]);

    // The new node is an immutable edit filed into the same branch.
    let info = archive.node(outcome.node).unwrap().unwrap();
    assert_eq!(info.parent, None);
    assert_eq!(info.edited_from, Some(root));
    assert_eq!(info.edited_into, Some(root));
    let (nodes_after, grants_after) = counts(&w.path);
    assert_eq!(nodes_after, nodes_before + 1);
    assert_eq!(grants_after, grants_before);

    // One event for the successful edit, and the mapped head advanced.
    assert_eq!(
        w.host.drain_events(),
        vec![ArchiveEvent::Edited {
            trigger: None,
            node: outcome.node,
            branch: outcome.branch,
            source: root,
            actor: "host".into(),
            prefix_items: 3,
        }]
    );
    assert_eq!(w.host.head(None), Some(outcome.node));
    assert_eq!(w.host.branch_of(outcome.node).unwrap(), root);
    w.close();
}

#[test]
fn delete_removes_units_in_a_new_node_and_keeps_old_ones() {
    let mut w = World::new("delete", vec![]);
    let items = vec![
        system("stable"),
        user("hello"),
        assistant("done"),
        user("tail"),
    ];
    let original = point(items.clone());
    let root = w.commit_point(original.clone());

    // Keep the system item, delete the user item; the rest of the tail is
    // retained by the shared cursor.
    let first = w
        .host
        .edit(
            &RoundRef::host(root),
            &[EditOp::Keep(1), EditOp::Delete(1)],
        )
        .unwrap();
    let expected_first = vec![system("stable"), assistant("done"), user("tail")];
    assert_eq!(first.source, root);
    assert_eq!(first.branch, root);
    assert_eq!(first.previous_branch, root);
    assert_eq!(first.source_items, 4);
    assert_eq!(first.prefix_items, 3);
    assert_eq!(
        first.prefix.items().cloned().collect::<Vec<_>>(),
        expected_first
    );

    // The source node, the old prefix value and the branch root are unchanged.
    assert_eq!(
        original.items().cloned().collect::<Vec<_>>(),
        items,
        "the old prefix value is immutable"
    );
    let archive = inspect(&w.path);
    assert_eq!(
        archive
            .load(root)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        items
    );
    assert_eq!(archive.chain(root).unwrap(), vec![root]);
    assert_eq!(
        archive
            .load(first.node)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        expected_first
    );
    let info = archive.node(first.node).unwrap().unwrap();
    assert_eq!(info.edited_from, Some(root));
    assert_eq!(info.edited_into, Some(root));

    // The mapped head is now the first edit; a second edit builds on it and
    // leaves the first edit node and its prefix untouched.
    assert_eq!(w.host.head(None), Some(first.node));
    let second = w
        .host
        .edit(
            &RoundRef::host_mapped(),
            &[EditOp::Keep(1), EditOp::Delete(2)],
        )
        .unwrap();
    assert_eq!(second.source, first.node);
    assert_ne!(second.node, first.node);
    assert_eq!(second.branch, root);
    assert_eq!(second.source_items, 3);
    assert_eq!(second.prefix_items, 1);
    assert_eq!(
        second.prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable")]
    );
    assert_eq!(
        first.prefix.items().cloned().collect::<Vec<_>>(),
        expected_first,
        "the old prefix value of the first edit is unchanged"
    );
    let archive = inspect(&w.path);
    assert_eq!(
        archive
            .load(first.node)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        expected_first
    );
    assert_eq!(
        archive.node(second.node).unwrap().unwrap().edited_from,
        Some(first.node)
    );
    w.close();
}

#[test]
fn edit_replaces_units_and_the_new_prefix_is_visible_at_once() {
    let mut w = World::new("edit", vec![sql_block("newest")]);
    w.host
        .register("newest", Program::new(NEWEST_ITEMS).unwrap())
        .unwrap();
    let items = vec![
        system("stable"),
        user("hello"),
        assistant("done"),
        user("tail"),
    ];
    let original = point(items.clone());
    let root = w.commit_point(original.clone());
    grant(&w.path, "T2", Verb::Read, Scope::Branch, root, None);

    let outcome = w
        .host
        .edit(
            &RoundRef::host(root),
            &[EditOp::Keep(1), EditOp::Edit(2, "rewritten".into())],
        )
        .unwrap();
    let expected = vec![system("stable"), user("rewritten"), user("tail")];
    assert_eq!(outcome.source, root);
    assert_eq!(outcome.branch, root);
    assert_eq!(outcome.previous_branch, root);
    assert_eq!(outcome.source_items, 4);
    assert_eq!(outcome.prefix_items, 3);
    assert_eq!(
        outcome.prefix.items().cloned().collect::<Vec<_>>(),
        expected
    );

    // The old node, the old prefix value and the branch are untouched.
    assert_eq!(original.items().cloned().collect::<Vec<_>>(), items);
    let archive = inspect(&w.path);
    assert_eq!(
        archive
            .load(root)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        items
    );
    let info = archive.node(outcome.node).unwrap().unwrap();
    assert_eq!(info.parent, None);
    assert_eq!(info.edited_from, Some(root));
    assert_eq!(info.edited_into, Some(root));

    // A new edit node is a checkpoint of the archive right away: the next
    // round's query already reads the rewritten text, with no wait.
    assert!(w.host.caught_up());
    let t = w.turn(w.consumer);
    let rows = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(rows, rendered_rows(&["stable", "rewritten", "tail"]));
    w.k.fail(t);

    // A replacement with no range left, or an empty intent, is Rejected.
    let before = snapshot(&w.path);
    let empty = w.host.edit(&RoundRef::host(outcome.node), &[]).unwrap_err();
    assert!(matches!(empty, HostError::Rejected(_)));
    let past_tail = w
        .host
        .edit(&RoundRef::host(outcome.node), &[EditOp::Keep(4)])
        .unwrap_err();
    assert!(matches!(past_tail, HostError::Rejected(_)));
    assert_eq!(snapshot(&w.path), before);
    w.close();
}

#[test]
fn an_unauthorized_edit_is_refused_and_the_world_is_unchanged() {
    let mut w = World::new("acl", vec![]);
    let items = vec![system("stable"), user("hello"), assistant("secret")];
    let root = w.commit_point(point(items.clone()));
    // Only T1 gets the edit and read grants; T2 has no grant at all.
    grant(&w.path, "T1", Verb::Edit, Scope::Branch, root, None);
    grant(&w.path, "T1", Verb::Read, Scope::Branch, root, None);
    let baseline = snapshot(&w.path);
    let _kernel_events_before = w.k.drain_events();
    assert!(w.host.drain_events().is_empty());

    let intruder = RoundRef::trigger(w.consumer, Ring::Reactor, root);
    for ops in [
        vec![EditOp::Keep(3)],
        vec![EditOp::Keep(1), EditOp::Delete(1)],
        vec![EditOp::Keep(1), EditOp::Edit(1, "replaced".into())],
    ] {
        assert_eq!(
            w.host.edit(&intruder, &ops).unwrap_err(),
            HostError::NotAuthorized
        );
    }
    // An unauthorized caller is answered by the ACL even for a node id that
    // does not exist: it cannot use UnknownNode to probe the archive.
    assert_eq!(
        w.host
            .edit(
                &RoundRef::trigger(w.consumer, Ring::Reactor, 9999),
                &[EditOp::Keep(1)],
            )
            .unwrap_err(),
        HostError::NotAuthorized
    );

    // Archive digest, node count, grants, host events and kernel events are
    // all unchanged, and the refused principal did not move any head.
    assert_eq!(snapshot(&w.path), baseline);
    assert!(w.host.drain_events().is_empty());
    assert!(w.k.drain_events().is_empty());
    assert_eq!(w.host.head(Some(w.consumer)), None);
    assert_eq!(w.host.head(Some(w.source)), Some(root));

    // The granted principal can edit; the result records it as the actor and
    // derives its own read/edit grants from the edit grant.
    let allowed = RoundRef::trigger(w.source, Ring::Reactor, root);
    let outcome = w
        .host
        .edit(
            &allowed,
            &[EditOp::Keep(1), EditOp::Edit(1, "rewritten".into())],
        )
        .unwrap();
    assert_eq!(outcome.actor, "T1");
    assert_eq!(outcome.branch, root);
    assert_eq!(outcome.source_items, 3);
    assert_eq!(outcome.prefix_items, 3);
    assert_eq!(
        outcome.prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("rewritten"), assistant("secret")]
    );
    let archive = inspect(&w.path);
    let after = archive.grants_of("T1").unwrap();
    assert_eq!(after.len(), baseline.t1_grants.len() + 2);
    assert!(after.iter().any(|g| g.verb == Verb::Read && g.node == outcome.node));
    assert!(after.iter().any(|g| g.verb == Verb::Edit && g.node == outcome.node));
    assert!(archive.grants_of("T2").unwrap().is_empty());

    // The ungranted principal is still refused and still changes nothing.
    let after_allowed = snapshot(&w.path);
    assert_eq!(
        w.host
            .edit(
                &RoundRef::trigger(w.consumer, Ring::Reactor, root),
                &[EditOp::Keep(1)],
            )
            .unwrap_err(),
        HostError::NotAuthorized
    );
    assert_eq!(snapshot(&w.path), after_allowed);
    assert_eq!(w.host.drain_events().len(), 1);
    w.close();
}

#[test]
fn a_cross_branch_edit_needs_a_write_grant_on_the_target() {
    let mut w = World::new("rebranch", vec![]);
    let root = w.commit_point(point(vec![system("stable"), user("hello")]));
    grant(&w.path, "T1", Verb::Edit, Scope::Branch, root, None);
    grant(&w.path, "T1", Verb::Read, Scope::Branch, root, None);
    // A second root is a different branch.
    let other = w.host.save(Some(w.consumer), &point(vec![user("elsewhere")])).unwrap();
    assert_ne!(w.host.branch_of(other).unwrap(), root);
    let actor = RoundRef::trigger(w.source, Ring::Reactor, root);

    // Without a write grant the target branch is refused; nothing changes.
    let before = snapshot(&w.path);
    let refused = w
        .host
        .edit(&actor_with_into(actor, other), &[EditOp::Keep(2)])
        .unwrap_err();
    assert_eq!(refused, HostError::NotAuthorized);
    assert_eq!(snapshot(&w.path), before);

    // With the write grant the result is filed into the target branch, while
    // the source node and the target branch's existing nodes stay unchanged.
    grant(&w.path, "T1", Verb::Write, Scope::Branch, other, None);
    let outcome = w
        .host
        .edit(&actor_with_into(actor, other), &[EditOp::Keep(1), EditOp::Edit(1, "moved".into())])
        .unwrap();
    assert_eq!(outcome.source, root);
    assert_eq!(outcome.branch, other);
    assert_eq!(outcome.previous_branch, root);
    assert!(outcome.rebranched());
    assert_eq!(outcome.actor, "T1");
    let archive = inspect(&w.path);
    let info = archive.node(outcome.node).unwrap().unwrap();
    assert_eq!(info.edited_from, Some(root));
    assert_eq!(info.edited_into, Some(other));
    assert_eq!(
        archive.load(root).unwrap().items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("hello")]
    );
    assert_eq!(
        outcome.prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("moved")]
    );
    w.close();
}

fn actor_with_into(round: RoundRef, target: i64) -> RoundRef {
    let mut round = round;
    round.into = Some(target);
    round
}

#[test]
fn a_round_reads_what_was_just_committed() {
    let mut w = World::new("ryow", vec![sql_block("latest")]);
    w.host
        .register("latest", Program::new(LATEST).unwrap())
        .unwrap();

    // Empty: nothing archived and the query is wired.
    let t = w.turn(w.consumer);
    assert_eq!(w.host.query(&t, sql_of(0), Duration::ZERO), SqlText::Empty);
    w.k.fail(t);

    // The first commit is handed to the writer and awaited off the scheduler.
    let cp = w.round(w.source, vec![assistant("zero")]);
    w.host.commit(Some(w.source), cp).unwrap();
    assert!(w.host.await_writes(Duration::from_secs(10)));
    assert!(w.host.caught_up());
    let root = w.host.head(Some(w.source)).unwrap();
    grant(&w.path, "T2", Verb::Read, Scope::Branch, root, None);

    // The round reads the just-committed text on the non-blocking entry.
    let t = w.turn(w.consumer);
    let text = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(text, rendered_rows(&["zero"]));
    assert_eq!(text.text(), "[sql] rows: 1\n[\"zero\"]\n");
    w.k.fail(t);

    // After the edit node is published, the next round sees it directly.
    let outcome = w
        .host
        .edit(
            &RoundRef::host(root),
            &[EditOp::Keep(1), EditOp::Edit(1, "rewritten".into())],
        )
        .unwrap();
    let t = w.turn(w.consumer);
    assert_eq!(
        w.host.query(&t, sql_of(0), Duration::ZERO),
        rendered_rows(&["rewritten"])
    );
    let archived = inspect(&w.path);
    assert_eq!(archived.node(outcome.node).unwrap().unwrap().edited_from, Some(root));
    w.k.fail(t);
    w.close();
}

#[test]
fn an_unpersisted_commit_is_not_shown_and_waits_are_bounded() {
    let mut w = World::new("behind", vec![sql_block("latest")]);
    w.host
        .register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let first = w.commit_round(vec![assistant("zero")]);
    grant(&w.path, "T2", Verb::Read, Scope::Branch, first, None);

    // A slow insert keeps the writer busy: the next commit is queued but
    // cannot finish for a while.
    let stall = stall_inserts(&w.path);
    let cp = w.round(w.source, vec![assistant("two")]);
    w.host.commit(Some(w.source), cp).unwrap();
    assert!(!w.host.caught_up());

    let t = w.turn(w.consumer);
    // The non-blocking entry says not yet visible instead of returning "zero".
    let now = w.host.query(&t, sql_of(0), Duration::ZERO);
    assert_eq!(now, SqlText::Failed("not yet visible".into()));
    assert_eq!(now.text(), "[sql] failed: not yet visible");
    // A budget that runs out says the same; it never substitutes the old row.
    for budget in [Duration::ZERO, Duration::from_millis(20)] {
        assert_eq!(
            w.host.query(&t, sql_of(0), budget),
            SqlText::Failed("not yet visible".into())
        );
    }
    // The bounded wait expires without claiming the writes are visible.
    assert!(!w.host.await_writes(Duration::from_millis(50)));
    assert!(!w.host.caught_up());
    assert_eq!(
        w.host.query(&t, sql_of(0), Duration::from_millis(20)),
        SqlText::Failed("not yet visible".into())
    );

    // The slow insert finishes: the waiting helper completes, the commit
    // becomes visible and the same turn now reads the new value.
    assert!(w.host.await_writes(Duration::from_secs(10)));
    assert!(w.host.caught_up());
    assert_eq!(w.host.query(&t, sql_of(0), Duration::ZERO), rendered_rows(&["two"]));
    // A non-zero budget resolves once the writer has caught up.
    assert_eq!(
        w.host.query(&t, sql_of(0), Duration::from_secs(5)),
        rendered_rows(&["two"])
    );
    w.k.fail(t);
    stall.execute_batch("DROP TRIGGER slow").unwrap();
    drop(stall);
    w.close();
}

#[test]
fn a_nonzero_budget_waits_for_a_commit_that_is_only_slow() {
    let mut w = World::new("budget-wait", vec![sql_block("latest")]);
    w.host
        .register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let first = w.commit_round(vec![assistant("zero")]);
    grant(&w.path, "T2", Verb::Read, Scope::Branch, first, None);
    let stall = stall_inserts(&w.path);
    let cp = w.round(w.source, vec![assistant("fresh")]);
    w.host.commit(Some(w.source), cp).unwrap();
    let t = w.turn(w.consumer);
    // The bounded query waits for the slow insert and returns only with the
    // fresh value, never the older one.
    let text = w.host.query(&t, sql_of(0), Duration::from_secs(30));
    assert_eq!(text, rendered_rows(&["fresh"]));
    assert!(w.host.caught_up());
    w.k.fail(t);
    stall.execute_batch("DROP TRIGGER slow").unwrap();
    drop(stall);
    w.close();
}

// ---------------------------------------------------------------------------
// Context budget
// ---------------------------------------------------------------------------

/// What `host/assembly.rs::item_of` must do for the budget to count a whole
/// item replacement: the same conversion plus string `content` (the shape
/// `history::edit_as` produces: `{"role":"user","content":"..."}`). Adding
/// that branch to `assembly::item_of` is a hard host-wiring prerequisite.
fn item_of_wired(value: &Value) -> Item {
    let kind = value["type"].as_str().unwrap_or("message");
    let role = match kind {
        "function_call" | "custom_tool_call" | "tool_search_call" => Role::ToolCall,
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
            Role::ToolResult
        }
        _ => match value["role"].as_str() {
            Some("system") => Role::System,
            Some("developer") => Role::Developer,
            Some("assistant") => Role::Assistant,
            Some("user") => Role::User,
            _ => Role::Other,
        },
    };
    let mut parts: Vec<Part> = Vec::new();
    if let Some(content) = value["content"].as_array() {
        for part in content {
            match part["type"].as_str() {
                Some("input_image") => parts.push(Part::Image(ImageShape::new(
                    u32::MAX,
                    u32::MAX,
                    Detail::High,
                ))),
                _ => {
                    if let Some(text) = part["text"].as_str() {
                        parts.push(Part::Text(text.to_owned()));
                    }
                }
            }
        }
    } else if let Some(text) = value["content"].as_str() {
        parts.push(Part::Text(text.to_owned()));
    }
    if let Some(arguments) = value["arguments"].as_str() {
        parts.push(Part::Text(arguments.to_owned()));
    }
    if let Some(output) = value["output"].as_str() {
        parts.push(Part::Text(output.to_owned()));
    }
    let mut item = Item::new(role, parts);
    if let Some(call_id) = value["call_id"].as_str() {
        item = item.call(call_id);
    }
    item
}

/// The current `host/assembly.rs::item_of` (lines 832–873) verbatim: array
/// `content` only, plus `arguments` / `output`; string `content` is ignored.
fn item_of_current_assembly(value: &Value) -> Item {
    let kind = value["type"].as_str().unwrap_or("message");
    let role = match kind {
        "function_call" | "custom_tool_call" | "tool_search_call" => Role::ToolCall,
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
            Role::ToolResult
        }
        _ => match value["role"].as_str() {
            Some("system") => Role::System,
            Some("developer") => Role::Developer,
            Some("assistant") => Role::Assistant,
            Some("user") => Role::User,
            _ => Role::Other,
        },
    };
    let mut parts: Vec<Part> = Vec::new();
    if let Some(content) = value["content"].as_array() {
        for part in content {
            match part["type"].as_str() {
                Some("input_image") => parts.push(Part::Image(ImageShape::new(
                    u32::MAX,
                    u32::MAX,
                    Detail::High,
                ))),
                _ => {
                    if let Some(text) = part["text"].as_str() {
                        parts.push(Part::Text(text.to_owned()));
                    }
                }
            }
        }
    }
    if let Some(arguments) = value["arguments"].as_str() {
        parts.push(Part::Text(arguments.to_owned()));
    }
    if let Some(output) = value["output"].as_str() {
        parts.push(Part::Text(output.to_owned()));
    }
    let mut item = Item::new(role, parts);
    if let Some(call_id) = value["call_id"].as_str() {
        item = item.call(call_id);
    }
    item
}

fn shape_with(prefix: &CachePoint, item_of: fn(&Value) -> Item) -> HistoryShape {
    let items: Vec<Item> = prefix.items().map(item_of).collect();
    HistoryShape {
        segments: vec![Segment::new(0, items)],
    }
}

fn shape_of(prefix: &CachePoint) -> HistoryShape {
    shape_with(prefix, item_of_wired)
}

fn estimate_shape(path: &HistoryShape, limits: &ModelLimits) -> budget::BudgetReport {
    let anchor = path.len().checked_sub(1);
    let request = RequestShape {
        path: path.segments.clone(),
        anchor,
        suffix: vec![],
        tools: vec![],
        max_output: Some(64),
    };
    budget::estimate(&request, limits)
}

fn estimate_prefix(prefix: &CachePoint, limits: &ModelLimits) -> budget::BudgetReport {
    estimate_shape(&shape_of(prefix), limits)
}

#[test]
fn edits_change_the_prefix_length_and_over_budget_is_reported_not_truncated() {
    let mut w = World::new("budget", vec![]);
    let big = "x".repeat(4000);
    let original = point(vec![
        system("stable"),
        user("short"),
        assistant("done"),
    ]);
    let root = w.commit_point(original.clone());
    let mut limits = ModelLimits::deepseek();
    limits.context = 500;
    limits.default_output = 64;

    // The unedited prefix fits the small window.
    let base_report = estimate_prefix(&w.host.prefix(root).unwrap(), &limits);
    assert!(base_report.fits, "base plan does not fit: {base_report:?}");

    // Edit grows the text of the prefix without changing its item count.
    let grown = w
        .host
        .edit(
            &RoundRef::host(root),
            &[EditOp::Keep(1), EditOp::Edit(2, big.clone())],
        )
        .unwrap();
    assert_eq!(grown.source_items, 3);
    assert_eq!(grown.prefix_items, 2);
    let grown_items: Vec<Value> = grown.prefix.items().cloned().collect();
    assert_eq!(grown_items[0], system("stable"));
    // The full replacement is in the prefix: nothing was silently truncated.
    assert_eq!(grown_items[1], user(&big));
    let grown_report = estimate_prefix(&grown.prefix, &limits);
    assert!(!grown_report.fits, "the grown prefix should exceed the window");
    assert!(grown_report.over_tokens > 0);
    assert_eq!(grown_report.items.len(), 2, "the estimate counts every item");
    let history = shape_of(&grown.prefix);
    let plan = budget::plan_compaction(&grown_report, &history, &CompactionPolicy::default());
    // The planner reports what it could not remove; no step was executed by
    // this host and the prefix above still holds every item in full.
    let _ = plan;
    assert_eq!(history.len(), 2);

    // Delete shortens the prefix and makes the estimate smaller than before.
    let shorter = w
        .host
        .edit(
            &RoundRef::host_mapped(),
            &[EditOp::Keep(1), EditOp::Delete(1)],
        )
        .unwrap();
    assert_eq!(shorter.source, grown.node);
    assert_eq!(shorter.source_items, 2);
    assert_eq!(shorter.prefix_items, 1);
    let short_report = estimate_prefix(&shorter.prefix, &limits);
    assert!(short_report.fits, "deleting the long item should fit: {short_report:?}");
    assert!(short_report.total_tokens < grown_report.total_tokens);
    assert!(short_report.input_tokens < base_report.input_tokens.max(grown_report.input_tokens));

    // The old prefixes still have their original lengths.
    assert_eq!(original.items().count(), 3);
    assert_eq!(grown.prefix.items().count(), 2);
    w.close();
}

#[test]
fn another_writer_on_the_same_archive_cannot_confirm_a_pending_host_commit() {
    use hyperreactor_kernel::history::Writer;
    use std::sync::{Mutex, mpsc};

    let mut host = ArchiveHost::ephemeral().unwrap();
    let other = Writer::start(host.open_connection().unwrap(), 2);
    let (first_done, paused) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let gate = Mutex::new(Some(resume));
    host.set_wake_notifier(Some(Arc::new(move || {
        if let Some(resume) = gate.lock().unwrap().take() {
            let _ = first_done.send(());
            let _ = resume.recv_timeout(Duration::from_secs(10));
        }
    })));

    let first = point(vec![user("first")]);
    host.commit(None, first.clone()).unwrap();
    paused.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(host.writes_ready());
    let round = RoundRef::host(host.node_of(&first).unwrap());
    assert_eq!(host.sql_query(&round, LATEST, &[]).unwrap(), rendered_rows(&["first"]));

    // Commit to a paused queue, then finish a barrier on an idle queue
    // connected to exactly the same SQLite archive.
    host.commit(None, point(vec![user("second")])).unwrap();
    assert_eq!(host.writer_watermark(), (2, 1));
    assert!(!host.caught_up());
    assert!(host.sql().barrier(&other));
    let recorded = host.await_writes(Duration::ZERO);
    let before = host.sql_query(&round, LATEST, &[]).unwrap();
    let read = host.query_watermarks().pop().unwrap();
    release.send(()).unwrap();

    assert_eq!(before, SqlText::Failed("not yet visible".into()));
    assert!(!recorded && !read.succeeded() && !read.reached());
    assert_eq!(host.sql().progress(&other), (0, 0));
    assert!(host.await_writes(Duration::from_secs(5)));
    assert_eq!(host.sql_query(&round, LATEST, &[]).unwrap(), rendered_rows(&["second"]));
    let read = host.query_watermarks().pop().unwrap();
    assert!(read.succeeded() && read.reached());
}

#[test]
fn model_sql_queries_run_as_the_round_principal() {
    let mut w = World::new("sql-intent", vec![sql_block("latest")]);
    w.host
        .register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let root = w.commit_point(point(vec![system("stable"), user("hello"), assistant("secret")]));
    let host_round = RoundRef::host(root);
    let t2_round = RoundRef::trigger(w.consumer, Ring::Reactor, root);

    // No archive is still its own class.
    assert_eq!(
        ArchiveHost::unwired()
            .sql_query(&host_round, LATEST, &[])
            .unwrap_err(),
        HostError::NoArchive
    );

    // The trusted host root is unrestricted and renders like a block query.
    let host_rows = w.host.sql_query(&host_round, LATEST, &[]).unwrap();
    assert_eq!(host_rows, rendered_rows(&["secret"]));

    // An ungranted round is refused before any row is read.
    assert_eq!(
        w.host.sql_query(&t2_round, LATEST, &[]).unwrap_err(),
        HostError::NotAuthorized
    );

    grant(&w.path, "T2", Verb::Read, Scope::Branch, root, None);
    let rows = w.host.sql_query(&t2_round, LATEST, &[]).unwrap();
    assert_eq!(rows, rendered_rows(&["secret"]));
    // The block path and the model-issued query path speak the same format.
    let t = w.turn(w.consumer);
    assert_eq!(w.host.query(&t, sql_of(0), Duration::ZERO), rows);

    // Text bindings are passed through to the scoped query.
    let bound = w
        .host
        .sql_query(
            &t2_round,
            "SELECT json_extract(body,'$.content') FROM items \
             WHERE cp = (SELECT max(id) FROM checkpoints) \
             AND json_extract(body,'$.content') = ?1",
            &[json!("hello")],
        )
        .unwrap();
    assert_eq!(bound, rendered_rows(&["hello"]));

    // A query with no row is Empty, not a failure.
    let empty = w
        .host
        .sql_query(
            &t2_round,
            "SELECT json_extract(body,'$.content') FROM items \
             WHERE json_extract(body,'$.content') = 'missing'",
            &[],
        )
        .unwrap();
    assert_eq!(empty, SqlText::Empty);

    // A SQL error is QueryFailed; a hidden archive table is NotAuthorized.
    let failed = w
        .host
        .sql_query(&t2_round, "SELECT * FROM missing", &[])
        .unwrap_err();
    assert_eq!(failed, HostError::QueryFailed("no such table: missing".into()));
    assert_eq!(failed.to_string(), "query failed: no such table: missing");
    assert_eq!(
        w.host
            .sql_query(&host_round, "SELECT * FROM payloads", &[])
            .unwrap_err(),
        HostError::NotAuthorized
    );
    assert_eq!(
        w.host
            .sql_query(&t2_round, "SELECT * FROM payloads", &[])
            .unwrap_err(),
        HostError::NotAuthorized
    );
    assert!(matches!(
        w.host
            .sql_query(&t2_round, "SELECT 1", &[json!({"not": "scalar"})])
            .unwrap_err(),
        HostError::Rejected(_)
    ));

    // Clearance is derived through the same principal: a caller below the
    // node's clearance cannot read it until the host raises its clearance.
    inspect(&w.path).label(root, None, Some(5)).unwrap();
    assert_eq!(
        w.host.sql_query(&t2_round, LATEST, &[]).unwrap_err(),
        HostError::NotAuthorized
    );
    w.host.set_clearance(w.consumer, 5);
    assert_eq!(
        w.host.sql_query(&t2_round, LATEST, &[]).unwrap(),
        rendered_rows(&["secret"])
    );
    // The host-root path never consults grants or clearance.
    assert_eq!(
        w.host.sql_query(&host_round, LATEST, &[]).unwrap(),
        rendered_rows(&["secret"])
    );
    w.k.fail(t);
    w.close();
}

#[test]
fn an_in_memory_host_commits_queries_and_edits() {
    let mut host = ArchiveHost::in_memory().unwrap();
    host.register("latest", Program::new(LATEST).unwrap()).unwrap();
    let archive_key = host.key().unwrap();
    let cp = point(vec![system("stable"), user("hello")]);
    host.commit(None, cp).unwrap();
    assert!(host.await_writes(Duration::from_secs(5)));
    let head = host.head(None).unwrap();
    let outcome = host
        .edit(&RoundRef::host_mapped(), &[EditOp::Keep(1), EditOp::Edit(1, "bye".into())])
        .unwrap();
    assert_eq!(outcome.source, head);
    assert_eq!(outcome.prefix_items, 2);
    assert_eq!(
        outcome.prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("bye")]
    );
    assert_eq!(host.key().unwrap(), archive_key);
    host.close().unwrap();
}

// ---------------------------------------------------------------------------
// In-flight round rebase (B1), follow true/false, Harness sharing (S1)
// ---------------------------------------------------------------------------

const ALL_CONTENTS: &str =
    "SELECT json_extract(body,'$.content') FROM items WHERE cp = (SELECT max(id) FROM checkpoints) ORDER BY pos";
const HIDDEN_TABLES_SQL: &str = "SELECT * FROM payloads";

struct RoundSetup {
    k: Kernel,
    host: ArchiveHost,
    path: PathBuf,
    h: Handle,
    initial: Arc<CachePoint>,
    initial_node: i64,
}

/// A model Trigger bound to a two-item prefix and saved as an archive node.
fn round_setup(tag: &str, follow: bool) -> RoundSetup {
    let path = temp(tag);
    let mut host = ArchiveHost::open(&path).unwrap();
    let mut k = Kernel::new(8);
    let mut config = external(vec![]);
    config.context.follow = follow;
    let h = k
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .unwrap();
    let initial = point(vec![system("stable"), user("hello")]);
    assert!(k.bind_config_prompt(h, initial.clone()));
    let initial_node = host.save(Some(h), &initial).unwrap();
    // The model round edits under the Trigger's own identity.
    grant(&path, "T1", Verb::Edit, Scope::Branch, initial_node, None);
    grant(&path, "T1", Verb::Read, Scope::Branch, initial_node, None);
    RoundSetup {
        k,
        host,
        path,
        h,
        initial,
        initial_node,
    }
}

fn external_event(k: &mut Kernel, h: Handle, now: u64) -> Turn {
    k.trigger(
        h,
        Event::ExternalChannel {
            channel: CHANNEL.to_owned(),
        },
        now,
        || true,
    )
    .unwrap()
}

#[test]
fn an_edit_rebases_the_in_flight_round_and_follow_true_advances_to_it() {
    let RoundSetup {
        mut k,
        mut host,
        path,
        h,
        initial,
        initial_node,
    } = round_setup("b1-follow-true", true);

    let t = external_event(&mut k, h, 1000);
    let s = k.open_stream(t, 1000).unwrap();
    let mut turn = k.take_stream_turn(s).unwrap();
    let outcome = host
        .edit(
            &RoundRef::trigger(h, turn.ring(), initial_node),
            &[EditOp::Keep(1), EditOp::Edit(1, "rewritten".into())],
        )
        .unwrap();
    assert_eq!(host.head(Some(h)), Some(outcome.node));
    ArchiveHost::rebase_turn(&mut turn, &outcome).unwrap();
    assert!(k.retarget_prompt_from(h, outcome.prefix.clone(), Some(outcome.node)));
    k.restore_stream_turn(s, turn).unwrap();
    k.close_stream(s, 2000).unwrap();
    let mut turn = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();

    // commit_branch reads Turn.recipe.point, which rebase_turn rewrote.
    let branch = k.commit_branch(&mut turn, vec![assistant("reply")]).unwrap();
    host.commit(Some(h), branch.clone()).unwrap();
    assert!(host.await_writes(Duration::from_secs(10)));
    let head = host.head(Some(h)).unwrap();
    assert_ne!(head, outcome.node);
    assert_ne!(head, initial_node);
    // follow = true: llm::commit retargets the slot to the committed point.
    assert!(k.retarget_prompt(h, branch.clone()));
    k.finish(turn, Decision::Renew);

    // The next round starts from C = edit E + this round's delta.
    let next = external_event(&mut k, h, 3000);
    let next_prefix = ArchiveHost::turn_prefix(&next).unwrap();
    assert!(Arc::ptr_eq(&next_prefix, &branch));
    assert_eq!(
        next_prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("rewritten"), assistant("reply")]
    );
    k.fail(next);

    // The archive records C as a child of the edit node E, E as an edit of
    // the old node filed into the old branch, and the old node/prefix intact.
    let archive = Archive::open(&path).unwrap();
    assert_eq!(archive.node(head).unwrap().unwrap().parent, Some(outcome.node));
    assert_eq!(archive.chain(head).unwrap(), vec![outcome.node, head]);
    let edit = archive.node(outcome.node).unwrap().unwrap();
    assert_eq!(edit.parent, None);
    assert_eq!(edit.edited_from, Some(initial_node));
    assert_eq!(edit.edited_into, Some(initial_node));
    assert_eq!(archive.chain(initial_node).unwrap(), vec![initial_node]);
    assert_eq!(
        archive
            .load(initial_node)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        initial.items().cloned().collect::<Vec<_>>()
    );
    assert_eq!(host.head(Some(h)), Some(head));
    drop(archive);
    host.close().unwrap();
    cleanup(&path);
}

#[test]
fn follow_false_keeps_the_edit_as_fork_base_while_the_head_is_the_last_commit() {
    let RoundSetup {
        mut k,
        mut host,
        path,
        h,
        initial,
        initial_node,
    } = round_setup("b1-follow-false", false);

    let t = external_event(&mut k, h, 1000);
    let s = k.open_stream(t, 1000).unwrap();
    let mut turn = k.take_stream_turn(s).unwrap();
    let outcome = host
        .edit(
            &RoundRef::trigger(h, turn.ring(), initial_node),
            &[EditOp::Keep(1), EditOp::Edit(1, "rewritten".into())],
        )
        .unwrap();
    ArchiveHost::rebase_turn(&mut turn, &outcome).unwrap();
    // Edit is explicit: it changes the instance's fork base even when
    // context.follow is false.
    assert!(k.retarget_prompt_from(h, outcome.prefix.clone(), Some(outcome.node)));
    k.restore_stream_turn(s, turn).unwrap();
    k.close_stream(s, 2000).unwrap();
    let mut turn = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let branch = k.commit_branch(&mut turn, vec![assistant("reply")]).unwrap();
    host.commit(Some(h), branch.clone()).unwrap();
    assert!(host.await_writes(Duration::from_secs(10)));
    let head = host.head(Some(h)).unwrap();
    // follow = false: llm::commit does NOT retarget the slot to the commit.
    k.finish(turn, Decision::Renew);

    let next = external_event(&mut k, h, 3000);
    let next_prefix = ArchiveHost::turn_prefix(&next).unwrap();
    assert!(
        Arc::ptr_eq(&next_prefix, &outcome.prefix),
        "the next round forks from the edit node E, not from the commit C"
    );
    assert_eq!(
        next_prefix.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("rewritten")]
    );
    // The archive head is the last committed point C, a child of E.
    let archive = Archive::open(&path).unwrap();
    assert_eq!(archive.node(head).unwrap().unwrap().parent, Some(outcome.node));
    assert_eq!(archive.node(outcome.node).unwrap().unwrap().edited_from, Some(initial_node));
    assert_eq!(host.head(Some(h)), Some(head));
    // A host using mapped RoundRefs under follow=false can align the mapped
    // head with the actual prefix E explicitly; the commit C stays archived.
    host.set_head(Some(h), outcome.node).unwrap();
    assert_eq!(host.head(Some(h)), Some(outcome.node));
    assert_eq!(archive.node(head).unwrap().unwrap().parent, Some(outcome.node));
    assert_eq!(
        initial.items().cloned().collect::<Vec<_>>(),
        vec![system("stable"), user("hello")]
    );
    k.fail(next);
    drop(archive);
    host.close().unwrap();
    cleanup(&path);
}

#[test]
fn a_turn_without_a_recipe_cannot_be_rebased() {
    let mut w = World::new("no-recipe", vec![]);
    let root = w.commit_point(point(vec![system("stable"), user("hello")]));
    let outcome = w
        .host
        .edit(&RoundRef::host(root), &[EditOp::Keep(2)])
        .unwrap();
    // A turn emitted by a non-contract slot carries no Recipe.
    let mut k = Kernel::new(4);
    let h = k
        .register_in_ring(
            Ring::Reactor,
            0,
            Rights::ALL,
            hyperreactor_kernel::triggers::Trigger {
                target: hyperreactor_kernel::triggers::Target::Llm,
                source: hyperreactor_kernel::triggers::Source::External,
                expires_us: 1_000_000,
                max_fires: 16.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let t = k.trigger(h, Event::External, 0, || true).unwrap();
    let mut turn = t;
    assert_eq!(
        ArchiveHost::rebase_turn(&mut turn, &outcome).unwrap_err(),
        HostError::Rejected("the in-flight round carries no recipe".into())
    );
    assert!(ArchiveHost::turn_prefix(&turn).is_none());
    k.fail(turn);
    w.close();
}

#[test]
fn harness_shares_the_same_archive_including_in_memory() {
    let mut w = World::new("attach", vec![]);
    let root = w.commit_point(point(vec![system("stable"), user("hello")]));
    let mut harness = Harness::new(Kernel::new(4));
    w.host.attach_harness(&mut harness).unwrap();
    {
        let archive = harness.archive().expect("archive attached to Harness");
        assert!(archive.node(root).unwrap().is_some());
        assert_eq!(archive.chain(root).unwrap(), vec![root]);
    }
    assert!(w.host.open_connection().unwrap().node(root).unwrap().is_some());
    w.close();

    let mem = ArchiveHost::in_memory().unwrap();
    mem.commit(None, point(vec![system("stable"), user("hello")]))
        .unwrap();
    assert!(mem.await_writes(Duration::from_secs(5)));
    let head = mem.head(None).unwrap();
    let mut harness = Harness::new(Kernel::new(4));
    mem.attach_harness(&mut harness).unwrap();
    {
        let archive = harness.archive().expect("in-memory archive attached");
        assert!(archive.node(head).unwrap().is_some());
        assert_eq!(archive.node(head).unwrap().unwrap().parent, None);
    }
    let mem_location = mem.location().unwrap().to_owned();
    assert!(
        mem_location.contains("hyperreact-archive-host-"),
        "private temporary archive name: {mem_location}"
    );
    assert!(!mem_location.starts_with("file:"), "real temporary file, not a shared-cache URI: {mem_location}");
    assert!(std::path::Path::new(&mem_location).is_file(), "temporary database exists while wired: {mem_location}");
    drop(harness);
    mem.close().unwrap();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = format!("{mem_location}{suffix}");
        assert!(!std::path::Path::new(&path).exists(), "private archive cleanup removes {path}");
    }

    let unwired = ArchiveHost::unwired();
    assert_eq!(unwired.location(), None);
    let mut harness = Harness::new(Kernel::new(4));
    assert_eq!(
        unwired.attach_harness(&mut harness).unwrap_err(),
        HostError::NoArchive
    );
    assert!(harness.archive().is_none());
}

#[test]
fn sql_text_classifies_into_the_error_taxonomy() {
    assert_eq!(HostError::from_sql_text(&SqlText::Empty), None);
    assert_eq!(
        HostError::from_sql_text(&SqlText::Rows {
            text: "[sql] rows: 0\n".into(),
            truncated: false
        }),
        None
    );
    let not_wired = SqlText::NotWired("no SQL Program named latest is registered".into());
    assert_eq!(
        HostError::from_sql_text(&not_wired),
        Some(HostError::NotWired(
            "no SQL Program named latest is registered".into()
        ))
    );
    assert_eq!(
        HostError::from_sql_text(&not_wired).unwrap().to_string(),
        "not wired: no SQL Program named latest is registered"
    );
    assert_eq!(
        HostError::from_sql_text(&SqlText::Failed("not authorized".into())),
        Some(HostError::NotAuthorized)
    );
    assert_eq!(
        HostError::from_sql_text(&SqlText::Failed("not yet visible".into())),
        None
    );
    assert_eq!(
        HostError::from_sql_text(&SqlText::Failed(
            "query failed: no such table: missing".into()
        )),
        Some(HostError::QueryFailed("no such table: missing".into()))
    );
    assert_eq!(
        HostError::from_sql_text(&SqlText::Failed("query failed: no such table: missing".into()))
            .unwrap()
            .to_string(),
        "query failed: no such table: missing"
    );
    assert_eq!(
        HostError::from_sql_text(&SqlText::Failed("query budget exceeded".into())),
        Some(HostError::Rejected("query budget exceeded".into()))
    );
}

#[test]
fn model_sql_rendering_matches_block_rendering_under_truncation_and_hidden_tables() {
    let mut w = World::new(
        "render-drift",
        vec![sql_block("all"), sql_block("hidden")],
    );
    w.host
        .register("all", Program::new(ALL_CONTENTS).unwrap())
        .unwrap();
    w.host
        .register("hidden", Program::new(HIDDEN_TABLES_SQL).unwrap())
        .unwrap();

    // More rows than the default 64-row limit: both paths truncate alike.
    let many: Vec<Value> = (0..90).map(|i| user(&format!("row-{i}"))).collect();
    let root = w.commit_point(point(many));
    grant(&w.path, "T2", Verb::Read, Scope::Branch, root, None);
    let round = RoundRef::trigger(w.consumer, Ring::Reactor, root);
    let t = w.turn(w.consumer);
    let block = w.host.query(&t, sql_of(0), Duration::ZERO);
    let intent = w.host.sql_query(&round, ALL_CONTENTS, &[]).unwrap();
    assert_eq!(intent, block);
    assert!(matches!(&block, SqlText::Rows { truncated: true, .. }));
    assert!(block.text().contains("64 of 90"));
    // A hidden archive table is refused by both surfaces with the same
    // "not authorized" verdict (block query => Failed, model SQL => error).
    let hidden_block = w.host.query(&t, sql_of(1), Duration::ZERO);
    assert_eq!(hidden_block, SqlText::Failed("not authorized".into()));
    assert_eq!(
        w.host.sql_query(&round, HIDDEN_TABLES_SQL, &[]).unwrap_err(),
        HostError::NotAuthorized
    );
    w.k.fail(t);
    w.close();

    // A single row longer than the default 4096-byte limit: both paths cut it
    // at the same character boundary and report the same header.
    let mut w = World::new("render-bytes", vec![sql_block("all")]);
    w.host
        .register("all", Program::new(ALL_CONTENTS).unwrap())
        .unwrap();
    let long = "z".repeat(5000);
    let root = w.commit_point(point(vec![user(&long)]));
    grant(&w.path, "T2", Verb::Read, Scope::Branch, root, None);
    let round = RoundRef::trigger(w.consumer, Ring::Reactor, root);
    let t = w.turn(w.consumer);
    let block = w.host.query(&t, sql_of(0), Duration::ZERO);
    let intent = w.host.sql_query(&round, ALL_CONTENTS, &[]).unwrap();
    assert_eq!(intent, block);
    match &block {
        SqlText::Rows { text, truncated } => {
            assert!(truncated);
            assert!(text.starts_with("[sql] rows: 1 of 1 (truncated)\n"));
            assert!(text.len() <= 4096);
        }
        other => panic!("expected truncated rows, got {other:?}"),
    }
    w.k.fail(t);
    w.close();
}

#[test]
fn the_budget_assertion_pins_the_required_string_content_item_rule() {
    let big = "x".repeat(4000);
    let prefix = point(vec![system("stable"), user(&big)]);
    let mut limits = ModelLimits::deepseek();
    limits.context = 500;
    limits.default_output = 64;

    // With the string-content branch that host/assembly.rs::item_of must add,
    // the replacement text is counted and the prefix is reported over budget.
    let wired = estimate_prefix(&prefix, &limits);
    assert!(!wired.fits, "wired item rule must report over budget: {wired:?}");
    assert!(wired.over_tokens > 0);

    // With the current assembly::item_of verbatim, the same string-content
    // replacement contributes zero text tokens and is under-counted; this is
    // why adding the branch is a hard prerequisite for host wiring.
    let current_shape = shape_with(&prefix, item_of_current_assembly);
    let current = estimate_shape(&current_shape, &limits);
    assert!(
        current.fits,
        "current assembly::item_of ignores string content, so budget cannot catch this edit: {current:?}"
    );
    assert!(wired.total_tokens > current.total_tokens);
    assert!(
        current_shape
            .items()
            .all(|(_, item)| item.parts.is_empty()),
        "string-content system and user items have no text part under the current rule"
    );
    assert_eq!(
        current_shape
            .items()
            .filter(|(_, item)| item.role == Role::User)
            .count(),
        1
    );
    // The old array-content form is already counted by the current rule.
    let array_prefix = point(vec![
        json!({"role":"system","content":[{"type":"input_text","text":"stable"}]}),
        json!({"role":"user","content":[{"type":"input_text","text": big}]}),
    ]);
    assert!(!estimate_prefix(&array_prefix, &limits).fits);
    assert!(!estimate_shape(&shape_with(&array_prefix, item_of_current_assembly), &limits).fits);
    // Same total as the wired string-content form: the only missing piece is
    // reading `content` when it is a string.
    assert_eq!(
        estimate_shape(&shape_with(&array_prefix, item_of_current_assembly), &limits).total_tokens,
        wired.total_tokens
    );
}

#[test]
fn model_sql_query_enforces_the_documented_query_and_binding_limits() {
    let mut w = World::new("sql-limits", vec![]);
    let root = w.commit_point(point(vec![system("stable"), user("hello")]));
    let host_round = RoundRef::host(root);

    let empty = w.host.sql_query(&host_round, "", &[]).unwrap_err();
    assert!(
        matches!(&empty, HostError::Rejected(reason) if reason.contains("empty")),
        "{empty:?}"
    );
    assert!(empty.to_string().starts_with("rejected: "), "{empty}");

    let prefix = "SELECT 1 -- ";
    let max_query = format!("{prefix}{}", "x".repeat(8192 - prefix.len()));
    assert_eq!(max_query.len(), 8192);
    let max_ok = w
        .host
        .sql_query(&host_round, &max_query, &[])
        .expect("an 8192-byte query is within the inclusive limit");
    assert!(
        matches!(
            max_ok,
            SqlText::Rows {
                truncated: false,
                ..
            }
        ),
        "{max_ok:?}"
    );

    let too_long = format!("{max_query}x");
    assert_eq!(too_long.len(), 8193);
    let oversized = w.host.sql_query(&host_round, &too_long, &[]).unwrap_err();
    assert!(
        matches!(&oversized, HostError::Rejected(reason) if reason.contains("8192")),
        "{oversized:?}"
    );
    assert!(
        oversized.to_string().starts_with("rejected: "),
        "{oversized}"
    );

    let placeholders: Vec<String> = (1..=64).map(|index| format!("?{index}")).collect();
    let sixty_four_query = format!(
        "SELECT count(*) FROM items WHERE cp IN ({})",
        placeholders.join(", ")
    );
    let args_64: Vec<Value> = (1..=64).map(|index| json!(index)).collect();
    let ok64 = w
        .host
        .sql_query(&host_round, &sixty_four_query, &args_64)
        .expect("64 bindings are within the inclusive limit");
    assert!(
        matches!(
            ok64,
            SqlText::Rows {
                truncated: false,
                ..
            }
        ),
        "{ok64:?}"
    );
    assert!(
        ok64.text().starts_with("[sql] rows: 1"),
        "one aggregate row: {ok64:?}"
    );

    let mut args_65 = args_64.clone();
    args_65.push(json!("extra"));
    let too_many = w
        .host
        .sql_query(&host_round, &sixty_four_query, &args_65)
        .unwrap_err();
    assert!(
        matches!(&too_many, HostError::Rejected(reason) if reason.contains("64")),
        "{too_many:?}"
    );
    assert!(too_many.to_string().starts_with("rejected: "), "{too_many}");

    for bad in [json!(null), json!([1]), json!({"x": 1})] {
        let rejected = w
            .host
            .sql_query(&host_round, "SELECT 1", std::slice::from_ref(&bad))
            .unwrap_err();
        assert!(
            matches!(
                &rejected,
                HostError::Rejected(reason) if reason.contains("strings, numbers or booleans")
            ),
            "{bad}: {rejected:?}"
        );
    }
    w.close();
}

/// ARCHIVE-HOST §13.2: every `sql_query` appends a `QueryWatermark`, the log
/// keeps at most the latest 256 records, and `clear_query_watermarks` empties
/// it. Successful records satisfy the watermark invariant.
#[test]
fn sql_query_watermarks_keep_only_the_latest_256_records_and_clear() {
    let host = ArchiveHost::ephemeral().unwrap();
    let committed = point(vec![system("stable")]);
    host.commit(None, committed.clone()).unwrap();
    assert!(host.await_writes(Duration::from_secs(5)));
    let round = RoundRef::host(host.node_of(&committed).unwrap());

    // 44 refused reads followed by 256 successful reads: after 300 records the
    // log must contain exactly the newest 256 successes, never the oldest 44.
    for _ in 0..44 {
        assert!(matches!(
            host.sql_query(&round, "", &[]),
            Err(HostError::Rejected(_))
        ));
    }
    for _ in 0..256 {
        assert_eq!(
            host.sql_query(&round, LATEST, &[]).unwrap(),
            rendered_rows(&["stable"])
        );
    }
    let kept = host.query_watermarks();
    assert_eq!(kept.len(), 256, "the watermark log keeps 256 records");
    assert!(
        kept.iter().all(|record| {
            record.kind == "tool"
                && record.state == "Rows"
                && record.succeeded()
                && record.reached()
        }),
        "only the latest 256 successful records remain"
    );

    // One more refused read evicts the oldest retained success and stays
    // bounded; clearing empties the log without touching the archive.
    assert!(matches!(
        host.sql_query(&round, "", &[]),
        Err(HostError::Rejected(_))
    ));
    let kept = host.query_watermarks();
    assert_eq!(kept.len(), 256);
    assert_eq!(kept.first().unwrap().state, "Rows");
    assert_eq!(kept.last().unwrap().state, "Rejected");
    assert!(!kept.last().unwrap().succeeded());
    assert_eq!(
        kept.iter().filter(|record| record.state == "Rows").count(),
        255
    );
    host.clear_query_watermarks();
    assert!(host.query_watermarks().is_empty());
    assert_eq!(
        host.sql_query(&round, LATEST, &[]).unwrap(),
        rendered_rows(&["stable"])
    );
    let after_clear = host.query_watermarks();
    assert_eq!(after_clear.len(), 1);
    assert_eq!(after_clear[0].state, "Rows");
    assert!(after_clear[0].succeeded() && after_clear[0].reached());

    // An unwired host records its NoArchive refusal as a tool watermark too.
    let unwired = ArchiveHost::unwired();
    assert_eq!(
        unwired.sql_query(&round, LATEST, &[]).unwrap_err(),
        HostError::NoArchive
    );
    let records = unwired.query_watermarks();
    assert_eq!(records.len(), 1);
    assert_eq!(
        (records[0].kind, records[0].state.as_str()),
        ("tool", "NoArchive")
    );
    assert!(!records[0].succeeded());
    host.close().unwrap();
}
