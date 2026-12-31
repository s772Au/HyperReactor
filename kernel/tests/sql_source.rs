#![cfg(feature = "sqlite")]
//! SQL text production for `sql` input blocks: the four states, bounded text,
//! authorization by the identity of the round, read-your-writes, and
//! deduplicated change detection.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights, Ring, Turn,
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, SignalSpec, SourceKind},
    },
    history::{Archive, Principal, Scope, Verb, Writer},
    inference::Protocol,
    prompt::{Block, CAPTURE_FEED_ID_OFFSET, CachePoint, Feed, Kind, SIGNAL_FEED_ID_OFFSET},
    sql_source::{
        Change, ChangeDetector, Fingerprint, Program, Reject, SqlBlock, SqlSource, SqlText,
        State, Subscription, TextLimits,
    },
    timing::Window,
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CHANNEL: &str = "bridge";
const LATEST: &str =
    "SELECT json_extract(body,'$.content') FROM items ORDER BY cp DESC,pos DESC LIMIT 1";
const NEWEST: &str =
    "SELECT json_extract(body,'$.content') FROM items WHERE cp = (SELECT max(id) FROM checkpoints)";
const NEWEST_X: &str = "SELECT json_extract(body,'$.content') FROM items WHERE cp = (SELECT max(id) FROM checkpoints) AND json_extract(body,'$.content') = 'x'";
const NEWEST_ITEMS: &str =
    "SELECT json_extract(body,'$.content') FROM items WHERE cp = (SELECT max(id) FROM checkpoints) ORDER BY pos";
const EVERYTHING: &str = "SELECT cp,pos,body FROM items ORDER BY cp,pos";

fn temp(tag: &str) -> PathBuf {
    let dir = Path::new("target").join("sql-source");
    std::fs::create_dir_all(&dir).expect("the scratch directory of the test build");
    dir.join(format!(
        "hyperreact-sql-source-{tag}-{}-{}.sqlite",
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
fn point() -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role":"system","content":"stable"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap()
}
fn say(text: &str) -> Vec<Value> {
    vec![json!({"role":"assistant","content":text})]
}
fn sql_block(name: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Sql,
        source: Some(format!("sql:{name}")),
        ..Default::default()
    }
}
fn text_block(text: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Text,
        text: text.to_owned(),
        ..Default::default()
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
fn signal(blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: "*".to_owned(),
    });
    c.input.blocks = blocks;
    c
}
fn reg(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
    let h = k
        .register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .unwrap();
    assert!(k.bind_config_prompt(h, point()));
    h
}
fn who(id: &str) -> Principal {
    Principal::new(id, Ring::Reactor, 0).unwrap()
}
fn text_feed(id: u32) -> Feed {
    Feed {
        id,
        kind: Kind::Text,
        pre_roll_us: 0,
    }
}
/// A source whose every round of `h` queries as `id`.
fn source_for(h: Handle, id: &str) -> SqlSource {
    patient_source_for(h, id, hyperreactor_kernel::sql_source::DEFAULT_MAX_WAIT)
}
/// The same, with the ceiling of one bounded wait set explicitly.
fn patient_source_for(h: Handle, id: &str, max_wait: Duration) -> SqlSource {
    let principal = who(id);
    SqlSource::with_options(
        move |turn: &Turn| (turn.source() == h).then(|| principal.clone()),
        TextLimits::default(),
        max_wait,
    )
}
/// Make the next insert into `checkpoints` of the archive at `path` take
/// seconds, so that the archive writer is alive but busy. The returned
/// connection owns the trigger: drop the trigger once the writer has drained.
fn stall_inserts(path: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER slow BEFORE INSERT ON checkpoints BEGIN \
         SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 2000000) SELECT x FROM c); END;",
    )
    .unwrap();
    db
}
/// The rows of an untruncated result, parsed back from the text.
fn rows(text: &SqlText) -> Vec<Value> {
    match text {
        SqlText::Rows { text, truncated } => {
            assert!(!truncated, "the result was cut: {text}");
            text.lines()
                .skip(1)
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
        other => panic!("not rows: {other:?}"),
    }
}
/// One row holding one value, as parsed back from a rendered line.
fn one(value: &str) -> Vec<Value> {
    vec![json!([value])]
}
/// One `items` line, without its newline, as the archive stores and the
/// renderer writes it.
fn item_line(cp: usize, content: &str, role: &str) -> String {
    let body = serde_json::to_string(&json!({"role": role, "content": content})).unwrap();
    serde_json::to_string(&json!([cp, 0, body])).unwrap()
}
fn not_visible() -> SqlText {
    SqlText::Failed("not yet visible".to_owned())
}
/// Two calls that wait at once, each on its own writer and its own query
/// connection. `WAIT` is a deadline, not a delay: a call returns as soon as
/// its own writer has answered.
fn both(
    sql: &SqlSource,
    ta: &Turn,
    tb: &Turn,
    reader_a: &Mutex<Archive>,
    reader_b: &Mutex<Archive>,
    writer_a: &Arc<Writer>,
    writer_b: &Arc<Writer>,
) -> (SqlText, SqlText) {
    let wait = Duration::from_secs(30);
    let block = SqlBlock::of(text_feed(0));
    std::thread::scope(|scope| {
        let first = scope.spawn(move || {
            let reader = reader_a.lock().unwrap();
            sql.text_for_fresh(ta, block, &reader, writer_a, wait)
        });
        let second = scope.spawn(move || {
            let reader = reader_b.lock().unwrap();
            sql.text_for_fresh(tb, block, &reader, writer_b, wait)
        });
        (first.join().unwrap(), second.join().unwrap())
    })
}
/// Poll one subscription against what the archive holds now.
fn poll(detector: &mut ChangeDetector, sub: &Subscription, w: &World, at: u64) -> Vec<Change> {
    detector.poll(std::slice::from_ref(sub), &w.reader, at)
}

struct World {
    k: Kernel,
    path: PathBuf,
    writer: Arc<Writer>,
    reader: Archive,
    now: u64,
    /// External model Trigger in slot 0: the commits a query reads.
    source: Handle,
    /// External model Trigger in slot 1: the blocks a query is produced for.
    consumer: Handle,
}

impl World {
    fn new(tag: &str) -> Self {
        Self::with_blocks(tag, vec![sql_block("latest")])
    }
    fn with_blocks(tag: &str, blocks: Vec<BlockSpec>) -> Self {
        let path = temp(tag);
        let mut k = Kernel::new(6);
        let source = reg(&mut k, 0, external(vec![]));
        let consumer = reg(&mut k, 1, external(blocks));
        let writer = Arc::new(Writer::start(Archive::open(&path).unwrap(), 256));
        let reader = Archive::open(&path).unwrap();
        Self {
            k,
            path,
            writer,
            reader,
            now: 0,
            source,
            consumer,
        }
    }
    /// A live round of `h` that has not collected or committed anything.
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
    /// One successful round of `h`, without the archive.
    fn round(&mut self, h: Handle, delta: Vec<Value>) -> Arc<CachePoint> {
        let t = self.turn(h);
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
    /// A round that also reaches the archive writer.
    fn commit(&mut self, h: Handle, delta: Vec<Value>) -> Arc<CachePoint> {
        let cp = self.round(h, delta);
        self.writer.enqueue(cp.clone()).unwrap();
        cp
    }
    fn flush(&self) {
        self.writer.wait_visible().unwrap();
    }
    fn grant(&mut self, holder: &str, node: i64, scope: Scope) {
        self.reader
            .grant(&Principal::host(), holder, Verb::Read, scope, node, None)
            .unwrap();
    }
    fn subscription(&self, h: Handle, position: u32, id: &str) -> Subscription {
        Subscription {
            subscriber: h,
            position,
            config: self.k.config(h).unwrap().clone(),
            principal: who(id),
        }
    }
    /// Stop the writer and remove the archive file.
    fn close(self) {
        let World {
            reader,
            writer,
            path,
            ..
        } = self;
        drop(reader);
        // A barrier helper that outlived its source lets go of the writer a
        // moment after the writer has drained.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut shared = writer;
        let writer = loop {
            match Arc::try_unwrap(shared) {
                Ok(writer) => break writer,
                Err(still_shared) => {
                    assert!(
                        Instant::now() < deadline,
                        "a barrier helper still holds the writer"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                    shared = still_shared;
                }
            }
        };
        // A writer that was locked out reports why it stopped.
        let _ = writer.finish();
        cleanup(&path);
    }
}

#[test]
fn the_four_states_read_differently() {
    let mut w = World::with_blocks("states", vec![sql_block("latest"), sql_block("broken")]);
    let mut sql = source_for(w.consumer, "reader");

    // Not wired: the block names a Program nobody registered.
    let t = w.turn(w.consumer);
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert_eq!(
        text,
        SqlText::NotWired("no SQL Program named latest is registered".to_owned())
    );
    assert_eq!(
        text.text(),
        "[sql] not-wired: no SQL Program named latest is registered"
    );

    // Empty: registered, nothing archived yet.
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    sql.register("broken", Program::new("SELECT * FROM missing").unwrap())
        .unwrap();
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert_eq!(text, SqlText::Empty);
    assert_eq!(text.text(), "[sql] empty");
    w.k.fail(t);

    // Rows.
    w.commit(w.source, say("hello"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let t = w.turn(w.consumer);
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert_eq!(
        text,
        SqlText::Rows {
            text: "[sql] rows: 1\n[\"hello\"]\n".to_owned(),
            truncated: false
        }
    );
    assert_eq!(rows(&text), one("hello"));

    // Failed: the query does not run.
    let text = sql.text_for(&t, SqlBlock::of(text_feed(1)), &w.reader);
    assert_eq!(
        text,
        SqlText::Failed("query failed: no such table: missing".to_owned())
    );
    assert_eq!(
        text.text(),
        "[sql] failed: query failed: no such table: missing"
    );
    w.k.fail(t);

    // Four states, four markers.
    let texts = [
        SqlText::Rows {
            text: "[sql] rows: 1\n[\"hello\"]\n".to_owned(),
            truncated: false,
        },
        SqlText::Empty,
        SqlText::NotWired("reason".to_owned()),
        SqlText::Failed("message".to_owned()),
    ];
    let rendered: Vec<String> = texts.iter().map(SqlText::text).collect();
    assert_eq!(
        rendered,
        [
            "[sql] rows: 1\n[\"hello\"]\n",
            "[sql] empty",
            "[sql] not-wired: reason",
            "[sql] failed: message",
        ]
    );
    for (text, state) in texts.iter().zip([State::Rows, State::Empty, State::NotWired, State::Failed]) {
        assert_eq!(text.state(), state);
    }
    assert!(!texts[0].truncated());
    w.close();
}

#[test]
fn a_block_that_is_not_wired_says_why() {
    let mut w = World::with_blocks(
        "wiring",
        vec![sql_block("latest"), text_block("plain"), sql_block("latest")],
    );
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    w.commit(w.source, say("hello"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let t = w.turn(w.consumer);

    // The Feed the kernel binds for block 0: rows.
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert_eq!(rows(&text), one("hello"));

    // A block of another kind, and a position no block has.
    let text = sql.text_for(&t, SqlBlock::of(text_feed(1)), &w.reader);
    assert_eq!(
        text,
        SqlText::NotWired("block 1 is a text block, not a sql block".to_owned())
    );
    let text = sql.text_for(&t, SqlBlock::of(text_feed(7)), &w.reader);
    assert_eq!(
        text,
        SqlText::NotWired("input.blocks has no block at position 7".to_owned())
    );
    // A Feed that is not the text Feed of that block.
    let text = sql.text_for(
        &t,
        SqlBlock {
            position: 0,
            feed: Feed {
                id: 0,
                kind: Kind::Frames,
                pre_roll_us: 0,
            },
        },
        &w.reader,
    );
    assert_eq!(
        text,
        SqlText::NotWired("feed 0 is not a text Feed".to_owned())
    );
    let text = sql.text_for(
        &t,
        SqlBlock {
            position: 0,
            feed: text_feed(2),
        },
        &w.reader,
    );
    assert_eq!(
        text,
        SqlText::NotWired("feed 2 is not the Feed of block 0".to_owned())
    );
    let capture = 7 | CAPTURE_FEED_ID_OFFSET;
    let text = sql.text_for(&t, SqlBlock::of(text_feed(capture)), &w.reader);
    assert_eq!(
        text,
        SqlText::NotWired(format!(
            "feed {capture} belongs to a capture feed, not to a block"
        ))
    );
    w.k.fail(t);

    // A disabled block is not bound to a Feed at all.
    let mut off = external(vec![sql_block("latest")]);
    off.input.blocks[0].enabled = false;
    let disabled = reg(&mut w.k, 2, off);
    let t = w.turn(disabled);
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert_eq!(text, SqlText::NotWired("block 0 is disabled".to_owned()));
    w.k.fail(t);

    // A block that reads the payload of the signal that woke the round is
    // resolved by the kernel; this module produces nothing for it.
    let woken = reg(
        &mut w.k,
        3,
        signal(vec![BlockSpec {
            kind: BlockKind::Sql,
            source: Some("signal".to_owned()),
            ..Default::default()
        }]),
    );
    w.now += 1000;
    let t = w
        .k
        .trigger(
            woken,
            Event::Signal {
                name: "*".to_owned(),
            },
            w.now,
            || true,
        )
        .unwrap();
    let text = sql.text_for(
        &t,
        SqlBlock::of(text_feed(SIGNAL_FEED_ID_OFFSET)),
        &w.reader,
    );
    assert_eq!(
        text,
        SqlText::NotWired("block 0 reads the signal payload; the kernel resolves it".to_owned())
    );
    w.k.fail(t);

    // A legacy round carries no configuration snapshot.
    let legacy = w
        .k
        .register_trigger(
            4,
            Rights::ALL,
            Trigger {
                source: Source::External,
                target: Target::Llm,
                expires_us: u64::MAX,
                max_fires: 100.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    assert!(w.k.bind_prompt(legacy, point(), vec![Block::Feed(text_feed(0))]));
    w.now += 1000;
    let t = w.k.trigger(legacy, Event::External, w.now, || true).unwrap();
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert_eq!(
        text,
        SqlText::NotWired("the round carries no configuration snapshot".to_owned())
    );
    w.k.fail(t);
    w.close();
}

#[test]
fn a_source_that_names_no_program_is_not_wired() {
    let mut w = World::new("names");
    let mut sql = source_for(w.consumer, "reader");
    w.commit(w.source, say("hello"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    // Registration refuses what a block source cannot carry.
    assert_eq!(
        sql.register("", Program::new(LATEST).unwrap()),
        Err(Reject::Name)
    );
    assert_eq!(
        sql.register("has space", Program::new(LATEST).unwrap()),
        Err(Reject::Name)
    );
    assert_eq!(Program::new(""), Err(Reject::Query));
    assert_eq!(Program::new(&"x".repeat(8193)), Err(Reject::Query));
    assert_eq!(
        Program::new(LATEST).unwrap().with_bindings(&[""; 65]),
        Err(Reject::Bindings)
    );
    assert_eq!(Program::new(LATEST).unwrap().over_nodes(&[]), Err(Reject::Nodes));
    assert_eq!(sql.register("latest", Program::new(LATEST).unwrap()), Ok(()));
    assert_eq!(
        sql.register("latest", Program::new(LATEST).unwrap()),
        Err(Reject::Duplicate)
    );
    assert_eq!(sql.names().collect::<Vec<_>>(), ["latest"]);
    assert!(sql.unregister("latest"));
    assert!(!sql.unregister("latest"));

    // A snapshot the kernel never validated: the block source is not sql:<name>.
    let mut odd = external(vec![BlockSpec {
        kind: BlockKind::Sql,
        source: Some("feed:1".to_owned()),
        ..Default::default()
    }]);
    odd.input.blocks[0].params.insert("x".to_owned(), json!(1));
    let sub = Subscription {
        subscriber: w.consumer,
        position: 0,
        config: Arc::new(odd),
        principal: who("reader"),
    };
    let mut detector = ChangeDetector::new(sql);
    let changes = detector.poll(&[sub], &w.reader, 1);
    assert!(changes.is_empty());
    assert_eq!(detector.tracked(), 1);
    w.close();
}

#[test]
fn rows_and_bytes_are_bounded_and_say_so() {
    let mut w = World::new("bounds");
    let mut sql = SqlSource::with_limits(
        {
            let h = w.consumer;
            let principal = who("reader");
            move |turn: &Turn| (turn.source() == h).then(|| principal.clone())
        },
        TextLimits {
            max_rows: 3,
            max_bytes: 4096,
        },
    );
    sql.register("latest", Program::new(EVERYTHING).unwrap())
        .unwrap();
    for i in 0..10 {
        w.commit(w.source, say(&format!("m{i}")));
    }
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let t = w.turn(w.consumer);

    // Row limit: the first three rows of eleven, marked as cut.
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    assert!(text.truncated());
    assert_eq!(
        text.text(),
        format!(
            "[sql] rows: 3 of 11 (truncated)\n{}\n{}\n{}\n",
            item_line(1, "stable", "system"),
            item_line(2, "m0", "assistant"),
            item_line(3, "m1", "assistant"),
        )
    );

    // Byte limit: the whole text stays within it, the line that would cross
    // it is cut, and the header counts what was shown.
    let mut narrow = SqlSource::with_limits(
        {
            let h = w.consumer;
            let principal = who("reader");
            move |turn: &Turn| (turn.source() == h).then(|| principal.clone())
        },
        TextLimits {
            max_rows: 64,
            max_bytes: 300,
        },
    );
    narrow
        .register("latest", Program::new(EVERYTHING).unwrap())
        .unwrap();
    let text = narrow.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    let rendered = text.text();
    assert!(text.truncated());
    assert!(rendered.len() <= 300, "{}", rendered.len());
    let lines: Vec<&str> = rendered.lines().collect();
    assert_eq!(lines[0], "[sql] rows: 6 of 11 (truncated)");
    assert_eq!(lines.len(), 7);
    assert_eq!(lines[1], item_line(1, "stable", "system"));
    for (line, cp) in lines[2..6].iter().zip(2..6) {
        assert_eq!(*line, item_line(cp, &format!("m{}", cp - 2), "assistant"));
    }
    let sixth = item_line(6, "m4", "assistant");
    assert!(sixth.starts_with(lines[6]), "{lines:?}");
    assert!(lines[6].len() < sixth.len());
    w.k.fail(t);

    // A limit no row fits: the single row is cut at a character boundary.
    w.commit(w.source, say(&"é".repeat(400)));
    w.flush();
    let t = w.turn(w.consumer);
    let mut tiny = SqlSource::with_limits(
        {
            let h = w.consumer;
            let principal = who("reader");
            move |turn: &Turn| (turn.source() == h).then(|| principal.clone())
        },
        TextLimits {
            max_rows: 1,
            max_bytes: 1,
        },
    );
    tiny.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    assert_eq!(
        tiny.limits(),
        TextLimits {
            max_rows: 1,
            max_bytes: TextLimits::MIN_BYTES
        }
    );
    let text = tiny.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    let rendered = text.text();
    assert!(text.truncated());
    assert!(rendered.len() <= TextLimits::MIN_BYTES, "{}", rendered.len());
    assert_eq!(
        rendered,
        format!("[sql] rows: 1 of 1 (truncated)\n[\"{}\n", "é".repeat(111))
    );

    // A host may tighten the limits, never loosen them past the maximum.
    let loose = SqlSource::with_limits(
        |_| None,
        TextLimits {
            max_rows: 100_000,
            max_bytes: 1 << 30,
        },
    );
    assert_eq!(loose.limits(), TextLimits::MAX);
    w.k.fail(t);
    w.close();
}

#[test]
fn an_unauthorized_caller_learns_nothing() {
    let mut w = World::with_blocks(
        "acl",
        vec![
            sql_block("latest"),
            sql_block("pinned"),
            sql_block("payloads"),
            sql_block("segments"),
            sql_block("schema"),
            sql_block("random"),
        ],
    );
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    sql.register(
        "pinned",
        Program::new(LATEST).unwrap().over_nodes(&[2]).unwrap(),
    )
    .unwrap();
    sql.register("payloads", Program::new("SELECT * FROM payloads").unwrap())
        .unwrap();
    sql.register(
        "segments",
        Program::new("SELECT * FROM segments").unwrap(),
    )
    .unwrap();
    sql.register("schema", Program::new("SELECT name FROM sqlite_master").unwrap())
        .unwrap();
    sql.register("random", Program::new("SELECT random()").unwrap())
        .unwrap();
    w.commit(w.source, say("secret"));
    w.flush();
    let block = SqlBlock::of(text_feed(0));

    // No grant: no node of a non-empty archive is readable.
    let t = w.turn(w.consumer);
    for feed in 0..6 {
        let text = sql.text_for(&t, SqlBlock::of(text_feed(feed)), &w.reader);
        assert_eq!(text, SqlText::Failed("not authorized".to_owned()));
        assert_eq!(text.text(), "[sql] failed: not authorized");
    }

    // A grant on the root only. The pinned node 2 stays out of reach, and
    // what the unpinned query sees does not contain it.
    w.grant("reader", 1, Scope::Node);
    let text = sql.text_for(&t, block, &w.reader);
    assert_eq!(rows(&text), one("stable"));
    let text = sql.text_for(&t, SqlBlock::of(text_feed(1)), &w.reader);
    assert_eq!(text, SqlText::Failed("not authorized".to_owned()));
    assert!(!text.text().contains("secret"));

    // Clearance is a second gate on the same grant.
    w.grant("reader", 1, Scope::Branch);
    w.reader.label(2, None, Some(1)).unwrap();
    let text = sql.text_for(&t, SqlBlock::of(text_feed(1)), &w.reader);
    assert_eq!(text, SqlText::Failed("not authorized".to_owned()));
    let text = sql.text_for(&t, block, &w.reader);
    assert_eq!(rows(&text), one("stable"));
    w.reader.label(2, None, Some(0)).unwrap();

    // The whole branch: both queries read the commit.
    let text = sql.text_for(&t, block, &w.reader);
    assert_eq!(rows(&text), one("secret"));
    let text = sql.text_for(&t, SqlBlock::of(text_feed(1)), &w.reader);
    assert_eq!(rows(&text), one("secret"));

    // What the restricted surface does not expose is denied to every caller:
    // a table of the archive it hides, its schema, a function it does not list.
    for feed in 2..6 {
        let text = sql.text_for(&t, SqlBlock::of(text_feed(feed)), &w.reader);
        assert_eq!(text, SqlText::Failed("not authorized".to_owned()), "{feed}");
    }
    let mut host = SqlSource::new(|_| Some(Principal::host()));
    host.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    host.register("payloads", Program::new("SELECT * FROM payloads").unwrap())
        .unwrap();
    let text = host.text_for(&t, SqlBlock::of(text_feed(2)), &w.reader);
    assert_eq!(text, SqlText::Failed("not authorized".to_owned()));

    // A pinned node that is not archived reads like a denied one.
    let mut gone = SqlSource::new(|_| Some(who("reader")));
    gone.register(
        "latest",
        Program::new(LATEST).unwrap().over_nodes(&[99]).unwrap(),
    )
    .unwrap();
    let text = gone.text_for(&t, block, &w.reader);
    assert_eq!(text, SqlText::Failed("not authorized".to_owned()));

    // A round whose identity the host does not resolve is denied.
    let mut deny = SqlSource::new(|_| None);
    deny.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let text = deny.text_for(&t, block, &w.reader);
    assert_eq!(text, SqlText::Failed("not authorized".to_owned()));
    w.k.fail(t);
    w.close();
}

#[test]
fn a_round_reads_what_was_just_committed() {
    let mut w = World::new("fresh");
    let mut sql = patient_source_for(w.consumer, "reader", Duration::from_secs(10));
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let block = SqlBlock::of(text_feed(0));
    // A first commit is on disk; the grant that opens it follows.
    w.commit(w.source, say("zero"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);

    // The commit of the previous round is handed to the writer, not yet on
    // disk: the next round waits for it and reads it.
    let cp = w.round(w.source, say("one"));
    sql.enqueue(&w.writer, cp).unwrap();
    let t = w.turn(w.consumer);
    assert!(!sql.caught_up(&w.writer));
    let text = sql.text_for_fresh(&t, block, &w.reader, &w.writer, Duration::from_secs(10));
    assert_eq!(rows(&text), one("one"));
    // The barrier it waited for covers that commit: from now on the
    // non-blocking entry reads the same text.
    assert!(sql.caught_up(&w.writer));
    assert_eq!(
        rows(&sql.text_for_now(&t, block, &w.reader, &w.writer)),
        one("one")
    );
    w.k.fail(t);

    // The same again, this time with two commits behind the round.
    for text in ["two", "three"] {
        let cp = w.round(w.source, say(text));
        sql.enqueue(&w.writer, cp).unwrap();
    }
    let t = w.turn(w.consumer);
    let text = sql.text_for_fresh(&t, block, &w.reader, &w.writer, Duration::from_secs(10));
    assert_eq!(rows(&text), one("three"));
    w.k.fail(t);
    w.close();
}

#[test]
fn fresh_barriers_on_the_same_archive_account_for_each_queue_separately() {
    let mut w = World::new("same-archive");
    let mut sql = patient_source_for(w.consumer, "reader", Duration::from_secs(10));
    sql.register("latest", Program::new(LATEST).unwrap()).unwrap();
    let block = SqlBlock::of(text_feed(0));
    w.commit(w.source, say("zero"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let other = Arc::new(Writer::start(Archive::open(&w.path).unwrap(), 2));
    assert_eq!(w.writer.key(), other.key());

    let cp = w.round(w.source, say("one"));
    sql.enqueue(&w.writer, cp).unwrap();
    w.flush(); // Physically visible, still unconfirmed by this source.
    let t = w.turn(w.consumer);
    let text = sql.text_for_fresh(&t, block, &w.reader, &other, Duration::from_secs(10));
    assert_eq!(rows(&text), one("one"));
    assert_eq!(sql.progress(&w.writer), (1, 0));
    assert_eq!(sql.progress(&other), (0, 0));
    assert_eq!(sql.text_for_now(&t, block, &w.reader, &w.writer), not_visible());
    assert!(sql.barrier(&w.writer));
    assert_eq!(sql.progress(&w.writer), (1, 1));
    w.k.fail(t);

    // Retire the confirmed queue and continue on the same archive.
    let old = std::mem::replace(&mut w.writer, other);
    Arc::try_unwrap(old).ok().unwrap().finish().unwrap();
    let cp = w.round(w.source, say("two"));
    sql.enqueue(&w.writer, cp).unwrap();
    assert_eq!(sql.progress(&w.writer), (1, 0));
    assert!(sql.barrier(&w.writer));
    assert_eq!(sql.progress(&w.writer), (1, 1));
    w.close();
}

#[test]
fn a_round_says_not_yet_visible_instead_of_returning_an_older_value() {
    let mut w = World::new("behind");
    let mut sql = patient_source_for(w.consumer, "reader", Duration::from_secs(10));
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let block = SqlBlock::of(text_feed(0));
    w.commit(w.source, say("zero"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);

    // Another writer holds the archive: the commit of the previous round is
    // handed to the writer and cannot reach the file.
    let lock = rusqlite::Connection::open(&w.path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cp = w.round(w.source, say("two"));
    sql.enqueue(&w.writer, cp).unwrap();
    let t = w.turn(w.consumer);
    // What the archive holds is still the old value ...
    assert_eq!(rows(&sql.text_for(&t, block, &w.reader)), one("zero"));
    // ... which neither entry that promises freshness passes off as current:
    // without waiting, after a short budget, and after a long one.
    assert_eq!(
        sql.text_for_now(&t, block, &w.reader, &w.writer),
        SqlText::Failed("not yet visible".to_owned())
    );
    for budget in [
        Duration::ZERO,
        Duration::from_millis(20),
        Duration::from_secs(10),
    ] {
        let text = sql.text_for_fresh(&t, block, &w.reader, &w.writer, budget);
        assert_eq!(text, SqlText::Failed("not yet visible".to_owned()));
        assert_eq!(text.text(), "[sql] failed: not yet visible");
    }
    assert!(!sql.caught_up(&w.writer));
    // A block that is not wired needs no archive at all.
    let text = sql.text_for_fresh(
        &t,
        SqlBlock::of(text_feed(9)),
        &w.reader,
        &w.writer,
        Duration::from_secs(10),
    );
    assert_eq!(
        text,
        SqlText::NotWired("input.blocks has no block at position 9".to_owned())
    );
    w.k.fail(t);
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    w.close();
}

#[test]
fn a_zero_budget_and_the_non_blocking_entry_start_no_barrier() {
    let mut w = World::new("zero");
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let block = SqlBlock::of(text_feed(0));
    w.commit(w.source, say("zero"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let cp = w.round(w.source, say("one"));
    sql.enqueue(&w.writer, cp).unwrap();
    let t = w.turn(w.consumer);

    assert_eq!(sql.barriers_started(), 0);
    assert!(!sql.barrier_pending());
    for _ in 0..3 {
        assert_eq!(
            sql.text_for_fresh(&t, block, &w.reader, &w.writer, Duration::ZERO),
            SqlText::Failed("not yet visible".to_owned())
        );
    }
    assert_eq!(
        sql.text_for_now(&t, block, &w.reader, &w.writer),
        SqlText::Failed("not yet visible".to_owned())
    );
    assert_eq!(sql.barriers_started(), 0);
    assert!(!sql.barrier_pending());

    // The writer drains on its own, but only a barrier of this source records
    // that: until the host's waiting queue runs one, the non-blocking entry
    // keeps saying so rather than reading whatever the file holds by then.
    w.writer.wait_visible().unwrap();
    assert_eq!(
        sql.text_for_now(&t, block, &w.reader, &w.writer),
        SqlText::Failed("not yet visible".to_owned())
    );
    assert!(sql.barrier(&w.writer));
    assert_eq!(
        rows(&sql.text_for_now(&t, block, &w.reader, &w.writer)),
        one("one")
    );
    assert_eq!(sql.barriers_started(), 0);
    w.k.fail(t);
    w.close();
}

#[test]
fn a_body_that_exactly_fills_the_budget_is_not_overflowed() {
    let mut w = World::new("exact");
    let identity = {
        let (h, principal) = (w.consumer, who("reader"));
        move |turn: &Turn| (turn.source() == h).then(|| principal.clone())
    };
    let mut sql = SqlSource::with_limits(
        identity,
        TextLimits {
            max_rows: 64,
            max_bytes: 260,
        },
    );
    sql.register("latest", Program::new(NEWEST_ITEMS).unwrap())
        .unwrap();
    // The header of two rows takes 31 bytes, so the body may take 229: the
    // first line takes exactly that, and the second, a long one, has no room.
    w.commit(
        w.source,
        vec![
            json!({"role":"assistant","content":"a".repeat(224)}),
            json!({"role":"assistant","content":"b".repeat(1000)}),
        ],
    );
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let t = w.turn(w.consumer);
    let text = sql.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    let rendered = text.text();
    assert!(text.truncated());
    assert!(rendered.len() <= 260, "{}", rendered.len());
    assert_eq!(
        rendered,
        format!("[sql] rows: 1 of 2 (truncated)\n[\"{}\"]\n", "a".repeat(224))
    );
    // The line with no room is neither written nor counted.
    assert_eq!(rendered.lines().count(), 2);
    w.k.fail(t);

    // Two lines of 124 bytes fill a body budget of 248 exactly; a third line
    // follows.
    let identity = {
        let (h, principal) = (w.consumer, who("reader"));
        move |turn: &Turn| (turn.source() == h).then(|| principal.clone())
    };
    let mut three = SqlSource::with_limits(
        identity,
        TextLimits {
            max_rows: 64,
            max_bytes: 279,
        },
    );
    three
        .register("latest", Program::new(NEWEST_ITEMS).unwrap())
        .unwrap();
    w.commit(
        w.source,
        (0..3)
            .map(|_| json!({"role":"assistant","content":"x".repeat(119)}))
            .collect(),
    );
    w.flush();
    let t = w.turn(w.consumer);
    let text = three.text_for(&t, SqlBlock::of(text_feed(0)), &w.reader);
    let rendered = text.text();
    assert!(text.truncated());
    assert_eq!(rendered.len(), 279);
    assert_eq!(
        rendered,
        format!(
            "[sql] rows: 2 of 3 (truncated)\n[\"{}\"]\n[\"{}\"]\n",
            "x".repeat(119),
            "x".repeat(119)
        )
    );
    w.k.fail(t);
    w.close();
}

#[test]
fn a_barrier_answer_belongs_to_one_call_and_one_writer() {
    let mut a = World::new("answers-a");
    let mut b = World::new("answers-b");
    for w in [&mut a, &mut b] {
        w.commit(w.source, say("zero"));
        w.flush();
        w.grant("reader", 1, Scope::Branch);
    }
    let (ca, cb, principal) = (a.consumer, b.consumer, who("reader"));
    let mut sql = SqlSource::with_options(
        move |turn: &Turn| [ca, cb].contains(&turn.source()).then(|| principal.clone()),
        TextLimits::default(),
        Duration::from_secs(30),
    );
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let block = SqlBlock::of(text_feed(0));
    // A second query connection to each archive, for the waiting calls. Both
    // are opened while nothing holds an archive.
    let (reader_a, reader_b) = (
        Mutex::new(Archive::open(&a.path).unwrap()),
        Mutex::new(Archive::open(&b.path).unwrap()),
    );
    let (mut writer_a, writer_b) = (Arc::clone(&a.writer), Arc::clone(&b.writer));

    // What one writer has committed says nothing about the other.
    let cp = a.round(a.source, say("one"));
    sql.enqueue(&a.writer, cp).unwrap();
    assert!(!sql.caught_up(&a.writer));
    assert!(sql.caught_up(&b.writer));
    assert!(sql.barrier(&b.writer));
    assert!(!sql.caught_up(&a.writer));
    let (ta, tb) = (a.turn(a.consumer), b.turn(b.consumer));
    assert_eq!(
        sql.text_for_now(&ta, block, &a.reader, &a.writer),
        not_visible()
    );
    assert_eq!(
        rows(&sql.text_for_now(&tb, block, &b.reader, &b.writer)),
        one("zero")
    );
    a.k.fail(ta);
    b.k.fail(tb);
    // A's own barrier covers A's commit.
    assert!(sql.barrier(&a.writer));
    assert!(sql.caught_up(&a.writer));
    let ta = a.turn(a.consumer);
    assert_eq!(
        rows(&sql.text_for_now(&ta, block, &a.reader, &a.writer)),
        one("one")
    );
    a.k.fail(ta);

    // B's call succeeds first. Then another writer holds A's archive: A's
    // writer stops with the commit of `two` still owed, so A's own barrier
    // fails. B's earlier answer must not stand in for it.
    let tb = b.turn(b.consumer);
    assert_eq!(
        rows(&sql.text_for_fresh(&tb, block, &b.reader, &b.writer, Duration::from_secs(30))),
        one("zero")
    );
    b.k.fail(tb);
    let lock_a = rusqlite::Connection::open(&a.path).unwrap();
    lock_a.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cp = a.round(a.source, say("two"));
    sql.enqueue(&a.writer, cp).unwrap();
    let ta = a.turn(a.consumer);
    // What A's archive holds is still the old value ...
    assert_eq!(rows(&sql.text_for(&ta, block, &a.reader)), one("one"));
    // ... and neither entry passes it off as current.
    assert_eq!(
        sql.text_for_now(&ta, block, &a.reader, &a.writer),
        not_visible()
    );
    assert_eq!(
        sql.text_for_fresh(&ta, block, &a.reader, &a.writer, Duration::from_secs(30)),
        not_visible()
    );
    a.k.fail(ta);

    // Two calls wait at once, A's on a writer that has stopped and B's on one
    // that is healthy. Repeated, so that every interleaving of the two
    // answers is met: B's success never reaches A's call.
    let (ta, tb) = (a.turn(a.consumer), b.turn(b.consumer));
    for _ in 0..16 {
        let (ra, rb) = both(&sql, &ta, &tb, &reader_a, &reader_b, &writer_a, &writer_b);
        assert_eq!(ra, not_visible());
        assert_eq!(rows(&rb), one("zero"));
    }
    a.k.fail(ta);
    b.k.fail(tb);
    // B's barriers covered B only: A is still owed its commit.
    assert!(!sql.caught_up(&a.writer));
    assert!(sql.caught_up(&b.writer));

    // The other way round: A gets a fresh writer, B's is the one that is
    // locked out, and A has a commit of its own to wait for. A's success
    // never reaches B's call, and B's failure never reaches A's.
    lock_a.execute_batch("ROLLBACK").unwrap();
    drop(lock_a);
    a.writer = Arc::new(Writer::start(Archive::open(&a.path).unwrap(), 256));
    writer_a = Arc::clone(&a.writer);
    let lock_b = rusqlite::Connection::open(&b.path).unwrap();
    lock_b.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cp = b.round(b.source, say("two"));
    sql.enqueue(&b.writer, cp).unwrap();
    let cp = a.round(a.source, say("three"));
    sql.enqueue(&a.writer, cp).unwrap();
    let (ta, tb) = (a.turn(a.consumer), b.turn(b.consumer));
    for _ in 0..16 {
        let (ra, rb) = both(&sql, &ta, &tb, &reader_a, &reader_b, &writer_a, &writer_b);
        assert_eq!(rows(&ra), one("three"));
        assert_eq!(rb, not_visible());
    }
    a.k.fail(ta);
    b.k.fail(tb);
    // A's barriers covered A only: B is still owed its commit.
    assert!(sql.caught_up(&a.writer));
    assert!(!sql.caught_up(&b.writer));
    lock_b.execute_batch("ROLLBACK").unwrap();
    drop(lock_b);
    drop(writer_a);
    drop(writer_b);
    a.close();
    b.close();
}

#[test]
fn dropping_a_source_never_waits_for_a_barrier() {
    let mut w = World::new("drop");
    w.commit(w.source, say("zero"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let stall = stall_inserts(&w.path);
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let cp = w.round(w.source, say("one"));
    sql.enqueue(&w.writer, cp).unwrap();
    let t = w.turn(w.consumer);
    let block = SqlBlock::of(text_feed(0));

    // The writer has a slow insert to get through: the call runs out of its
    // tiny budget and leaves a helper waiting on the writer.
    assert_eq!(
        sql.text_for_fresh(&t, block, &w.reader, &w.writer, Duration::from_millis(1)),
        not_visible()
    );
    assert_eq!(sql.barriers_started(), 1);
    assert!(sql.barrier_pending());
    let committed = w.writer.visible();

    // Dropping the source does not wait for that helper: it returns while
    // the writer is still busy, with nothing committed since.
    let started = Instant::now();
    drop(sql);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(2), "drop took {elapsed:?}");
    assert_eq!(w.writer.visible(), committed);

    // The helper finishes on its own once the writer gets through.
    w.k.fail(t);
    w.writer.wait_visible().unwrap();
    stall.execute_batch("DROP TRIGGER slow").unwrap();
    drop(stall);
    w.close();
}

#[test]
fn a_change_is_reported_once_and_never_again() {
    let mut w = World::with_blocks("once", vec![sql_block("newest")]);
    let mut sql = source_for(w.consumer, "reader");
    sql.register("newest", Program::new(NEWEST).unwrap())
        .unwrap();
    let mut detector = ChangeDetector::new(sql);
    let sub = w.subscription(w.consumer, 0, "reader");

    // The first result is the baseline.
    w.commit(w.source, say("a"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    assert!(poll(&mut detector, &sub, &w, 10).is_empty());

    // One change, one report; the same text again is not a change.
    w.commit(w.source, say("b"));
    w.flush();
    let changes = poll(&mut detector, &sub, &w, 20);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].subscriber, w.consumer);
    assert_eq!(changes[0].position, 0);
    assert_eq!(changes[0].at_us, 20);
    assert_eq!(changes[0].fingerprint.state(), State::Rows);
    assert_eq!(changes[0].fingerprint, Fingerprint::of(&changes[0].text));
    assert_eq!(rows(&changes[0].text), one("b"));
    assert!(poll(&mut detector, &sub, &w, 30).is_empty());
    assert!(poll(&mut detector, &sub, &w, 40).is_empty());

    // Several commits between two polls merge into one report, of the latest.
    for text in ["c", "d", "e"] {
        w.commit(w.source, say(text));
    }
    w.flush();
    let changes = poll(&mut detector, &sub, &w, 50);
    assert_eq!(changes.len(), 1);
    assert_eq!(rows(&changes[0].text), one("e"));
    assert!(poll(&mut detector, &sub, &w, 60).is_empty());

    // Back to a value it was already shown: not reported again.
    w.commit(w.source, say("a"));
    w.flush();
    assert!(poll(&mut detector, &sub, &w, 70).is_empty());
    w.commit(w.source, say("b"));
    w.flush();
    assert!(poll(&mut detector, &sub, &w, 80).is_empty());
    w.commit(w.source, say("e"));
    w.flush();
    assert!(poll(&mut detector, &sub, &w, 90).is_empty());
    assert_eq!(detector.tracked(), 1);

    // A forgotten subscription starts over at its next result.
    assert!(detector.forget(w.consumer, 0));
    assert!(!detector.forget(w.consumer, 0));
    assert!(poll(&mut detector, &sub, &w, 100).is_empty());
    w.commit(w.source, say("f"));
    w.flush();
    assert_eq!(poll(&mut detector, &sub, &w, 110).len(), 1);
    w.close();
}

#[test]
fn empty_and_rows_are_different_results() {
    let mut w = World::new("empty");
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(NEWEST_X).unwrap())
        .unwrap();
    let mut detector = ChangeDetector::new(sql);
    let sub = w.subscription(w.consumer, 0, "reader");

    // The newest commit does not say x: the query succeeds with no row.
    w.commit(w.source, say("a"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    assert!(poll(&mut detector, &sub, &w, 1).is_empty());

    // Empty to rows is a change, although neither text repeats the other.
    w.commit(w.source, say("x"));
    w.flush();
    let changes = poll(&mut detector, &sub, &w, 2);
    assert_eq!(
        changes
            .iter()
            .map(|c| (c.fingerprint.state(), c.text.clone()))
            .collect::<Vec<_>>(),
        [(
            State::Rows,
            SqlText::Rows {
                text: "[sql] rows: 1\n[\"x\"]\n".to_owned(),
                truncated: false
            }
        )]
    );
    assert!(poll(&mut detector, &sub, &w, 3).is_empty());

    // Rows to empty is a change too, back to a result it has already seen.
    w.commit(w.source, say("y"));
    w.flush();
    assert!(poll(&mut detector, &sub, &w, 4).is_empty());

    // And on to rows again: the same rows it was shown, so nothing.
    w.commit(w.source, say("x"));
    w.flush();
    assert!(poll(&mut detector, &sub, &w, 5).is_empty());
    assert_ne!(
        Fingerprint::of(&SqlText::Empty),
        Fingerprint::of(&SqlText::Rows {
            text: "[sql] rows: 0\n".to_owned(),
            truncated: false
        })
    );
    w.close();
}

#[test]
fn wiring_a_block_is_a_change() {
    let mut w = World::new("wiring-change");
    let sql = source_for(w.consumer, "reader");
    w.commit(w.source, say("x"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    let mut detector = ChangeDetector::new(sql);
    let sub = w.subscription(w.consumer, 0, "reader");

    // No Program is registered: the block is not wired. Its first result is
    // the baseline.
    assert!(poll(&mut detector, &sub, &w, 1).is_empty());

    // The host registers the Program the block names.
    detector
        .source_mut()
        .register("latest", Program::new(NEWEST_X).unwrap())
        .unwrap();
    let changes = poll(&mut detector, &sub, &w, 2);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].fingerprint.state(), State::Rows);
    assert_eq!(rows(&changes[0].text), one("x"));
    assert!(poll(&mut detector, &sub, &w, 3).is_empty());

    // Dropping it again is a change back to a result it has already seen.
    assert!(detector.source_mut().unregister("latest"));
    assert!(poll(&mut detector, &sub, &w, 4).is_empty());
    w.close();
}

#[test]
fn two_subscribers_of_one_program_are_independent() {
    let mut w = World::with_blocks("two", vec![sql_block("latest"), sql_block("latest")]);
    let other = reg(&mut w.k, 2, external(vec![sql_block("latest")]));
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(LATEST).unwrap())
        .unwrap();
    let mut detector = ChangeDetector::new(sql);
    let a = w.subscription(w.consumer, 0, "reader");
    let b = w.subscription(other, 0, "reader");
    let c = w.subscription(w.consumer, 1, "reader");

    w.commit(w.source, say("a"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    assert!(detector.poll(std::slice::from_ref(&a), &w.reader, 1).is_empty());

    // Only the first subscriber has seen the old value.
    w.commit(w.source, say("b"));
    w.flush();
    assert_eq!(detector.poll(std::slice::from_ref(&a), &w.reader, 2).len(), 1);
    assert!(detector.poll(std::slice::from_ref(&b), &w.reader, 2).is_empty());
    assert!(detector.poll(std::slice::from_ref(&c), &w.reader, 2).is_empty());

    // Each of the three is told once, and once more when the value changes.
    w.commit(w.source, say("c"));
    w.flush();
    let changes = detector.poll(&[a.clone(), b.clone(), c.clone()], &w.reader, 3);
    let told: Vec<(Handle, u32)> = changes
        .iter()
        .map(|change| (change.subscriber, change.position))
        .collect();
    assert_eq!(told, [(w.consumer, 0), (other, 0), (w.consumer, 1)]);
    assert!(changes.iter().all(|change| rows(&change.text) == one("c")));
    assert!(
        detector
            .poll(&[a.clone(), b.clone(), c.clone()], &w.reader, 4)
            .is_empty()
    );
    assert_eq!(detector.tracked(), 3);

    // One subscriber listed twice in a batch is polled once.
    w.commit(w.source, say("d"));
    w.flush();
    let changes = detector.poll(&[a.clone(), a.clone(), b.clone()], &w.reader, 5);
    assert_eq!(changes.len(), 2);

    // A different identity reads the same Program differently.
    let stranger = Subscription {
        principal: who("stranger"),
        ..b.clone()
    };
    let changes = detector.poll(&[stranger], &w.reader, 6);
    assert_eq!(changes.len(), 1);
    assert_eq!(
        changes[0].text,
        SqlText::Failed("not authorized".to_owned())
    );
    w.close();
}

#[test]
fn a_reported_result_that_left_the_memory_is_new_again_but_the_baseline_is_not() {
    let mut w = World::new("memory");
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(NEWEST).unwrap())
        .unwrap();
    // One reported result is remembered: each report replaces the one before.
    let mut detector = ChangeDetector::with_memory(sql, 1);
    let sub = w.subscription(w.consumer, 0, "reader");

    w.commit(w.source, say("a"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    assert!(poll(&mut detector, &sub, &w, 1).is_empty());
    w.commit(w.source, say("b"));
    w.flush();
    assert_eq!(poll(&mut detector, &sub, &w, 2).len(), 1);
    w.commit(w.source, say("c"));
    w.flush();
    assert_eq!(poll(&mut detector, &sub, &w, 3).len(), 1);
    // `b` left the window when `c` was reported: it is new again, once.
    w.commit(w.source, say("b"));
    w.flush();
    assert_eq!(poll(&mut detector, &sub, &w, 4).len(), 1);
    assert!(poll(&mut detector, &sub, &w, 5).is_empty());
    // The baseline is never evicted: going back to it is not a change.
    w.commit(w.source, say("a"));
    w.flush();
    assert!(poll(&mut detector, &sub, &w, 6).is_empty());
    // `c` left the window when `b` came back.
    w.commit(w.source, say("c"));
    w.flush();
    assert_eq!(poll(&mut detector, &sub, &w, 7).len(), 1);
    w.close();
}

#[test]
fn an_unbounded_memory_never_reports_a_result_twice() {
    let mut w = World::new("lossless");
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(NEWEST).unwrap())
        .unwrap();
    let mut detector = ChangeDetector::with_memory(sql, usize::MAX);
    let sub = w.subscription(w.consumer, 0, "reader");

    w.commit(w.source, say("a"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    assert!(poll(&mut detector, &sub, &w, 1).is_empty());
    for (at, text) in ["b", "c", "d"].into_iter().enumerate() {
        w.commit(w.source, say(text));
        w.flush();
        let changes = poll(&mut detector, &sub, &w, 2 + at as u64);
        assert_eq!(changes.len(), 1);
        assert_eq!(rows(&changes[0].text), one(text));
    }
    // Every result it was shown, again and in another order.
    for (at, text) in ["a", "b", "c", "d", "b", "a"].into_iter().enumerate() {
        w.commit(w.source, say(text));
        w.flush();
        assert!(poll(&mut detector, &sub, &w, 10 + at as u64).is_empty());
    }
    w.close();
}

#[test]
fn the_subscription_polled_longest_ago_is_forgotten_at_the_limit() {
    let mut w = World::with_blocks(
        "tracks",
        vec![sql_block("latest"), sql_block("latest"), sql_block("latest")],
    );
    let mut sql = source_for(w.consumer, "reader");
    sql.register("latest", Program::new(NEWEST).unwrap())
        .unwrap();
    let mut detector = ChangeDetector::with_track_limit(sql, 2);
    let a = w.subscription(w.consumer, 0, "reader");
    let b = w.subscription(w.consumer, 1, "reader");
    let c = w.subscription(w.consumer, 2, "reader");

    w.commit(w.source, say("a"));
    w.flush();
    w.grant("reader", 1, Scope::Branch);
    assert!(detector.poll(&[a.clone(), b.clone()], &w.reader, 1).is_empty());
    w.commit(w.source, say("b"));
    w.flush();
    assert_eq!(detector.poll(std::slice::from_ref(&a), &w.reader, 2).len(), 1);

    // `c` is new at the limit of two: `b`, polled longest ago, is forgotten.
    assert!(detector.poll(std::slice::from_ref(&c), &w.reader, 3).is_empty());
    assert_eq!(detector.tracked(), 2);
    w.commit(w.source, say("c"));
    w.flush();
    assert_eq!(detector.poll(std::slice::from_ref(&a), &w.reader, 4).len(), 1);

    // `b` starts over at what it sees now, and `c` makes room for it.
    assert!(detector.poll(std::slice::from_ref(&b), &w.reader, 5).is_empty());
    assert_eq!(detector.tracked(), 2);
    w.commit(w.source, say("d"));
    w.flush();
    // `b` remembers `c`; `a` remembers `a`, `b` and `c`.
    assert_eq!(detector.poll(std::slice::from_ref(&b), &w.reader, 6).len(), 1);
    assert_eq!(detector.poll(std::slice::from_ref(&a), &w.reader, 7).len(), 1);
    // `c` was forgotten in turn: it starts over at `d`.
    assert!(detector.poll(std::slice::from_ref(&c), &w.reader, 8).is_empty());
    assert_eq!(detector.tracked(), 2);
    w.close();
}

#[test]
fn program_source_and_text_limit_boundaries_match_the_documented_values() {
    // Program::new accepts queries of 1..=8192 bytes.
    assert_eq!(
        Program::new(&"q".repeat(8192)).map(|p| p.query().len()),
        Ok(8192)
    );
    assert_eq!(Program::new(&"q".repeat(8193)), Err(Reject::Query));

    // with_bindings accepts up to 64 text bindings in order.
    let bindings: Vec<String> = (0..64).map(|i| format!("b{i}")).collect();
    let refs: Vec<&str> = bindings.iter().map(String::as_str).collect();
    let program = Program::new(LATEST).unwrap().with_bindings(&refs).unwrap();
    assert_eq!(program.bindings(), bindings.as_slice());
    assert_eq!(
        Program::new(LATEST).unwrap().with_bindings(&["x"; 65]),
        Err(Reject::Bindings)
    );

    // over_nodes accepts 1..=4096 nodes and rejects none or too many.
    assert_eq!(
        Program::new(LATEST).unwrap().over_nodes(&[]),
        Err(Reject::Nodes)
    );
    let nodes: Vec<i64> = (1..=4096).collect();
    let pinned = Program::new(LATEST).unwrap().over_nodes(&nodes).unwrap();
    assert_eq!(
        pinned.scope(),
        &hyperreactor_kernel::sql_source::NodeScope::Nodes(nodes.clone())
    );
    let too_many: Vec<i64> = (1..=4097).collect();
    assert_eq!(
        Program::new(LATEST).unwrap().over_nodes(&too_many),
        Err(Reject::Nodes)
    );

    // Registration accepts names of 1..=124 ASCII identifier bytes and never overwrites.
    let mut sql = SqlSource::new(|_| None);
    for bad in ["", "has space", "a-b", "a:b", "a.b", "a/b", "é"] {
        assert_eq!(
            sql.register(bad, Program::new(LATEST).unwrap()),
            Err(Reject::Name),
            "{bad}"
        );
    }
    assert_eq!(sql.names().count(), 0, "rejected names are not recorded");
    let max_name = format!("_{}", "a".repeat(123));
    assert_eq!(max_name.len(), 124);
    let original = Program::new(LATEST).unwrap();
    assert_eq!(sql.register(&max_name, original.clone()), Ok(()));
    assert_eq!(
        sql.register(&max_name, Program::new("SELECT 1").unwrap()),
        Err(Reject::Duplicate)
    );
    assert_eq!(
        sql.program(&max_name),
        Some(&original),
        "a duplicate name never overwrites the registered Program"
    );
    assert_eq!(sql.names().collect::<Vec<_>>(), vec![max_name.as_str()]);
    assert_eq!(
        sql.register(&"a".repeat(125), Program::new(LATEST).unwrap()),
        Err(Reject::Name)
    );
    assert_eq!(sql.names().collect::<Vec<_>>(), vec![max_name.as_str()]);

    // TextLimits defaults are 64 rows / 4096 bytes; wait defaults to 50 ms and caps at 3600 s.
    assert_eq!(
        TextLimits::default(),
        TextLimits {
            max_rows: 64,
            max_bytes: 4096
        }
    );
    assert_eq!(sql.limits(), TextLimits::default());
    assert_eq!(
        sql.max_wait(),
        hyperreactor_kernel::sql_source::DEFAULT_MAX_WAIT
    );
    assert_eq!(
        hyperreactor_kernel::sql_source::DEFAULT_MAX_WAIT,
        Duration::from_millis(50)
    );
    assert_eq!(
        hyperreactor_kernel::sql_source::MAX_WAIT,
        Duration::from_secs(3600)
    );
    let short = SqlSource::with_options(|_| None, TextLimits::default(), Duration::from_millis(25));
    assert_eq!(short.max_wait(), Duration::from_millis(25));
    let capped =
        SqlSource::with_options(|_| None, TextLimits::default(), Duration::from_secs(7200));
    assert_eq!(capped.max_wait(), hyperreactor_kernel::sql_source::MAX_WAIT);
}
