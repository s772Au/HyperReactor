#![cfg(feature = "sqlite")]
//! Dynamic SQL Programs: registration rights, version gates, isolated
//! scheduling, failure recovery and change signals.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    history::{
        Access, Archive, Consumer, Limits, Owner, Reject, SqlId, SqlRead, SqlRegistry, SqlState,
        SqlVersion, TriggerRef, Writer,
    },
    inference::Protocol,
    prompt::{Block, CachePoint, Feed, Kind, Sample},
    timing::Window,
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

const LATEST: &str =
    "SELECT json_extract(body,'$.content') FROM items ORDER BY cp DESC,pos DESC LIMIT 1";
const COUNT: &str = "SELECT count(*) FROM items";
const SUM_LATEST: &str =
    "SELECT sum(json_extract(body,'$.content')) FROM items WHERE cp = (SELECT max(cp) FROM items)";
const FEED: u32 = 7;

/// Host ACL backing the registry in these tests.
#[derive(Clone, Default)]
struct Grants(Arc<Mutex<HashSet<(Handle, Handle, Access)>>>);

impl Grants {
    fn allow(&self, who: Handle, target: Handle, access: Access) {
        self.0.lock().unwrap().insert((who, target, access));
    }
    fn deny(&self, who: Handle, target: Handle, access: Access) {
        self.0.lock().unwrap().remove(&(who, target, access));
    }
    fn acl(&self) -> impl Fn(Handle, Handle, Access) -> bool + Send + Sync + 'static {
        let grants = self.clone();
        move |who, target, access| grants.0.lock().unwrap().contains(&(who, target, access))
    }
}

fn cfg(source: Source, target: Target) -> Trigger {
    Trigger {
        source,
        target,
        expires_us: 1_000_000_000,
        max_fires: 4096.try_into().unwrap(),
        policy: None,
    }
}

fn root() -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role":"system","content":"stable"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap()
}

fn text_feed(id: u32) -> Feed {
    Feed {
        id,
        kind: Kind::Text,
        pre_roll_us: 0,
    }
}

fn say(text: &str) -> Vec<Value> {
    vec![json!({"role":"assistant","content":text})]
}

/// Two items whose sum overflows a 64-bit integer.
fn overflow() -> Vec<Value> {
    vec![
        json!({"role":"assistant","content":"9223372036854775807"}),
        json!({"role":"assistant","content":"9223372036854775807"}),
    ]
}

struct World {
    k: Kernel,
    writer: Writer,
    reg: SqlRegistry,
    grants: Grants,
    now: u64,
    /// LLM Trigger in slot 0, fed by external events.
    source: Handle,
    /// Signal-driven LLM Trigger in slot 1 with text Feed 7.
    reader: Handle,
    /// Program Trigger in slot 2 that may signal.
    sender: Handle,
}

impl World {
    fn new() -> Self {
        let mut k = Kernel::new(8);
        let source = Self::llm(&mut k, 0, Source::External, vec![]);
        let reader = Self::llm(
            &mut k,
            1,
            Source::Signal,
            vec![Block::Feed(text_feed(FEED))],
        );
        let sender = k
            .register_trigger(
                2,
                Rights::FIRE | Rights::SIGNAL | Rights::RUN,
                cfg(Source::External, Target::Program(7)),
            )
            .unwrap();
        let grants = Grants::default();
        let reg = SqlRegistry::with_acl(&k, grants.acl());
        Self {
            k,
            writer: Writer::start(Archive::open(":memory:").unwrap(), 256),
            reg,
            grants,
            now: 0,
            source,
            reader,
            sender,
        }
    }
    fn llm(k: &mut Kernel, slot: usize, source: Source, blocks: Vec<Block>) -> Handle {
        let h = k
            .register_trigger(slot, Rights::ALL, cfg(source, Target::Llm))
            .unwrap();
        assert!(k.bind_prompt(h, root(), blocks));
        h
    }
    fn add(&mut self, slot: usize, source: Source, blocks: Vec<Block>) -> Handle {
        Self::llm(&mut self.k, slot, source, blocks)
    }
    /// Retire `old` and register a new generation in the same slot.
    fn reincarnate(&mut self, slot: usize, old: Handle, blocks: Vec<Block>) -> Handle {
        assert!(self.k.revoke(None, old, Rights::ALL, |_, _, _| true));
        Self::llm(&mut self.k, slot, Source::External, blocks)
    }
    /// One successful round of `source`, without the archive.
    fn round(&mut self, source: Handle, delta: Vec<Value>) -> Arc<CachePoint> {
        self.now += 1000;
        let t = self
            .k
            .trigger(source, Event::External, self.now, || true)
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
    /// A round that also reaches the archive writer and the registry.
    fn commit(&mut self, source: Handle, delta: Vec<Value>) -> Arc<CachePoint> {
        let cp = self.round(source, delta);
        self.writer.enqueue(cp.clone()).unwrap();
        self.reg.observe(&cp);
        cp
    }
    /// One scheduling point: confirm archive visibility, then run due Programs.
    fn schedule(&mut self) -> Vec<SqlId> {
        self.writer.wait_visible().unwrap();
        self.reg.run_due(&self.k, &self.writer, self.now)
    }
    fn read(&self, id: SqlId) -> SqlRead {
        self.reg.read(&self.k, id, self.reader, text_feed(FEED))
    }
    fn ready(&self, id: SqlId) -> (String, SqlVersion) {
        match self.read(id) {
            SqlRead::Ready { text, version } => (text, version),
            other => panic!("not ready: {other:?}"),
        }
    }
    fn text_consumer(&self) -> [Consumer; 1] {
        [Consumer::text(TriggerRef::following(self.reader), FEED)]
    }
    /// A live Program turn of the sender Trigger.
    fn caller(&mut self) -> hyperreactor_kernel::Turn {
        self.now += 1000;
        self.k
            .trigger(self.sender, Event::External, self.now, || true)
            .unwrap()
    }
    /// Deliver pending change signals and return the consumers that were woken.
    fn signalled(
        &mut self,
        caller: &hyperreactor_kernel::Turn,
        route: impl Fn(Handle, Handle) -> bool,
        admit: bool,
    ) -> Vec<Handle> {
        let turns = self
            .reg
            .signal(&mut self.k, caller, self.now, route, || admit);
        turns
            .into_iter()
            .map(|t| {
                let source = t.source();
                self.k.finish(t, Decision::Renew);
                source
            })
            .collect()
    }
}

fn assert_no_record(reg: &SqlRegistry) {
    assert!(reg.is_empty());
    assert_eq!(reg.len(), 0);
    assert_eq!(reg.ids().count(), 0);
    assert!(reg.status(SqlId(1)).is_none());
}

#[test]
fn registration_checks_rights_query_and_limits_before_recording() {
    let mut w = World::new();
    let owner = Owner::Trigger(w.sender);
    let src = TriggerRef::following(w.source);
    let consumers = [Consumer::signal(TriggerRef::following(w.reader))];
    let text_consumers = [Consumer::text(TriggerRef::following(w.reader), FEED)];

    // No read right on the source.
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, owner),
        Err(Reject::SourceUnreadable)
    );
    assert_no_record(&w.reg);

    // Read right on the source, no right on the consumer.
    w.grants.allow(w.sender, w.source, Access::Read);
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, owner),
        Err(Reject::ConsumerDenied)
    );
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &text_consumers, owner),
        Err(Reject::ConsumerDenied)
    );
    // A text right does not cover a declared signal delivery.
    w.grants.allow(w.sender, w.reader, Access::Text);
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, owner),
        Err(Reject::ConsumerDenied)
    );
    // And a signal right does not cover a declared text injection.
    w.grants.allow(w.sender, w.reader, Access::Signal);
    w.grants.deny(w.sender, w.reader, Access::Text);
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &text_consumers, owner),
        Err(Reject::ConsumerDenied)
    );
    assert_no_record(&w.reg);

    // Not a read-only query, or outside the restricted surface.
    w.grants.allow(w.sender, w.reader, Access::Text);
    for sql in [
        "DELETE FROM items",
        "UPDATE items SET body='x'",
        "INSERT INTO items VALUES(1,0,'x')",
        "ATTACH ':memory:' AS other",
        "SELECT * FROM sqlite_master",
        "SELECT randomblob(42)",
    ] {
        assert!(
            matches!(
                w.reg.register(src, sql, 2, 0, &consumers, owner),
                Err(Reject::Query(_))
            ),
            "{sql}"
        );
        assert_no_record(&w.reg);
    }

    // Window, query and Program limits.
    let long = "x".repeat(8193);
    for (sql, window) in [(LATEST, 0), (LATEST, 65), (long.as_str(), 2)] {
        assert_eq!(
            w.reg.register(src, sql, window, 0, &consumers, owner),
            Err(Reject::Limit)
        );
        assert_no_record(&w.reg);
    }
    assert_eq!(
        w.reg.register(src, "", 2, 0, &consumers, owner),
        Err(Reject::Invalid)
    );
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &[], owner),
        Err(Reject::Invalid)
    );
    assert_no_record(&w.reg);

    // No rejected attempt consumed an id.
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, owner),
        Ok(SqlId(1))
    );
    assert_eq!(w.reg.len(), 1);
    assert_eq!(w.reg.ids().collect::<Vec<_>>(), vec![SqlId(1)]);
}

#[test]
fn a_registry_without_an_acl_denies_every_trigger_owner() {
    let mut w = World::new();
    w.reg = SqlRegistry::new(&w.k);
    let src = TriggerRef::following(w.source);
    let consumers = [Consumer::signal(TriggerRef::following(w.reader))];
    assert_eq!(
        w.reg
            .register(src, LATEST, 2, 0, &consumers, Owner::Trigger(w.sender)),
        Err(Reject::SourceUnreadable)
    );
    assert_no_record(&w.reg);
    // The host is the authorization root.
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, Owner::Host),
        Ok(SqlId(1))
    );
}

#[test]
fn program_count_is_capped_and_revoking_frees_a_slot() {
    let mut w = World::new();
    w.reg = SqlRegistry::with_limits(
        &w.k,
        w.grants.acl(),
        Limits {
            programs: 1,
            ..Limits::default()
        },
    );
    let src = TriggerRef::following(w.source);
    let consumers = [Consumer::signal(TriggerRef::following(w.reader))];
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, Owner::Host),
        Ok(SqlId(1))
    );
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, Owner::Host),
        Err(Reject::Limit)
    );
    assert_eq!(w.reg.ids().collect::<Vec<_>>(), vec![SqlId(1)]);
    assert!(w.reg.revoke(SqlId(1)));
    assert!(!w.reg.revoke(SqlId(1)));
    // Ids are never reused.
    assert_eq!(
        w.reg.register(src, LATEST, 2, 0, &consumers, Owner::Host),
        Ok(SqlId(2))
    );
}

#[test]
fn limits_can_only_be_tightened() {
    let mut w = World::new();
    let other = w.add(3, Source::Signal, vec![Block::Feed(text_feed(9))]);
    let mut loose = SqlRegistry::with_limits(
        &w.k,
        w.grants.acl(),
        Limits {
            window_max: 1000,
            programs: 1000,
            failures: 99,
            output_bytes: 1 << 30,
            ..Limits::default()
        },
    );
    assert_eq!(loose.limits(), Limits::MAX);
    assert_eq!(
        loose.register(
            TriggerRef::following(w.source),
            LATEST,
            65,
            0,
            &[Consumer::signal(TriggerRef::following(w.reader))],
            Owner::Host
        ),
        Err(Reject::Limit)
    );

    let mut tight = SqlRegistry::with_limits(
        &w.k,
        w.grants.acl(),
        Limits {
            consumers: 1,
            ..Limits::default()
        },
    );
    let two = [
        Consumer::signal(TriggerRef::following(w.reader)),
        Consumer::signal(TriggerRef::following(other)),
    ];
    assert_eq!(
        tight.register(
            TriggerRef::following(w.source),
            LATEST,
            2,
            0,
            &two,
            Owner::Host
        ),
        Err(Reject::Limit)
    );
    assert!(tight.is_empty());
}

#[test]
fn min_version_never_serves_an_older_value() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            2,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    let need = SqlRead::VersionInsufficient { have: 0, need: 2 };
    // The empty-window baseline is below the gate.
    assert_eq!(w.read(id), need);
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());

    w.commit(w.source, say("a"));
    w.schedule();
    // "a" exists but is one version short; the gate does not return it.
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 1, need: 2 }
    );
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());

    w.commit(w.source, say("b"));
    w.schedule();
    assert_eq!(
        w.ready(id),
        (
            r#"[["b"]]"#.to_owned(),
            SqlVersion {
                generation: 1,
                revision: 2
            }
        )
    );
    assert!(matches!(
        w.reg.sample(&w.k, id, w.reader, text_feed(FEED)),
        Some(Sample::Text(text)) if text == r#"[["b"]]"#
    ));
    // An unregistered reader, another Feed, or a non-text Feed is denied.
    assert_eq!(
        w.reg.read(&w.k, id, w.source, text_feed(FEED)),
        SqlRead::Denied
    );
    assert_eq!(
        w.reg.read(&w.k, id, w.reader, text_feed(8)),
        SqlRead::Denied
    );
    assert_eq!(
        w.reg.read(
            &w.k,
            id,
            w.reader,
            Feed {
                id: FEED,
                kind: Kind::Frames,
                pre_roll_us: 0
            }
        ),
        SqlRead::Denied
    );
    assert_eq!(
        w.reg.read(&w.k, SqlId(9), w.reader, text_feed(FEED)),
        SqlRead::Unknown
    );
}

#[test]
fn a_new_source_generation_restarts_versions_and_empties_the_window() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            COUNT,
            8,
            2,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.commit(w.source, say("b"));
    w.schedule();
    assert_eq!(
        w.ready(id),
        (
            "[[2]]".to_owned(),
            SqlVersion {
                generation: 1,
                revision: 2
            }
        )
    );

    // The slot is reused by a new Trigger instance.
    let next = w.reincarnate(0, w.source, vec![]);
    assert_ne!(next, w.source);
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.generation, s.revision), (2, 0));
    assert_eq!(
        s.version,
        Some(SqlVersion {
            generation: 2,
            revision: 0
        })
    );
    // Nothing of the old generation is served.
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 0, need: 2 }
    );

    w.commit(next, say("c"));
    w.schedule();
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 1, need: 2 }
    );
    w.commit(next, say("d"));
    w.schedule();
    // Two commits of the new generation, and only those two.
    assert_eq!(
        w.ready(id),
        (
            "[[2]]".to_owned(),
            SqlVersion {
                generation: 2,
                revision: 2
            }
        )
    );
}

#[test]
fn a_pinned_source_does_not_follow_a_new_generation() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::exact(w.source),
            LATEST,
            4,
            1,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.schedule();
    assert_eq!(w.ready(id).0, r#"[["a"]]"#);

    let next = w.reincarnate(0, w.source, vec![]);
    // Before the next scheduling point the published result is already stale.
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );
    w.commit(next, say("b"));
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!(s.state, SqlState::Disabled);
    assert!(s.disabled_reason.unwrap().contains("gone"));
    assert!(matches!(w.read(id), SqlRead::Disabled { .. }));
}

#[test]
fn a_generation_the_owner_cannot_read_suspends_the_program() {
    let mut w = World::new();
    w.grants.allow(w.sender, w.source, Access::Read);
    w.grants.allow(w.sender, w.reader, Access::Text);
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            0,
            &w.text_consumer(),
            Owner::Trigger(w.sender),
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.schedule();
    assert_eq!(w.ready(id).0, r#"[["a"]]"#);

    // Another Trigger takes the slot; the owner has no grant on it.
    let next = w.reincarnate(0, w.source, vec![]);
    let cp = w.round(next, say("b"));
    // Withheld at the commit path, and still withheld at the scheduling point.
    assert_eq!(w.reg.observe(&cp), 0);
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!(s.state, SqlState::Suspended);
    assert!(s.suspended_reason.unwrap().contains("not readable"));
    assert_eq!((s.generation, s.revision, s.pending), (1, 1, 0));
    assert_eq!(w.read(id), SqlRead::Denied);
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());

    // Granted read on the new generation, the Program follows it.
    w.grants.allow(w.sender, next, Access::Read);
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!(
        (s.state, s.generation, s.revision),
        (SqlState::Active, 2, 0)
    );
    assert_eq!(
        w.ready(id),
        (
            "[]".to_owned(),
            SqlVersion {
                generation: 2,
                revision: 0
            }
        )
    );
    w.commit(next, say("c"));
    w.schedule();
    assert_eq!(
        w.ready(id),
        (
            r#"[["c"]]"#.to_owned(),
            SqlVersion {
                generation: 2,
                revision: 1
            }
        )
    );
}

#[test]
fn withdrawing_the_source_read_right_stops_ingestion_and_reads() {
    let mut w = World::new();
    w.grants.allow(w.sender, w.source, Access::Read);
    w.grants.allow(w.sender, w.reader, Access::Text);
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            8,
            1,
            &w.text_consumer(),
            Owner::Trigger(w.sender),
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.schedule();
    assert_eq!(w.ready(id).0, r#"[["a"]]"#);

    // One commit is recorded, then the right is withdrawn before the
    // scheduling point that would have taken it in.
    w.commit(w.source, say("b"));
    w.grants.deny(w.sender, w.source, Access::Read);
    assert!(w.schedule().is_empty());
    let s = w.reg.status(id).unwrap();
    assert_eq!(s.state, SqlState::Suspended);
    assert_eq!(
        s.suspended_reason.as_deref(),
        Some("source read right withdrawn")
    );
    assert_eq!((s.revision, s.pending, s.runs), (1, 1, 1));
    assert_eq!(w.read(id), SqlRead::Denied);
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());

    // The commit path withholds new commits as well.
    let cp = w.round(w.source, say("c"));
    assert_eq!(w.reg.observe(&cp), 0);
    assert_eq!(w.reg.status(id).unwrap().pending, 1);

    // The right comes back: the recorded commit is taken in, the withheld
    // one never is.
    w.grants.allow(w.sender, w.source, Access::Read);
    assert_eq!(w.schedule(), vec![id]);
    let s = w.reg.status(id).unwrap();
    assert_eq!(s.state, SqlState::Active);
    assert_eq!(s.suspended_reason, None);
    assert_eq!((s.revision, s.pending), (2, 0));
    assert_eq!(
        w.ready(id),
        (
            r#"[["b"]]"#.to_owned(),
            SqlVersion {
                generation: 1,
                revision: 2
            }
        )
    );
}

#[test]
fn a_result_of_an_ended_generation_is_stale_before_the_next_scheduling_point() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    let signalled = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            0,
            &[Consumer::signal(TriggerRef::following(w.reader))],
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.schedule();
    assert_eq!(w.ready(id).0, r#"[["a"]]"#);
    let caller = w.caller();
    assert_eq!(w.signalled(&caller, |_, _| true, true), vec![w.reader]);

    // The slot changes generation; no scheduling point has run yet.
    let next = w.reincarnate(0, w.source, vec![]);
    let stale = SqlRead::VersionInsufficient { have: 0, need: 1 };
    assert_eq!(w.read(id), stale);
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());
    w.commit(next, say("b"));
    assert_eq!(w.read(id), stale);
    // The old generation's result is not announced either.
    assert!(w.signalled(&caller, |_, _| true, true).is_empty());

    // The scheduling point rebases to the new generation.
    w.schedule();
    assert_eq!(
        w.ready(id),
        (
            r#"[["b"]]"#.to_owned(),
            SqlVersion {
                generation: 2,
                revision: 1
            }
        )
    );
    assert_eq!(w.signalled(&caller, |_, _| true, true), vec![w.reader]);
    w.commit(next, say("c"));
    w.schedule();
    assert_eq!(
        w.ready(id),
        (
            r#"[["c"]]"#.to_owned(),
            SqlVersion {
                generation: 2,
                revision: 2
            }
        )
    );
    assert_eq!(w.reg.status(signalled).unwrap().generation, 2);
    w.k.fail(caller);
}

#[test]
fn references_to_another_kernel_are_rejected() {
    let mut w = World::new();
    let mut other = Kernel::new(1);
    let foreign = other
        .register_trigger(0, Rights::ALL, cfg(Source::External, Target::Llm))
        .unwrap();
    let src = TriggerRef::following(w.source);
    let consumers = w.text_consumer();
    assert_eq!(
        w.reg.register(
            TriggerRef::following(foreign),
            LATEST,
            2,
            0,
            &consumers,
            Owner::Host
        ),
        Err(Reject::Invalid)
    );
    assert_eq!(
        w.reg.register(
            src,
            LATEST,
            2,
            0,
            &[Consumer::text(TriggerRef::following(foreign), 3)],
            Owner::Host
        ),
        Err(Reject::Invalid)
    );
    assert_eq!(
        w.reg
            .register(src, LATEST, 2, 0, &consumers, Owner::Trigger(foreign)),
        Err(Reject::Invalid)
    );
    assert_no_record(&w.reg);

    let id = w
        .reg
        .register(src, LATEST, 2, 0, &consumers, Owner::Host)
        .unwrap();
    assert_eq!(
        w.reg
            .rebind(Owner::Host, id, TriggerRef::following(foreign)),
        Err(Reject::Invalid)
    );
    assert_eq!(w.reg.status(id).unwrap().source, src);
}

#[test]
fn rebinding_the_source_restarts_versions_and_needs_the_read_right() {
    let mut w = World::new();
    let other = w.add(3, Source::External, vec![]);
    w.grants.allow(w.sender, w.source, Access::Read);
    w.grants.allow(w.sender, w.reader, Access::Text);
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            1,
            &w.text_consumer(),
            Owner::Trigger(w.sender),
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.schedule();
    assert_eq!(w.ready(id).0, r#"[["a"]]"#);

    // No read right on the new source: refused, and the Program is untouched.
    assert_eq!(
        w.reg
            .rebind(Owner::Trigger(w.sender), id, TriggerRef::following(other)),
        Err(Reject::SourceUnreadable)
    );
    assert_eq!(
        w.reg.status(id).unwrap().source,
        TriggerRef::following(w.source)
    );
    w.commit(other, say("x"));
    w.schedule();
    assert_eq!(w.ready(id).0, r#"[["a"]]"#);

    w.grants.allow(w.sender, other, Access::Read);
    assert!(
        w.reg
            .rebind(Owner::Trigger(w.sender), id, TriggerRef::following(other))
            .is_ok()
    );
    // The old value is gone at once; versions restart.
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );
    w.schedule();
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );
    w.commit(other, say("y"));
    w.schedule();
    assert_eq!(
        w.ready(id),
        (
            r#"[["y"]]"#.to_owned(),
            SqlVersion {
                generation: 1,
                revision: 1
            }
        )
    );
    // Only an owner may rebind.
    assert_eq!(
        w.reg.rebind(
            Owner::Trigger(w.reader),
            id,
            TriggerRef::following(w.source)
        ),
        Err(Reject::NotOwner)
    );
}

#[test]
fn programs_cannot_see_each_other() {
    let mut w = World::new();
    let other = w.add(3, Source::External, vec![]);
    let a = w
        .reg
        .register(
            TriggerRef::following(w.source),
            COUNT,
            4,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    let b = w
        .reg
        .register(
            TriggerRef::following(other),
            COUNT,
            4,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    // Same source, same query, different windows: budgets are per Program.
    let narrow = w
        .reg
        .register(
            TriggerRef::following(w.source),
            COUNT,
            1,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("a"));
    w.commit(w.source, say("b"));
    w.commit(other, say("x"));
    w.schedule();
    assert_eq!(w.ready(a).0, "[[2]]");
    assert_eq!(w.ready(b).0, "[[1]]");
    assert_eq!(w.ready(narrow).0, "[[1]]");
    // A Program's query cannot reach another window, the archive or the disk.
    for sql in [
        "ATTACH ':memory:' AS other",
        "SELECT * FROM sqlite_master",
        "SELECT * FROM payloads",
    ] {
        assert!(
            matches!(
                w.reg.register(
                    TriggerRef::following(w.source),
                    sql,
                    4,
                    0,
                    &w.text_consumer(),
                    Owner::Host
                ),
                Err(Reject::Query(_))
            ),
            "{sql}"
        );
    }
}

#[test]
fn the_window_keeps_only_the_latest_commits() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            "SELECT min(cp), max(cp), count(*) FROM items",
            2,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    for text in ["a", "b", "c"] {
        w.commit(w.source, say(text));
    }
    w.schedule();
    // Revisions 2 and 3 only.
    assert_eq!(w.ready(id).0, "[[2,3,2]]");
    assert_eq!(w.reg.status(id).unwrap().revision, 3);
}

#[test]
fn the_window_holds_only_commits_the_archive_confirms() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            1,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    // A commit the archive was never given: recorded, never confirmed.
    let cp = w.round(w.source, say("ghost"));
    w.reg.observe(&cp);
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.revision, s.pending, s.runs), (0, 1, 0));
    assert_eq!(
        w.read(id),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );

    // Once the writer has committed it, the same commit enters the window.
    w.writer.enqueue(cp).unwrap();
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.revision, s.pending, s.runs), (1, 0, 1));
    assert_eq!(
        w.ready(id),
        (
            r#"[["ghost"]]"#.to_owned(),
            SqlVersion {
                generation: 1,
                revision: 1
            }
        )
    );
}

#[test]
fn updates_coalesce_into_one_query_and_the_backlog_is_bounded() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            COUNT,
            4,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    for _ in 0..3 {
        w.commit(w.source, say("x"));
    }
    // The commit path ran no query.
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.pending, s.runs, s.revision), (3, 0, 0));
    assert_eq!(
        w.read(id),
        SqlRead::Ready {
            text: "[[0]]".to_owned(),
            version: SqlVersion {
                generation: 1,
                revision: 0
            }
        }
    );
    // One scheduling point, one query, the latest version.
    assert_eq!(w.schedule(), vec![id]);
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.pending, s.runs, s.revision), (0, 1, 3));
    assert_eq!(w.ready(id).0, "[[3]]");

    // An idle scheduling point runs nothing.
    assert!(w.schedule().is_empty());
    assert_eq!(w.reg.status(id).unwrap().runs, 1);

    // More commits than the backlog bound: the oldest pending ones are dropped.
    for _ in 0..70 {
        w.commit(w.source, say("y"));
    }
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.pending, s.dropped), (64, 6));
    assert_eq!(w.schedule(), vec![id]);
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.pending, s.runs, s.revision), (0, 2, 67));
    // Every applied commit is still in the window order; the window is 4.
    assert_eq!(w.ready(id).0, "[[4]]");
}

#[test]
fn budgets_fail_without_leaking_partial_results() {
    let mut w = World::new();
    let wide = w
        .reg
        .register(
            TriggerRef::following(w.source),
            "SELECT body FROM items",
            1,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    let slow = w
        .reg
        .register(
            TriggerRef::following(w.source),
            "SELECT count(*) FROM items a, items b, items c",
            1,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("small"));
    w.schedule();
    let small = w.ready(wide).0;
    assert!(small.contains("small"));
    let baseline = w.ready(slow).0;

    // Output budget: the commit fits the window, its result does not fit.
    w.commit(
        w.source,
        vec![json!({"role":"assistant","content":"x".repeat(20_000)})],
    );
    w.schedule();
    let s = w.reg.status(wide).unwrap();
    assert_eq!((s.failures, s.rejected, s.runs), (1, 0, 2));
    assert_eq!(s.last_error.as_deref(), Some("budget exceeded"));
    assert_eq!(
        s.version,
        Some(SqlVersion {
            generation: 1,
            revision: 1
        })
    );
    // The retained result, never a truncated or partial one.
    assert_eq!(w.ready(wide).0, small);

    // Step budget: 256 items make the three-way join exceed the VM step limit.
    w.commit(
        w.source,
        (0..256).flat_map(|i| say(&i.to_string())).collect(),
    );
    w.schedule();
    let s = w.reg.status(slow).unwrap();
    assert_eq!((s.failures, s.runs), (1, 3));
    assert!(
        s.last_error
            .as_deref()
            .is_some_and(|e| e.contains("interrupted")),
        "{:?}",
        s.last_error
    );
    assert_eq!(w.ready(slow).0, baseline);
    assert_eq!(
        w.reg.status(slow).unwrap().version,
        Some(SqlVersion {
            generation: 1,
            revision: 2
        })
    );
}

#[test]
fn rejected_commits_do_not_count_as_failed_queries() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            COUNT,
            4,
            0,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    // One item over the per-commit limit, four times: the query never ran and
    // never failed.
    for _ in 0..4 {
        w.commit(
            w.source,
            (0..257).flat_map(|i| say(&i.to_string())).collect(),
        );
        w.schedule();
    }
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.failures, s.rejected, s.runs, s.revision), (0, 4, 0, 0));
    assert_eq!(s.state, SqlState::Active);
    assert_eq!(s.last_error, None);
    assert_eq!(s.last_rejection.as_deref(), Some("budget exceeded"));
    assert_eq!(w.ready(id).0, "[[0]]");

    // An over-limit commit and a good one in the same pass: the query
    // succeeds, so nothing counts as a failure.
    w.commit(
        w.source,
        (0..257).flat_map(|i| say(&i.to_string())).collect(),
    );
    w.commit(w.source, say("x"));
    assert_eq!(w.schedule(), vec![id]);
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.failures, s.rejected, s.runs, s.revision), (0, 5, 1, 1));
    assert_eq!(s.state, SqlState::Active);
    assert_eq!(w.ready(id).0, "[[1]]");
}

#[test]
fn a_failed_query_keeps_its_result_and_recovers_on_the_next_commit() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            SUM_LATEST,
            2,
            1,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("1"));
    w.schedule();
    assert_eq!(w.ready(id).0, "[[1]]");

    // The latest commit overflows the sum: the query fails.
    w.commit(w.source, overflow());
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.failures, s.runs, s.revision), (1, 2, 2));
    assert!(s.last_error.is_some());
    assert_eq!(
        s.version,
        Some(SqlVersion {
            generation: 1,
            revision: 1
        })
    );
    assert_eq!(w.ready(id).0, "[[1]]");

    // No busy retry: another scheduling point without a commit runs nothing.
    assert!(w.schedule().is_empty());
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.failures, s.runs), (1, 2));

    // The next commit retries, and succeeds.
    w.commit(w.source, say("2"));
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.failures, s.runs), (0, 3));
    assert_eq!(s.last_error, None);
    assert_eq!(w.ready(id).0, "[[2]]");
}

#[test]
fn repeated_failures_disable_the_program_with_a_reason() {
    let mut w = World::new();
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            SUM_LATEST,
            2,
            1,
            &w.text_consumer(),
            Owner::Host,
        )
        .unwrap();
    w.commit(w.source, say("1"));
    w.schedule();
    for expected in 1..=3 {
        w.commit(w.source, overflow());
        w.schedule();
        let s = w.reg.status(id).unwrap();
        assert_eq!(s.failures, expected);
        let state = if expected < 3 {
            SqlState::Active
        } else {
            SqlState::Disabled
        };
        assert_eq!(s.state, state);
        if expected < 3 {
            // The last successful result is still served.
            assert_eq!(w.ready(id).0, "[[1]]");
        }
    }
    // The limit is three consecutive failed queries.
    let s = w.reg.status(id).unwrap();
    assert_eq!(s.state, SqlState::Disabled);
    let reason = s.disabled_reason.unwrap();
    assert!(reason.contains("3 consecutive failed queries"), "{reason}");
    assert!(matches!(w.read(id), SqlRead::Disabled { .. }));
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());

    // A disabled Program stops reading its source and stops querying.
    let runs = w.reg.status(id).unwrap().runs;
    w.commit(w.source, say("2"));
    w.schedule();
    let s = w.reg.status(id).unwrap();
    assert_eq!((s.runs, s.pending, s.revision), (runs, 0, 4));
    assert_eq!(
        w.reg
            .rebind(Owner::Host, id, TriggerRef::following(w.source)),
        Err(Reject::Disabled)
    );
}

#[test]
fn only_authorized_consumers_are_signalled_and_only_on_change() {
    let mut w = World::new();
    // Slot 3 is event-driven: the kernel never signals it.
    let event_reader = w.add(3, Source::External, vec![Block::Feed(text_feed(9))]);
    // Slot 4 is signal-driven, but the host route refuses it.
    let routed_out = w.add(4, Source::Signal, vec![Block::Feed(text_feed(9))]);
    // Slot 5 reads the result as text only.
    let text_only = w.add(5, Source::Signal, vec![Block::Feed(text_feed(9))]);
    w.grants.allow(w.sender, w.source, Access::Read);
    for target in [w.reader, event_reader, routed_out] {
        w.grants.allow(w.sender, target, Access::Signal);
    }
    w.grants.allow(w.sender, text_only, Access::Text);
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            1,
            &[
                Consumer::signal(TriggerRef::following(w.reader)),
                Consumer::signal(TriggerRef::following(event_reader)),
                Consumer::signal(TriggerRef::following(routed_out)),
                Consumer::text(TriggerRef::following(text_only), 9),
            ],
            Owner::Trigger(w.sender),
        )
        .unwrap();
    let caller = w.caller();
    let sender = w.sender;
    let route = move |from: Handle, to: Handle| from == sender && to != routed_out;

    // The baseline is not a change.
    assert!(w.signalled(&caller, route, true).is_empty());

    w.commit(w.source, say("a"));
    w.schedule();
    assert_eq!(w.signalled(&caller, route, true), vec![w.reader]);
    // The same result again: no signal.
    w.commit(w.source, say("a"));
    w.schedule();
    assert!(w.signalled(&caller, route, true).is_empty());

    // A refused delivery keeps the change; the next one coalesces into it.
    w.commit(w.source, say("b"));
    w.schedule();
    assert!(w.signalled(&caller, route, false).is_empty());
    w.commit(w.source, say("c"));
    w.schedule();
    assert_eq!(w.signalled(&caller, route, true), vec![w.reader]);
    assert!(w.signalled(&caller, route, true).is_empty());

    // The text-only consumer reads the same result without any signal.
    assert_eq!(
        w.reg.read(&w.k, id, text_only, text_feed(9)),
        SqlRead::Ready {
            text: r#"[["c"]]"#.to_owned(),
            version: SqlVersion {
                generation: 1,
                revision: 4
            }
        }
    );
    // A signalled consumer that did not declare a text Feed cannot read it.
    assert_eq!(
        w.reg.read(&w.k, id, w.reader, text_feed(FEED)),
        SqlRead::Denied
    );

    // The owner lost its signal right on the reader: no further delivery.
    w.grants.deny(w.sender, w.reader, Access::Signal);
    w.commit(w.source, say("d"));
    w.schedule();
    assert!(w.signalled(&caller, route, true).is_empty());
    // Losing the text right closes the text path too.
    w.grants.deny(w.sender, text_only, Access::Text);
    assert_eq!(
        w.reg.read(&w.k, id, text_only, text_feed(9)),
        SqlRead::Denied
    );
    w.k.fail(caller);
}

#[test]
fn a_program_is_signalled_only_by_its_owner() {
    let mut w = World::new();
    w.grants.allow(w.sender, w.source, Access::Read);
    w.grants.allow(w.sender, w.reader, Access::Signal);
    w.grants.allow(w.reader, w.source, Access::Read);
    w.grants.allow(w.reader, w.reader, Access::Signal);
    let mine = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            1,
            &[Consumer::signal(TriggerRef::following(w.reader))],
            Owner::Trigger(w.sender),
        )
        .unwrap();
    let theirs = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            1,
            &[Consumer::signal(TriggerRef::following(w.reader))],
            Owner::Trigger(w.reader),
        )
        .unwrap();
    let caller = w.caller();
    w.commit(w.source, say("a"));
    w.schedule();
    // Only the caller's own Program is delivered.
    assert_eq!(w.signalled(&caller, |_, _| true, true), vec![w.reader]);
    assert!(w.reg.status(mine).unwrap().version.is_some());
    assert_eq!(
        w.reg.status(theirs).unwrap().version,
        w.reg.status(mine).unwrap().version
    );
    w.k.fail(caller);
}

#[test]
fn revoking_removes_the_registration() {
    let mut w = World::new();
    w.grants.allow(w.sender, w.source, Access::Read);
    w.grants.allow(w.sender, w.reader, Access::Text);
    let id = w
        .reg
        .register(
            TriggerRef::following(w.source),
            LATEST,
            4,
            0,
            &w.text_consumer(),
            Owner::Trigger(w.sender),
        )
        .unwrap();
    assert_eq!(
        w.reg.revoke_as(Owner::Trigger(w.reader), id),
        Err(Reject::NotOwner)
    );
    assert_eq!(w.reg.revoke_as(Owner::Trigger(w.sender), id), Ok(()));
    assert!(w.reg.is_empty());
    assert!(w.reg.status(id).is_none());
    assert_eq!(w.read(id), SqlRead::Unknown);
    assert!(w.reg.sample(&w.k, id, w.reader, text_feed(FEED)).is_none());
    // Commits of the source no longer reach anything.
    w.commit(w.source, say("a"));
    w.schedule();
    assert!(w.reg.is_empty());
    assert_eq!(w.reg.revoke_as(Owner::Host, id), Err(Reject::Unknown));
}
