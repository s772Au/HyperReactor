#![cfg(feature = "sqlite")]
//! Host-level checks for the opt-in, Host-owned dynamic SQL registry core.
//!
//! Phase 1 only reads a source Trigger's archived commit window through the
//! explicit `Host::sql_*` API. There is no model/configuration registration
//! path, no SQL-block rendering and no registry signal delivery yet: those
//! contracts are deliberately still unimplemented and fail closed.
//!
//! `Host::sql_register` takes any `TriggerRef` and does not inspect `follows()`:
//! `TriggerRef::exact` is public and accepted: a pinned generation retired
//! through `Host::kernel_mut().revoke` disables the Program at the next
//! scheduling point, while a following source waits through an empty slot and
//! rebases on the next generation (both covered below). `Suspended`/read-right
//! withdrawal needs a non-Host owner ACL that phase 1's `Owner::Host` surface
//! does not expose, so it is not reachable through these tests.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind},
    },
    history::{Consumer, Owner, Reject, SqlId, SqlRead, SqlState, TriggerRef},
    host::{
        Host, HostDeps, ManualClock,
        config::{HostConfig, SqlProgramConfig},
        testing::RecordingDevice,
    },
    obs::EventKind,
    prompt::{Feed, Kind, SIGNAL_FEED_ID_OFFSET},
    transport::{
        TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;

fn model_trigger(channel: &str, blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = blocks;
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn text_trigger(channel: &str) -> TriggerConfig {
    model_trigger(
        channel,
        vec![BlockSpec {
            kind: BlockKind::Text,
            text: "look".to_owned(),
            ..Default::default()
        }],
    )
}

/// A model Trigger whose single `sql` block gives it one real text Feed. Its
/// static program is never fired; the Feed is only the authorized channel for
/// `Host::sql_read` in these tests.
fn sql_reader_trigger(channel: &str) -> TriggerConfig {
    model_trigger(
        channel,
        vec![BlockSpec {
            kind: BlockKind::Sql,
            source: Some("sql:probe".to_owned()),
            ..Default::default()
        }],
    )
}

fn signal_reader_trigger(channel: &str) -> TriggerConfig {
    model_trigger(
        channel,
        vec![BlockSpec {
            kind: BlockKind::Sql,
            source: Some("signal".to_owned()),
            ..Default::default()
        }],
    )
}

fn successful_script(text: &str) -> Vec<Step> {
    vec![
        Step::Event(TransportEvent::TextDelta(text.to_owned())),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]
}

struct World {
    host: Host,
    now: u64,
    transport: ScriptedTransport,
}

impl World {
    fn new(transport: ScriptedTransport) -> Self {
        Self::with_config(HostConfig::default(), transport)
    }

    fn with_config(mut config: HostConfig, transport: ScriptedTransport) -> Self {
        config.tools.enabled = false;
        config.concurrency.slots = 16;
        config.security.policy = open_policy();
        // A static program keeps the existing `sql:probe` block shape valid
        // without using it as the source of the registry's window.
        if !config.sql_programs.programs.contains_key("probe") {
            config.sql_programs.programs.insert(
                "probe".to_owned(),
                SqlProgramConfig {
                    query: "SELECT 1 AS v".to_owned(),
                    bindings: Vec::new(),
                    nodes: None,
                },
            );
        }
        let observed = transport.clone();
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(NOW));
        deps.model = Some(Arc::new(transport));
        Self {
            host: Host::new(config, deps),
            now: NOW,
            transport: observed,
        }
    }

    fn step(&mut self, advance_us: u64) {
        self.now = self.now.saturating_add(advance_us);
        self.host.step(self.now);
    }

    /// Step until the scripted model has sent `requests` requests and no
    /// model round is live. Unlike `settle` this deliberately does not wait
    /// for the archive writer, so it also works while a test holds its lock.
    fn wait_request_done(&mut self, requests: usize) -> bool {
        for _ in 0..20_000 {
            self.step(1_000);
            if self.transport.requests().len() >= requests
                && self.host.rounds().is_empty()
                && self.host.llm_rounds().is_empty()
            {
                return true;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        false
    }

    /// Step only until all rounds are idle; do not wait for archive writes.
    fn wait_rounds_done(&mut self) -> bool {
        for _ in 0..20_000 {
            self.step(1_000);
            if self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                return true;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        false
    }

    fn wait_writer_failed(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.host.archive().writer_failed() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Same bounded settle loop as the existing Host integration harnesses:
    /// wait for no live rounds and a writable/ready archive, then take one
    /// extra pass so a scheduling-point SQL run can observe the commit.
    fn settle(&mut self) {
        for _ in 0..40_000 {
            self.step(1_000);
            let rounds_idle = self.host.rounds().is_empty() && self.host.llm_rounds().is_empty();
            let archive_ready =
                !self.host.archive().is_wired() || self.host.archive().writes_ready();
            if rounds_idle && archive_ready {
                self.step(1_000);
                if self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        panic!("world did not settle");
    }

    fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), self.now)
            .expect("register trigger")
    }

    fn deliver(&mut self, channel: &str) {
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
    }
}

fn first_feed(host: &Host, handle: Handle) -> Feed {
    host.kernel()
        .feeds(handle)
        .expect("registered model trigger has a recipe")
        .next()
        .expect("reader trigger has a feed")
}

fn read_ready_text(host: &Host, id: SqlId, consumer: Handle, feed: Feed) -> String {
    match host.sql_read(id, consumer, feed) {
        SqlRead::Ready { text, .. } => text,
        other => panic!("expected Ready, got {other:?}"),
    }
}

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

fn temp_db(tag: &str) -> PathBuf {
    let id = NEXT_DB.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "hyperreactor-sql-registry-host-{}-{tag}-{id}.sqlite",
        std::process::id()
    ))
}

fn cleanup_db(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{}", path.to_string_lossy(), suffix));
    }
}

fn wait_writer_ready_without_step(host: &Host) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if host.archive().writes_ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A durable Host whose archive writer is blocked on a second SQLite
/// connection's write lock. The program is registered over `source` and
/// starts from the empty-window baseline `[[0]]`.
struct LockedWorld {
    world: World,
    lock: Option<rusqlite::Connection>,
    db: PathBuf,
    id: SqlId,
    reader: Handle,
    feed: Feed,
}

impl LockedWorld {
    fn new(tag: &str, transport: ScriptedTransport) -> Self {
        let db = temp_db(tag);
        let mut config = HostConfig::default();
        config.archive.path = Some(db.to_string_lossy().into_owned());
        let mut world = World::with_config(config, transport);
        let source = world.register(0, text_trigger("source"));
        let reader = world.register(1, sql_reader_trigger("reader"));
        let feed = first_feed(&world.host, reader);
        let id = world
            .host
            .sql_register(
                TriggerRef::following(source),
                "SELECT count(*) FROM checkpoints",
                8,
                0,
                &[Consumer::text(TriggerRef::following(reader), feed.id)],
            )
            .expect("register Host-owned reader");
        assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
        assert!(
            wait_writer_ready_without_step(&world.host),
            "initial archive work settles before the lock is taken"
        );
        let lock = rusqlite::Connection::open(&db).expect("open lock connection");
        lock.execute_batch("BEGIN IMMEDIATE")
            .expect("hold the archive write lock");
        Self {
            world,
            lock: Some(lock),
            db,
            id,
            reader,
            feed,
        }
    }

    fn release_lock_and_wait_visible(&mut self) {
        if let Some(lock) = self.lock.take() {
            lock.execute_batch("ROLLBACK").expect("release write lock");
            drop(lock);
        }
        assert!(
            wait_writer_ready_without_step(&self.world.host),
            "the blocked writer commits after the lock is released"
        );
    }

    fn finish(self) {
        let Self {
            world, lock, db, ..
        } = self;
        drop(lock);
        drop(world);
        cleanup_db(&db);
    }
}

#[test]
fn host_sql_registration_is_host_owned_restricted_and_rejects_signals() {
    let mut world = World::new(ScriptedTransport::new(Vec::new()));
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let signal_reader = world.register(2, signal_reader_trigger("signal-reader"));
    let feed = first_feed(&world.host, reader);
    let signal_feed = first_feed(&world.host, signal_reader);
    assert_eq!(signal_feed.kind, Kind::Text);
    assert_ne!(
        signal_feed.id & SIGNAL_FEED_ID_OFFSET,
        0,
        "a signal-source sql block has an offset Text Feed"
    );
    let source_ref = TriggerRef::following(source);
    let reader_ref = TriggerRef::following(reader);

    // Before the explicit opt-in every registry operation is a no-op/Unknown:
    // no registry exists merely because a Host was constructed.
    assert_eq!(world.host.sql_status(SqlId(1)), None);
    assert!(!world.host.sql_revoke(SqlId(1)));
    assert_eq!(
        world.host.sql_rebind(SqlId(1), source_ref),
        Err(Reject::Unknown)
    );
    assert_eq!(
        world.host.sql_read(SqlId(1), reader, feed),
        SqlRead::Unknown
    );

    // Phase 1 has no signal caller/named-signal contract. Refuse before the
    // registry is created or any id is consumed, for both signal-only and
    // signal+text consumers.
    for consumers in [
        vec![Consumer::signal(reader_ref)],
        vec![Consumer::both(reader_ref, feed.id)],
    ] {
        assert_eq!(
            world
                .host
                .sql_register(source_ref, "SELECT count(*) FROM items", 4, 0, &consumers),
            Err(Reject::Invalid)
        );
        assert_eq!(world.host.sql_status(SqlId(1)), None);
    }

    // A signal-source sql block's Feed is Kind::Text with the offset bit. The
    // Host preflight refuses it before creating a registry or consuming id 1.
    let offset_consumers = [Consumer::text(
        TriggerRef::following(signal_reader),
        signal_feed.id,
    )];
    assert_eq!(
        world.host.sql_register(
            source_ref,
            "SELECT count(*) FROM items",
            4,
            0,
            &offset_consumers,
        ),
        Err(Reject::Invalid)
    );
    assert_eq!(world.host.sql_status(SqlId(1)), None);

    // The shared limited_select surface rejects writes/ATTACH/system tables
    // and non-whitelisted functions before anything is recorded.
    for query in [
        "DELETE FROM items",
        "UPDATE items SET body='x'",
        "INSERT INTO items VALUES(1,0,'x')",
        "ATTACH ':memory:' AS other",
        "SELECT * FROM sqlite_master",
        "SELECT randomblob(42)",
    ] {
        let consumers = [Consumer::text(reader_ref, feed.id)];
        assert!(
            matches!(
                world.host.sql_register(source_ref, query, 4, 0, &consumers),
                Err(Reject::Query(_))
            ),
            "{query}"
        );
        assert_eq!(world.host.sql_status(SqlId(1)), None, "{query}");
    }

    let consumers = [Consumer::text(reader_ref, feed.id)];
    assert_eq!(
        world.host.sql_register(
            source_ref,
            "SELECT count(*) FROM checkpoints",
            0,
            0,
            &consumers
        ),
        Err(Reject::Limit)
    );
    assert_eq!(world.host.sql_status(SqlId(1)), None);

    // The first valid registration takes id 1. Ownership is Host by API
    // construction; non-Host owners cannot be expressed by this surface.
    let id = world
        .host
        .sql_register(
            source_ref,
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &consumers,
        )
        .expect("valid Host-owned registration");
    assert_eq!(id, SqlId(1));
    let status = world.host.sql_status(id).expect("status");
    assert_eq!(status.owner, Owner::Host);
    assert_eq!(status.source, source_ref);
    assert_eq!(status.state, SqlState::Active);
    assert_eq!(status.revision, 0);
    assert_eq!(status.runs, 0);
    assert_eq!(status.pending, 0);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    // A read is valid only for the registered consumer handle + text feed;
    // neither the source Trigger nor another feed id is authorized.
    assert_eq!(
        world.host.sql_read(
            id,
            reader,
            Feed {
                id: feed.id + 1,
                ..feed
            }
        ),
        SqlRead::Denied
    );
    assert_eq!(world.host.sql_read(id, source, feed), SqlRead::Denied);
    // An offset Text Feed is never a valid phase-1 disclosure, even for the
    // registered consumer handle or a real signal-source sql-block Feed.
    assert_eq!(
        world.host.sql_read(
            id,
            reader,
            Feed {
                id: feed.id | SIGNAL_FEED_ID_OFFSET,
                ..feed
            }
        ),
        SqlRead::Denied
    );
    assert_eq!(
        world.host.sql_read(id, signal_reader, signal_feed),
        SqlRead::Denied
    );

    // A refused registration never consumes an id; revoke drops the record.
    assert!(world.host.sql_revoke(id));
    assert!(!world.host.sql_revoke(id));
    assert_eq!(world.host.sql_status(id), None);
    assert_eq!(world.host.sql_read(id, reader, feed), SqlRead::Unknown);
    let id2 = world
        .host
        .sql_register(
            source_ref,
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &consumers,
        )
        .expect("registration after revoke");
    assert_eq!(id2, SqlId(2), "ids are never reused");
}

#[test]
fn host_sql_observes_only_successful_commits_and_runs_at_a_scheduling_point() {
    let transport = ScriptedTransport::new(vec![
        vec![Step::Event(TransportEvent::Failed {
            error: "test: round did not commit".to_owned(),
        })],
        successful_script("alpha"),
    ]);
    let mut world = World::new(transport);
    let failed_source = world.register(0, text_trigger("failed"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let ok_source = world.register(2, text_trigger("ok"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(ok_source),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("valid registration");
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    world.deliver("failed");
    world.settle();
    let after_failed = world
        .host
        .sql_status(id)
        .expect("status after failed round");
    assert_eq!(
        (
            after_failed.pending,
            after_failed.runs,
            after_failed.revision
        ),
        (0, 0, 0),
        "an aborted model round is not observed and runs no query"
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    world.deliver("ok");
    world.settle();
    let status = world.host.sql_status(id).expect("status after commit");
    assert_eq!(status.revision, 1);
    assert_eq!(status.pending, 0);
    assert!(
        status.runs >= 1,
        "the scheduling point must evaluate the dirty window"
    );
    assert_eq!(status.version.expect("version").revision, 1);
    let ready = read_ready_text(&world.host, id, reader, feed);
    assert_eq!(
        ready, "[[1]]",
        "failed trigger {failed_source:?} contributed no commit"
    );
    // The last run is stamped with a host scheduling instant, never a commit
    // callback or an external query.
    assert!(status.last_run_us.is_some());
}

#[test]
fn host_sql_min_version_never_serves_an_old_result() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            8,
            2,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("valid registration");
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 0, need: 2 }
    );

    world.deliver("source");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 1);
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 1, need: 2 },
        "revision 1 is below the consumer's floor and its old text is never served"
    );

    world.deliver("source");
    world.settle();
    let status = world.host.sql_status(id).expect("status");
    assert_eq!(status.revision, 2);
    assert!(status.runs >= 1);
    match world.host.sql_read(id, reader, feed) {
        SqlRead::Ready { text, version } => {
            assert_eq!(text, "[[2]]");
            assert_eq!(version.revision, 2);
        }
        other => panic!("expected Ready at the floor, got {other:?}"),
    }
}

#[test]
fn host_sql_rebind_resets_old_generation_and_revoke_stops_reads() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let first = world.register(0, text_trigger("first"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let second = world.register(2, text_trigger("second"));
    let feed = first_feed(&world.host, reader);
    let consumers = [Consumer::text(TriggerRef::following(reader), feed.id)];
    let id = world
        .host
        .sql_register(
            TriggerRef::following(first),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &consumers,
        )
        .expect("valid registration");

    world.deliver("first");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 1);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[1]]");

    world
        .host
        .sql_rebind(id, TriggerRef::following(second))
        .expect("Host may rebind its own Program");
    let rebound = world.host.sql_status(id).expect("rebound status");
    assert_eq!(rebound.source, TriggerRef::following(second));
    assert_eq!(rebound.revision, 0, "a rebind empties the old window");
    assert_eq!(rebound.pending, 0);
    assert_eq!(rebound.version.expect("baseline version").revision, 0);
    assert_eq!(
        read_ready_text(&world.host, id, reader, feed),
        "[[0]]",
        "the previous source's rows are never served after a rebind"
    );

    // A commit by the old source no longer matches the rebound Program.
    world.deliver("first");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 0);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    // The new source's commit enters the window and advances the version.
    world.deliver("second");
    world.settle();
    assert_eq!(world.host.sql_status(id).expect("status").revision, 1);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[1]]");

    assert!(world.host.sql_revoke(id));
    assert!(!world.host.sql_revoke(id));
    assert_eq!(world.host.sql_status(id), None);
    assert_eq!(world.host.sql_read(id, reader, feed), SqlRead::Unknown);
    assert_eq!(
        world.host.sql_rebind(id, TriggerRef::following(second)),
        Err(Reject::Unknown)
    );
    world.deliver("second");
    world.settle();
    assert_eq!(world.host.sql_status(id), None);
    assert_eq!(world.host.sql_read(id, reader, feed), SqlRead::Unknown);
    assert!(!world.host.sql_revoke(SqlId(99)));
}

#[test]
fn host_sql_estop_never_runs_a_visible_pending_commit() {
    let mut locked = LockedWorld::new(
        "estop",
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    locked.world.deliver("source");
    assert!(
        locked.world.wait_request_done(1),
        "first model round completed its request"
    );
    let before = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!(before.pending, 1, "only the accepted commit is queued");
    assert_eq!(before.runs, 0, "observe must not query");
    assert_eq!(before.revision, 0);
    assert_eq!(before.version.expect("baseline version").revision, 0);
    assert_eq!(before.last_run_us, None);
    assert_eq!(
        read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
        "[[0]]"
    );
    assert!(
        !locked.world.host.archive().writes_ready(),
        "the writer is still blocked by the external write lock"
    );

    locked.release_lock_and_wait_visible();
    // Writer visibility alone does not run the registry: no Host step has
    // happened since observe queued this point, so the result stays old.
    let visible = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!(visible.pending, 1);
    assert_eq!(visible.runs, 0);
    assert_eq!(visible.revision, 0);
    assert_eq!(visible.last_run_us, None);
    assert_eq!(
        read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
        "[[0]]"
    );

    locked
        .world
        .host
        .estop("test: stop registry scheduling with a visible pending commit");
    assert!(locked.world.host.is_estopped());
    for _ in 0..5 {
        locked.world.step(1_000);
        let stopped = locked
            .world
            .host
            .sql_status(locked.id)
            .expect("status after estop");
        assert_eq!(
            (stopped.pending, stopped.runs, stopped.revision),
            (1, 0, 0),
            "an estop settle pass must neither ingest nor query"
        );
        assert_eq!(stopped.last_run_us, None);
        assert_eq!(stopped.version.expect("baseline version").revision, 0);
        assert_eq!(
            read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
            "[[0]]"
        );
    }
    locked.finish();
}

#[test]
fn host_sql_stop_handle_never_runs_a_visible_pending_commit() {
    let mut locked = LockedWorld::new(
        "stop-handle",
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    locked.world.deliver("source");
    assert!(locked.world.wait_request_done(1));
    let before = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!((before.pending, before.runs, before.revision), (1, 0, 0));
    locked.release_lock_and_wait_visible();
    let visible = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!((visible.pending, visible.runs, visible.revision), (1, 0, 0));
    assert_eq!(
        read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
        "[[0]]"
    );

    let stop = locked.world.host.stop_handle();
    stop.stop();
    assert!(stop.is_stopped());
    for _ in 0..5 {
        locked.world.step(1_000);
        // The first step consumes the StopHandle into estop before drive();
        // that estop-driving pass (and later settle passes) must not run_due.
        assert!(locked.world.host.is_estopped());
        assert_eq!(locked.world.host.estop_reason(), Some("stop handle"));
        let stopped = locked
            .world
            .host
            .sql_status(locked.id)
            .expect("status after StopHandle");
        assert_eq!(
            (stopped.pending, stopped.runs, stopped.revision),
            (1, 0, 0),
            "StopHandle settle passes must neither ingest nor query"
        );
        assert_eq!(stopped.last_run_us, None);
        assert_eq!(stopped.version.expect("baseline version").revision, 0);
        assert_eq!(
            read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
            "[[0]]"
        );
    }
    locked.finish();
}

#[test]
fn host_sql_writer_failure_keeps_pending_until_recovery_is_visible() {
    let db = temp_db("writer-fail");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let mut world = World::with_config(
        config,
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("register writer-failure reader");
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert!(
        wait_writer_ready_without_step(&world.host),
        "initial archive work settles before the fault is installed"
    );
    let fault = rusqlite::Connection::open(&db).expect("open fault connection");
    fault
        .execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON checkpoints BEGIN \
             SELECT RAISE(ABORT, 'injected write failure'); END;",
        )
        .expect("install the failing checkpoint trigger");

    world.deliver("source");
    assert!(world.wait_rounds_done(), "the committing round finishes");
    assert!(
        world.wait_writer_failed(),
        "the injected fault stops the archive writer"
    );
    let failed = world.host.sql_status(id).expect("status after failure");
    assert_eq!(failed.pending, 1, "the accepted point remains observed");
    assert_eq!(failed.runs, 0, "a failed writer must not trigger a query");
    assert_eq!(failed.revision, 0);
    assert_eq!(failed.last_run_us, None);
    assert_eq!(failed.version.expect("baseline version").revision, 0);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert!(world.host.archive().has_unwritten());
    assert!(
        world.host.archive().commit_ready().is_err(),
        "a failed writer explicitly refuses new commit preflights"
    );

    fault
        .execute_batch("DROP TRIGGER fail_insert;")
        .expect("clear the injected fault");
    assert!(
        world.host.archive_mut().recover_writer(),
        "the failed writer restarts on a fresh connection"
    );
    assert!(!world.host.archive().writer_failed());
    world.settle();
    let healed = world.host.sql_status(id).expect("status after recovery");
    assert_eq!(healed.pending, 0);
    assert_eq!(
        healed.revision, 1,
        "the recovered point is applied exactly once"
    );
    assert!(healed.runs >= 1);
    assert_eq!(
        read_ready_text(&world.host, id, reader, feed),
        "[[1]]",
        "the recovered visible commit is read, never a lost old result"
    );
    assert!(world.host.archive().writer_restarts() >= 1);
    assert_eq!(world.host.archive().pending_points(), 0);
    drop(fault);
    drop(world);
    cleanup_db(&db);
}

#[test]
fn host_sql_coalesces_multiple_observed_commits_once_they_are_visible() {
    let mut locked = LockedWorld::new(
        "coalesce",
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    for expected in [1usize, 2] {
        locked.world.deliver("source");
        assert!(
            locked.world.wait_request_done(expected),
            "model round {expected} finished its request"
        );
        let pending = locked.world.host.sql_status(locked.id).expect("status");
        assert_eq!(
            pending.pending, expected,
            "every accepted commit so far is queued"
        );
        assert_eq!(
            (pending.runs, pending.revision),
            (0, 0),
            "observed commits wait for writer visibility"
        );
        assert_eq!(pending.last_run_us, None);
        assert_eq!(
            read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
            "[[0]]"
        );
    }
    assert!(!locked.world.host.archive().writes_ready());

    // Wait for both commits to be visible without stepping the Host, then
    // take exactly one step. One run_due call ingests both pending commits
    // and evaluates the dirty Program once.
    locked.release_lock_and_wait_visible();
    let visible = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!(visible.pending, 2);
    assert_eq!((visible.runs, visible.revision), (0, 0));
    assert_eq!(
        read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
        "[[0]]"
    );
    locked.world.step(1_000);
    let coalesced = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!(coalesced.pending, 0);
    assert_eq!(
        coalesced.runs, 1,
        "two visible pending commits must share one evaluation"
    );
    assert_eq!(coalesced.revision, 2);
    assert_eq!(coalesced.version.expect("version").revision, 2);
    assert_eq!(
        read_ready_text(&locked.world.host, locked.id, locked.reader, locked.feed,),
        "[[2]]"
    );
    locked.world.step(1_000);
    let later = locked.world.host.sql_status(locked.id).expect("status");
    assert_eq!((later.runs, later.revision), (1, 2));
    locked.finish();
}

#[test]
fn host_sql_window_rolls_over_oldest_committed_checkpoint() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let source = world.register(0, text_trigger("roll"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*), min(id), max(id), (SELECT count(DISTINCT cp) FROM items) FROM checkpoints",
            2,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("register rolling-window reader");
    for (revision, expected) in [(1, "[[1,1,1,1]]"), (2, "[[2,1,2,2]]"), (3, "[[2,2,3,2]]")] {
        world.deliver("roll");
        world.settle();
        let status = world.host.sql_status(id).expect("status");
        assert_eq!(status.pending, 0);
        assert_eq!(status.revision, revision);
        assert_eq!(status.version.expect("version").revision, revision);
        assert_eq!(
            read_ready_text(&world.host, id, reader, feed),
            expected,
            "window=2 keeps the latest two checkpoints with only their items deltas"
        );
    }
}

#[test]
fn host_sql_exact_source_generation_disappears_into_disabled() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let source = world.register(0, text_trigger("pinned"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::exact(source),
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("Host accepts an exact TriggerRef without checking follows()");
    let initial = world.host.sql_status(id).expect("exact reader status");
    assert_eq!(initial.source, TriggerRef::exact(source));
    assert!(!initial.source.follows());
    assert_eq!(initial.state, SqlState::Active);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    world.deliver("pinned");
    world.settle();
    let committed = world.host.sql_status(id).expect("status after commit");
    assert_eq!(committed.revision, 1);
    assert_eq!(committed.state, SqlState::Active);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[1]]");

    // The pinned generation is retired through the public kernel handle path.
    // An exact reference does not follow a later generation in the same slot;
    // the next scheduling point must disable it rather than serve its old rows.
    assert!(
        world
            .host
            .kernel_mut()
            .revoke(None, source, Rights::ALL, |_, _, _| true)
    );
    world.settle();
    let gone = world
        .host
        .sql_status(id)
        .expect("status after pinned generation ended");
    assert_eq!(
        gone.state,
        SqlState::Disabled,
        "run_due disables an exact Program whose source generation is gone"
    );
    let reason = gone.disabled_reason.expect("disabled reason");
    assert!(
        reason.contains("source generation") && reason.contains("gone"),
        "{reason}"
    );
    match world.host.sql_read(id, reader, feed) {
        SqlRead::Disabled { reason } => {
            assert!(reason.contains("gone"), "{reason}");
        }
        other => panic!("expected Disabled after the pinned source disappeared, got {other:?}"),
    }
    assert_eq!(
        world.host.sql_rebind(id, TriggerRef::following(source)),
        Err(Reject::Disabled),
        "a disabled Program cannot be revived by rebind"
    );
    assert_eq!(
        world.host.sql_status(id).expect("still recorded").state,
        SqlState::Disabled
    );
}

#[test]
fn host_sql_following_source_waits_through_vacancy_and_rebases_on_new_generation() {
    let mut world = World::new(ScriptedTransport::repeating(successful_script("alpha")));
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let consumers = [Consumer::text(TriggerRef::following(reader), feed.id)];
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &consumers,
        )
        .expect("register following reader");
    let initial = world.host.sql_status(id).expect("initial status");
    assert_eq!(initial.source, TriggerRef::following(source));
    assert!(initial.source.follows());
    assert_eq!(initial.state, SqlState::Active);
    assert_eq!((initial.generation, initial.revision), (1, 0));
    assert_eq!(
        initial.version.map(|v| (v.generation, v.revision)),
        Some((initial.generation, 0))
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");

    world.deliver("source");
    world.settle();
    world.deliver("source");
    world.settle();
    let old = world.host.sql_status(id).expect("old generation status");
    assert_eq!(
        (old.generation, old.revision, old.pending),
        (initial.generation, 2, 0)
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[2]]");

    // Retire the followed generation. Before the next scheduling point the
    // published result is already stale, and read reports the documented
    // floor (`max(min_version, 1)`) instead of serving the old generation.
    assert!(
        world
            .host
            .kernel_mut()
            .revoke(None, source, Rights::ALL, |_, _, _| true)
    );
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );

    // An empty slot leaves a following Program Active and waiting; unlike an
    // exact Program it is not disabled, and its old result stays stale.
    world.settle();
    let vacant = world
        .host
        .sql_status(id)
        .expect("status while source slot is vacant");
    assert_eq!(vacant.state, SqlState::Active);
    assert_eq!(vacant.disabled_reason, None);
    assert_eq!(
        (vacant.generation, vacant.revision, vacant.pending),
        (initial.generation, 2, 0)
    );
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );

    // A new generation occupies the same slot; until the next scheduling point
    // the result of the previous generation is still stale.
    let next = world.register(0, text_trigger("source"));
    assert_eq!(next.slot(), source.slot());
    assert_ne!(next, source);
    assert_eq!(
        world.host.sql_read(id, reader, feed),
        SqlRead::VersionInsufficient { have: 0, need: 1 }
    );

    // The scheduling point clears the old window, restarts revisions, and
    // publishes the new generation's empty-window baseline.
    world.settle();
    let rebased = world.host.sql_status(id).expect("rebased status");
    assert_eq!(rebased.state, SqlState::Active);
    assert_eq!(rebased.generation, initial.generation + 1);
    assert_eq!(rebased.revision, 0);
    assert_eq!(rebased.pending, 0);
    assert_eq!(
        rebased.version.map(|v| (v.generation, v.revision)),
        Some((rebased.generation, 0))
    );
    match world.host.sql_read(id, reader, feed) {
        SqlRead::Ready { text, version } => {
            assert_eq!(text, "[[0]]", "old generation rows are never served");
            assert_eq!(version.generation, rebased.generation);
            assert_eq!(version.revision, 0);
        }
        other => panic!("expected new-generation baseline, got {other:?}"),
    }

    // Only commits of the new generation enter the restarted window.
    world.deliver("source");
    world.settle();
    let first = world
        .host
        .sql_status(id)
        .expect("new generation first commit");
    assert_eq!(first.generation, rebased.generation);
    assert_eq!(first.revision, 1);
    match world.host.sql_read(id, reader, feed) {
        SqlRead::Ready { text, version } => {
            assert_eq!(text, "[[1]]");
            assert_eq!(version.generation, rebased.generation);
            assert_eq!(version.revision, 1);
        }
        other => panic!("expected first new-generation result, got {other:?}"),
    }
}

#[test]
fn host_sql_commit_backpressure_and_stale_conflict_never_observe_uncommitted_rounds() {
    use hyperreactor_kernel::{archive_host::WRITE_QUEUE, inference::Protocol, prompt::CachePoint};
    use serde_json::json;

    let fill_while_locked = |world: &mut World, db: &Path| -> rusqlite::Connection {
        let lock = rusqlite::Connection::open(db).expect("open archive lock");
        lock.execute_batch("BEGIN IMMEDIATE")
            .expect("hold writer lock");
        let capacity = WRITE_QUEUE;
        let mut accepted = 0usize;
        let mut refusal = None;
        for index in 0..capacity + 64 {
            let point = CachePoint::committed(
                vec![json!({"role": "assistant", "content": format!("sql-filler-{index}")})],
                vec![],
                Protocol::Functions,
            )
            .expect("cache point");
            match world.host.archive().commit(None, point) {
                Ok(()) => {
                    accepted += 1;
                    assert!(
                        accepted <= capacity + 32,
                        "the writer channel plus one in-flight batch bounds accepted points"
                    );
                }
                Err(error) => {
                    refusal = Some(error.to_string());
                    break;
                }
            }
        }
        let refusal = refusal.expect("the bounded archive queue fills while locked");
        assert!(refusal.contains("queue is full"), "{refusal}");
        assert!(
            accepted >= capacity,
            "accepted {accepted} below capacity {capacity}"
        );
        assert!(!world.host.archive().writer_failed());
        lock
    };

    // Phase 1: a full archive queue defers the round's commit. The registry
    // must not observe it until archive.commit succeeds and the point becomes
    // visible at a later scheduling point.
    let db = temp_db("commit-backpressure");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let mut world = World::with_config(
        config,
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("register following reader");
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert!(wait_writer_ready_without_step(&world.host));
    let head_before = world.host.archive().head(Some(source));

    let lock = fill_while_locked(&mut world, &db);
    world.deliver("source");
    let mut blocked = false;
    for _ in 0..5_000 {
        world.step(1_000);
        if world.transport.requests().len() == 1
            && world
                .host
                .llm_rounds()
                .iter()
                .any(|round| round.archive_backpressure)
        {
            blocked = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(
        blocked,
        "the model round reached the full archive and waits in Committing"
    );
    let deferred = world
        .host
        .sql_status(id)
        .expect("status while backpressured");
    assert_eq!(
        (deferred.pending, deferred.runs, deferred.revision),
        (0, 0, 0),
        "a deferred commit is not observed"
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert_eq!(world.host.archive().head(Some(source)), head_before);

    lock.execute_batch("ROLLBACK").expect("release writer lock");
    drop(lock);
    world.settle();
    let committed = world.host.sql_status(id).expect("status after commit");
    assert_eq!(committed.pending, 0);
    assert_eq!(committed.revision, 1);
    assert!(committed.runs >= 1);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[1]]");
    assert_eq!(
        world.transport.requests().len(),
        1,
        "commit retry must not re-infer the model round"
    );
    assert_ne!(world.host.archive().head(Some(source)), head_before);
    drop(world);
    cleanup_db(&db);

    // Phase 2: an edit-barrier head change makes the waiting round stale; it
    // aborts before commit and never enters the registry window.
    let db = temp_db("commit-conflict");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let mut world = World::with_config(
        config,
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            8,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("register conflict reader");
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert!(wait_writer_ready_without_step(&world.host));
    let base1 = CachePoint::committed(
        vec![json!({"role": "assistant", "content": "base-one"})],
        vec![],
        Protocol::Functions,
    )
    .expect("base1");
    let base2 = CachePoint::committed(
        vec![json!({"role": "assistant", "content": "base-two"})],
        vec![],
        Protocol::Functions,
    )
    .expect("base2");
    let id1 = world
        .host
        .archive_mut()
        .save(Some(source), &base1)
        .expect("save base1");
    let _ = world
        .host
        .archive_mut()
        .save(Some(source), &base2)
        .expect("save base2");
    let head_at_block = world.host.archive().head(Some(source));

    let lock = fill_while_locked(&mut world, &db);
    world.deliver("source");
    let mut blocked = false;
    for _ in 0..5_000 {
        world.step(1_000);
        if world.transport.requests().len() == 1
            && world
                .host
                .llm_rounds()
                .iter()
                .any(|round| round.archive_backpressure)
        {
            blocked = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(
        blocked,
        "the conflict round reached the full archive before being made stale"
    );
    world
        .host
        .archive_mut()
        .set_head(Some(source), id1)
        .expect("select winning edit head");
    let edited_head = world.host.archive().head(Some(source));
    assert_ne!(edited_head, head_at_block);
    for _ in 0..100 {
        world.step(1_000);
        if world.host.llm_rounds().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(
        world.host.llm_rounds().is_empty(),
        "the stale round aborted explicitly while the queue was full"
    );
    let stale = world.host.sql_status(id).expect("status after stale abort");
    assert_eq!(
        (stale.pending, stale.runs, stale.revision),
        (0, 0, 0),
        "an aborted conflict round is not observed"
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert_eq!(world.host.archive().head(Some(source)), edited_head);

    lock.execute_batch("ROLLBACK").expect("release writer lock");
    drop(lock);
    world.settle();
    let after = world
        .host
        .sql_status(id)
        .expect("status after writer drain");
    assert_eq!(
        (after.pending, after.runs, after.revision),
        (0, 0, 0),
        "a stale round never enters the window after retry"
    );
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert_eq!(world.host.archive().head(Some(source)), edited_head);
    assert_eq!(
        world.transport.requests().len(),
        1,
        "conflict detection did not trigger a new model round"
    );
    drop(world);
    cleanup_db(&db);
}

#[test]
fn host_sql_failed_writer_refuses_a_new_round_submit_then_recovers_the_accepted_point_once() {
    let db = temp_db("writer-fail-refuse");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let mut world = World::with_config(
        config,
        ScriptedTransport::repeating(successful_script("alpha")),
    );
    let source = world.register(0, text_trigger("source"));
    let reader = world.register(1, sql_reader_trigger("reader"));
    let feed = first_feed(&world.host, reader);
    let id = world
        .host
        .sql_register(
            TriggerRef::following(source),
            "SELECT count(*) FROM checkpoints",
            4,
            0,
            &[Consumer::text(TriggerRef::following(reader), feed.id)],
        )
        .expect("register failed-writer new-round reader");
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert!(
        wait_writer_ready_without_step(&world.host),
        "initial archive work settles before the fault is installed"
    );
    let fault = rusqlite::Connection::open(&db).expect("open fault connection");
    fault
        .execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON checkpoints BEGIN \
             SELECT RAISE(ABORT, 'injected write failure'); END;",
        )
        .expect("install the failing checkpoint trigger");

    world.deliver("source");
    assert!(
        world.wait_rounds_done(),
        "the first committing round finishes"
    );
    assert!(
        world.wait_writer_failed(),
        "the injected fault stops the archive writer"
    );
    assert_eq!(world.transport.requests().len(), 1);
    assert_eq!(world.host.archive().pending_points(), 1);
    let head_before = world.host.archive().head(Some(source));
    let failed = world
        .host
        .sql_status(id)
        .expect("status after writer failure");
    assert_eq!((failed.pending, failed.runs, failed.revision), (1, 0, 0));
    assert!(world.host.archive().commit_ready().is_err());

    // Refresh the Host's 100ms archive-recovery interval before the refused round:
    // otherwise a still-installed fault lets automatic recovery race the second
    // commit preflight and nondeterministically commit the second point.
    world.step(1_000);
    assert!(
        world.wait_writer_failed(),
        "the still-installed fault stops the automatically restarted writer and refreshes the recovery interval"
    );

    world.deliver("source");
    assert!(
        world.wait_rounds_done(),
        "the refused round settles without committing"
    );
    let aborts: Vec<String> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .filter_map(|event| {
            event
                .data
                .get("reason")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(aborts.len(), 1, "only the refused round aborts: {aborts:?}");
    assert!(
        aborts[0].contains("archive commit failed"),
        "the abort names the failed writer preflight: {aborts:?}"
    );
    assert_eq!(
        world.transport.requests().len(),
        2,
        "the model request was sent before the commit preflight refused it"
    );
    assert_eq!(
        world.host.archive().pending_points(),
        1,
        "the refused round enqueues no second point"
    );
    assert_eq!(
        world.host.archive().head(Some(source)),
        head_before,
        "the refused round does not move the head"
    );
    let refused = world
        .host
        .sql_status(id)
        .expect("status after refused submit");
    assert_eq!((refused.pending, refused.runs, refused.revision), (1, 0, 0));
    assert_eq!(refused.last_run_us, None);
    assert_eq!(read_ready_text(&world.host, id, reader, feed), "[[0]]");
    assert!(world.host.archive().commit_ready().is_err());

    fault
        .execute_batch("DROP TRIGGER fail_insert;")
        .expect("clear the injected fault");
    assert!(
        world.host.archive_mut().recover_writer(),
        "the failed writer restarts on a fresh connection"
    );
    assert!(!world.host.archive().writer_failed());
    world.settle();
    let healed = world.host.sql_status(id).expect("status after recovery");
    assert_eq!(healed.pending, 0);
    assert_eq!(
        healed.revision, 1,
        "only the first accepted point is applied exactly once"
    );
    assert!(healed.runs >= 1);
    assert_eq!(
        read_ready_text(&world.host, id, reader, feed),
        "[[1]]",
        "the recovered visible commit is read, never a lost old result"
    );
    assert!(world.host.archive().writer_restarts() >= 1);
    assert_eq!(world.host.archive().pending_points(), 0);
    assert_ne!(
        world.host.archive().head(Some(source)),
        head_before,
        "recovery publishes the accepted point's head"
    );
    drop(fault);
    drop(world);
    cleanup_db(&db);
}
