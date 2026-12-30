#![cfg(feature = "sqlite")]
//! W6 host-level acceptance: model-entry Keep/Delete/Edit, SQL and Program
//! text blocks, async write-then-read, change signals and shared archive.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    archive_host::{ArchiveHost, RoundRef},
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, ProgramRef, Protocol, RenewMode, SignalSpec,
            SourceKind, TargetKind,
        },
    },
    entries::Access,
    history::{Principal, Verb},
    host::{
        Clock, Host, HostDeps, ManualClock,
        config::{ArchiveMode, HostConfig, ModelConfig, ScriptModelConfig, SqlProgramConfig},
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::RecordingDevice,
    },
    obs::EventKind,
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 1_000_000;

/// A transport that answers source rounds from a queue of terminal events and
/// consumer rounds (those carrying a SQL change signal) with an empty
/// completion. Requests are recorded for assertions.
#[derive(Clone)]
struct ChangeTransport {
    source: Arc<Mutex<VecDeque<Vec<TransportEvent>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ChangeTransport {
    fn new(source: Vec<Vec<TransportEvent>>) -> Self {
        Self {
            source: Arc::new(Mutex::new(source.into_iter().collect())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }
    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

/// The committed prefix text without host-generated volatile notice lines
/// (P01/P02 clock, Grace and aging hints). Those lines are appended to the
/// outbound request only and are not part of any CachePoint/prefix.
fn stable_prefix_text(request: &ModelRequest) -> String {
    plain_text(request)
        .lines()
        .filter(|line| {
            !line.starts_with("[HR_CLOCK]")
                && !line.starts_with("[TG_AGING]")
                && !line.starts_with("[SYS_GRACE]")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn plain_text(request: &ModelRequest) -> String {
    let mut out = String::new();
    for item in &request.input {
        if let Some(text) = item["content"].as_str() {
            out.push_str(text);
            out.push('\n');
        }
        if let Some(content) = item["content"].as_array() {
            for part in content {
                if let Some(text) = part["text"].as_str() {
                    out.push_str(text);
                    out.push('\n');
                }
            }
        }
        if let Some(output) = item["output"].as_str() {
            out.push_str(output);
            out.push('\n');
        }
    }
    out
}

impl ModelTransport for ChangeTransport {
    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request.clone());
        let text = plain_text(&request);
        let consumer = text.contains("\"source\":\"sql:source_latest\"");
        let events = if consumer {
            vec![TransportEvent::Completed { usage: None }]
        } else {
            self.source
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![TransportEvent::Failed {
                    error: "source script queue is empty".into(),
                }])
        };
        std::thread::spawn(move || {
            for event in events {
                let terminal = matches!(
                    event,
                    TransportEvent::Completed { .. }
                        | TransportEvent::Failed { .. }
                        | TransportEvent::Cancelled
                );
                if !sink.send(event) {
                    cancel.acknowledge();
                    return;
                }
                if terminal {
                    break;
                }
            }
            cancel.acknowledge();
        });
    }
}

/// One scripted source round per request, optionally delayed in real time so
/// a late ordinary round can race an Edit that started from the same prefix.
#[derive(Clone)]
struct DelayedTransport {
    scripts: Arc<Mutex<VecDeque<(u64, Vec<TransportEvent>)>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl DelayedTransport {
    fn new(scripts: Vec<(u64, Vec<TransportEvent>)>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(scripts.into_iter().collect())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelTransport for DelayedTransport {
    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        let (delay_ms, events) = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| (0, vec![TransportEvent::Failed { error: "script queue is empty".into() }]));
        std::thread::spawn(move || {
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            for event in events {
                let terminal = matches!(
                    event,
                    TransportEvent::Completed { .. }
                        | TransportEvent::Failed { .. }
                        | TransportEvent::Cancelled
                );
                if !sink.send(event) {
                    cancel.acknowledge();
                    return;
                }
                if terminal {
                    break;
                }
            }
            cancel.acknowledge();
        });
    }
}

struct World {
    host: Host,
    transport: ChangeTransport,
    now: u64,
    path: Option<PathBuf>,
}

impl World {
    fn new(
        mut config: HostConfig,
        source_events: Vec<Vec<TransportEvent>>,
        programs: ProgramRegistry,
    ) -> Self {
        config.tools.enabled = false;
        config.security.policy = open_policy();
        let device = Arc::new(RecordingDevice::default());
        let transport = ChangeTransport::new(source_events);
        let model_transport: Arc<dyn ModelTransport + Send + Sync> = Arc::new(transport.clone());
        let host = Host::new(
            config,
            HostDeps {
                device,
                output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
                model: Some(model_transport),
                bus: Default::default(),
                programs,
                runners: Vec::new(),
                clock: Arc::new(ManualClock::new(NOW)),
            },
        );
        Self {
            host,
            transport,
            now: NOW,
            path: None,
        }
    }

    fn step(&mut self, advance_us: u64) {
        self.now = self.now.saturating_add(advance_us);
        self.host.step(self.now);
    }

    fn deliver(&mut self, channel: &str) {
        self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
    }

    /// Step until no round is live and the archive writer has caught up, plus
    /// one extra pass so SQL change polling sees the committed result.
    fn settle(&mut self) {
        for _ in 0..40_000 {
            self.step(1_000);
            let rounds_idle = self.host.rounds().is_empty() && self.host.llm_rounds().is_empty();
            let archive_ready = !self.host.archive().is_wired() || self.host.archive().writes_ready();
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

    fn settle_rounds_only(&mut self, advance_us: u64) {
        for _ in 0..5_000 {
            self.step(advance_us);
            if self.host.rounds().is_empty() && self.host.llm_rounds().is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        panic!("rounds did not settle");
    }

    fn register(&mut self, slot: usize, config: TriggerConfig) -> Handle {
        self.host
            .register(slot, Ring::Reactor, Rights::ALL, Arc::new(config), self.now)
            .expect("trigger registers")
    }

    /// Register the triggers of a formally resolved configuration and issue
    /// their configured root grants through the same host path as `hr-host`.
    fn register_planned(
        &mut self,
        planned: &[hyperreactor_kernel::host::config::PlannedTrigger],
    ) -> HashMap<String, Handle> {
        let mut handles = HashMap::new();
        for trigger in planned {
            let handle = self
                .host
                .register(
                    trigger.slot,
                    trigger.ring,
                    trigger.rights,
                    trigger.config.clone(),
                    self.now,
                )
                .expect("planned trigger registers");
            handles.insert(trigger.id.clone(), handle);
        }
        for trigger in planned {
            for grant in &trigger.grants {
                let holder = handles[&grant.holder];
                let target = handles[&grant.target];
                self.host
                    .allow_root(holder, target, &grant.op)
                    .unwrap_or_else(|error| panic!("root grant {} failed: {error}", grant.op));
            }
        }
        handles
    }

    fn events(&self, kind: EventKind) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host
            .bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn refusals(&self) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.events(EventKind::Other("intent.refused".to_owned()))
    }
}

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

fn program_reporter() -> ProgramRegistry {
    program_reporter_with(Arc::new(|ctx: &mut ProgramCtx| {
        ctx.text("program says hi");
        Ok(())
    }))
}

fn program_reporter_with(body: hyperreactor_kernel::host::program::ProgramFn) -> ProgramRegistry {
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            17,
            ProgramLimits {
                concurrency: 4.try_into().unwrap(),
                pending_per_trigger: 8.try_into().unwrap(),
                default: ProgramPolicy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "report".to_owned(),
            access: Access::Concurrent(2.try_into().unwrap()),
            default: ProgramPolicy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(body),
        }),
    );
    registry
}

fn program_trigger(channel: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "report".to_owned(),
    });
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(1_000_000_000);
    config
}

fn sql_block(name: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Sql,
        source: Some(format!("sql:{name}")),
        ..Default::default()
    }
}

fn program_block(source: &str) -> BlockSpec {
    BlockSpec {
        kind: BlockKind::Program,
        source: Some(source.to_owned()),
        ..Default::default()
    }
}

fn add_sql(config: &mut HostConfig, name: &str, query: &str) {
    config.sql_programs.programs.insert(
        name.to_owned(),
        SqlProgramConfig {
            query: query.to_owned(),
            bindings: Vec::new(),
            nodes: None,
        },
    );
}

/// One planned Trigger entry for a formal `HostConfig::check` run.
fn plan_trigger(
    config: TriggerConfig,
    slot: usize,
    ring: &str,
    grants: &[(&str, &str, &str)],
) -> Value {
    let mut value = serde_json::to_value(config).expect("trigger serializes");
    let object = value.as_object_mut().expect("trigger is an object");
    if let Some(identity) = object.get_mut("identity").and_then(|value| value.as_object_mut()) {
        identity.insert("ring".to_owned(), json!(ring));
    }
    object.insert("slot".to_owned(), json!(slot));
    object.insert("ring".to_owned(), json!(ring));
    object.insert(
        "root_grants".to_owned(),
        json!(grants
            .iter()
            .map(|(holder, target, right)| json!({
                "holder": holder,
                "target": target,
                "right": right,
            }))
            .collect::<Vec<_>>()),
    );
    value
}

fn source_events_text(values: &[&str]) -> Vec<Vec<TransportEvent>> {
    values
        .iter()
        .map(|value| {
            vec![
                TransportEvent::TextDelta((*value).to_owned()),
                TransportEvent::Completed { usage: None },
            ]
        })
        .collect()
}

fn call(call_id: &str, name: &str, arguments: &str) -> TransportEvent {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn completed() -> TransportEvent {
    TransportEvent::Completed { usage: None }
}

fn revoke_all(host: &mut Host, holder: &str, verb: Verb) {
    let archive = host
        .harness_mut()
        .archive_mut()
        .expect("the harness shares the archive");
    let ids: Vec<i64> = archive
        .grants_of(holder)
        .unwrap()
        .into_iter()
        .filter(|grant| grant.verb == verb)
        .map(|grant| grant.id)
        .collect();
    for id in ids {
        archive.revoke_grant(&Principal::host(), id).unwrap();
    }
}

fn temp_db(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("hyperreact-w6-tests");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!(
        "{tag}-{}-{}.sqlite",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn cleanup(path: &PathBuf) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
// ---------------------------------------------------------------------------
// W6.3 model-entry Keep / Delete / Edit
// ---------------------------------------------------------------------------

#[test]
fn direct_function_receipts_survive_archive_and_follow() {
    let scripts = vec![
        vec![call("say", "speak", r#"{"text":"ready"}"#), completed()],
        vec![completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let mut config = text_trigger("m");
    config.input.tools.tail = vec!["speak".into()];
    config.context.follow = true;
    let handle = world.register(0, config);
    for _ in 0..2_000 {
        world.step(0);
        if world.host.scene().observed {
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(world.host.scene().observed);
    world.deliver("m");
    world.settle();
    assert_eq!(
        world.events(EventKind::EffectApplied).len(),
        1,
        "{:?} {:?}",
        world.refusals(),
        world.events(EventKind::EffectRejected)
    );
    let head = world
        .host
        .archive()
        .head(Some(handle))
        .expect("visible commit");
    let archived: Vec<Value> = world
        .host
        .harness_mut()
        .archive_mut()
        .unwrap()
        .load(head)
        .unwrap()
        .items()
        .cloned()
        .collect();
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    for input in [&archived, &requests[1].input] {
        let pair = input
            .iter()
            .filter(|item| item["call_id"] == "say")
            .collect::<Vec<_>>();
        assert_eq!(pair.len(), 2, "one persisted call and result: {pair:?}");
        assert_eq!(pair[0]["type"], "function_call");
        assert_eq!(pair[1]["type"], "function_call_output");
        let result: Value = serde_json::from_str(pair[1]["output"].as_str().unwrap()).unwrap();
        assert_eq!(result, serde_json::json!({"status":"applied"}));
    }
}

#[test]
fn model_entry_keep_and_edit_create_new_nodes_and_the_next_round_reads_them() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![call("c1", "edit", r#"[{"Keep":2}]"#), completed()],
        vec![
            call("c1", "edit", r#"[{"Keep":1},{"Edit":[1,"rewritten"]}]"#),
            TransportEvent::TextDelta("beta".to_owned()),
            completed(),
        ],
        vec![TransportEvent::TextDelta("gamma".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "round 1 had no refusals");

    let a1 = world.host.archive().head(Some(handle)).expect("the first commit is visible");
    let (root, first_items) = {
        let archive = world.host.harness_mut().archive_mut().expect("harness archive");
        let chain = archive.chain(a1).unwrap();
        let items: Vec<Value> = archive.load(a1).unwrap().items().cloned().collect();
        (chain[0], items)
    };
    assert!(
        first_items.iter().any(|item| item.to_string().contains("alpha")),
        "the first commit recorded the model output: {first_items:?}"
    );

    // Round 2: Keep(2) pins the two items of round 1's commit as a new edit node.
    world.deliver("m");
    world.settle();
    let edited = world.host.archive_mut().drain_events();
    assert_eq!(edited.len(), 1, "Keep published one edit node");
    let keep_node = match edited[0] {
        hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node, .. } => node,
    };
    let c2 = world.host.archive().head(Some(handle)).unwrap();
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let keep = archive.node(keep_node).unwrap().unwrap();
        assert_eq!(keep.edited_from, Some(a1), "Keep edited the first commit");
        assert_eq!(keep.edited_into, Some(root), "Keep stays on the source branch");
        assert_eq!(archive.node(c2).unwrap().unwrap().parent, Some(keep_node));
        assert_eq!(archive.load(keep_node).unwrap().items().count(), 2);
    }

    // Round 3: Edit replaces the assistant item with a user message, then commits.
    world.deliver("m");
    world.settle();
    let edited = world.host.archive_mut().drain_events();
    assert_eq!(edited.len(), 1, "Edit published one edit node; refusals={:?}", world.refusals());
    let edit_node = match edited[0] {
        hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node, .. } => node,
    };
    let c3 = world.host.archive().head(Some(handle)).unwrap();
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let node = archive.node(edit_node).unwrap().unwrap();
        assert_eq!(node.edited_from, Some(c2), "the second edit starts at round 3's prefix");
        assert_eq!(archive.node(c3).unwrap().unwrap().parent, Some(edit_node));
        let replacement: Vec<String> = archive
            .load(edit_node)
            .unwrap()
            .items()
            .map(|item| item.to_string())
            .collect();
        assert!(replacement.iter().any(|item| item.contains("rewritten")));
        assert!(
            !replacement.iter().any(|item| item.contains("alpha")),
            "the edit node replaced alpha: {replacement:?}"
        );
        let old: String = archive
            .load(a1)
            .unwrap()
            .items()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(old.contains("alpha") && !old.contains("rewritten"));
    }

    // Round 4's request carries the edited prefix and round 3's output.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4, "one request per model round");
    let fourth = plain_text(&requests[3]);
    assert!(fourth.contains("rewritten"), "the next round reads the edited item");
    assert!(fourth.contains("beta"), "the edit round's output was committed");
    assert!(!fourth.contains("gamma"), "round 4's own output is not in its request");
    assert!(!fourth.contains("\"alpha\""), "the replaced item is gone from the next prefix");
    assert!(world.refusals().is_empty(), "no edit was refused");
}

#[test]
fn function_tool_edit_object_ops_publishes_keep_like_the_legacy_array() {
    // Phase32: the Functions edit tool now advertises an argument object with
    // required `ops`. Host must unwrap that exact shape for execution without
    // changing the canonical Edit value or the legacy raw-array callers.
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![
            call("c1", "edit", r#"{"ops":[{"Keep":2}]}"#),
            completed(),
        ],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "the first round committed no edit");
    let first = world.host.archive().head(Some(handle)).expect("the first commit is visible");

    world.deliver("m");
    world.settle();
    let edited = world.host.archive_mut().drain_events();
    assert_eq!(edited.len(), 1, "the object-shaped edit call published one node; refusals={:?}", world.refusals());
    let keep_node = match edited[0] {
        hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node, .. } => node,
    };
    let head = world.host.archive().head(Some(handle)).unwrap();
    {
        let archive = world.host.harness_mut().archive_mut().expect("harness archive");
        let keep = archive.node(keep_node).unwrap().unwrap();
        assert_eq!(keep.edited_from, Some(first), "Keep edited the first commit");
        assert_eq!(archive.node(head).unwrap().unwrap().parent, Some(keep_node));
        assert_eq!(archive.load(keep_node).unwrap().items().count(), 2);
    }
    assert!(world.refusals().is_empty(), "the Host executed edit without a tool refusal");
}
#[test]
fn model_entry_delete_and_two_edits_in_one_round_are_ordered_and_immutable() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![
            call("c1", "edit", r#"[{"Delete":1},{"Keep":1}]"#),
            call("c2", "edit", r#"[{"Edit":[1,"rewritten"]}]"#),
            completed(),
        ],
        vec![TransportEvent::TextDelta("omega".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    world.deliver("m");
    world.settle();
    let c1 = world.host.archive().head(Some(handle)).unwrap();

    world.deliver("m");
    world.settle();
    let edited = world.host.archive_mut().drain_events();
    assert_eq!(edited.len(), 2, "both edits in the round published nodes");
    let (first, second) = match (&edited[0], &edited[1]) {
        (
            hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node: a, .. },
            hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node: b, .. },
        ) => (*a, *b),
    };
    let head = world.host.archive().head(Some(handle)).unwrap();
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        assert_eq!(archive.node(first).unwrap().unwrap().edited_from, Some(c1));
        assert_eq!(archive.node(second).unwrap().unwrap().edited_from, Some(first));
        assert_eq!(archive.node(head).unwrap().unwrap().parent, Some(second));
        let second_items: Vec<String> = archive
            .load(second)
            .unwrap()
            .items()
            .map(|item| item.to_string())
            .collect();
        assert_eq!(second_items.len(), 1, "Delete removed one item and Edit replaced the remaining one");
        assert!(second_items[0].contains("rewritten"));
        assert_eq!(archive.load(c1).unwrap().items().count(), 2, "the old node kept its items");
    }
    assert!(world.refusals().is_empty());

    world.deliver("m");
    world.settle();
    let third = plain_text(&world.transport.requests()[2]);
    assert!(third.contains("rewritten"));
    assert!(!third.contains("\"alpha\""));
    assert!(!third.contains("\"omega\""), "round 3's output is committed after its request");
}

#[test]
fn unpaired_and_unauthorized_model_edits_fail_without_publishing_a_node() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![call("c0", "tg", r#"{"cmd":"list"}"#), completed()],
        // Cuts the function_call away from its output: must be refused whole.
        vec![call("c1", "edit", r#"[{"Keep":3},{"Delete":1}]"#), completed()],
        // After the edit grant is revoked: must be refused without disclosure.
        vec![call("c1", "edit", r#"[{"Keep":1}]"#), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    world.deliver("m");
    world.settle();
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "the management round succeeded");

    world.deliver("m");
    world.settle();
    assert!(world.host.archive_mut().drain_events().is_empty(), "an unpaired edit publishes nothing");
    let refusals = world.refusals();
    assert_eq!(refusals.len(), 1, "one refusal receipt: {refusals:?}");
    let reason = refusals[0].data["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("together") || reason.contains("pair") || reason.contains("unpaired"),
        "the refusal names the broken tool pair: {reason}"
    );
    let _ = handle;

    revoke_all(&mut world.host, "T1", Verb::Edit);
    world.deliver("m");
    world.settle();
    assert!(world.host.archive_mut().drain_events().is_empty(), "the unauthorized edit publishes nothing");
    let refusals = world.refusals();
    assert_eq!(refusals.len(), 2, "a second refusal receipt: {refusals:?}");
    assert_eq!(refusals[1].data["reason"], "not authorized");
    let edits = world
        .host
        .archive()
        .sql_query(&RoundRef::host(0), "SELECT count(*) AS n FROM edit_index", &[])
        .unwrap();
    assert!(
        edits.text().contains("[0]"),
        "no edit row was written: {}",
        edits.text()
    );
}
fn suffix_text(request: &ModelRequest) -> String {
    let Some(last) = request.input.last() else {
        return String::new();
    };
    let mut out = String::new();
    if let Some(content) = last["content"].as_array() {
        for part in content {
            if let Some(text) = part["text"].as_str() {
                out.push_str(text);
                out.push('\n');
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// W6.4 SQL, Program and signal text blocks
// ---------------------------------------------------------------------------

#[test]
fn partial_revoke_keeps_authorized_program_text_until_the_producer_stops() {
    let mut world = World::new(
        HostConfig::default(),
        vec![vec![completed()]; 3],
        program_reporter(),
    );
    let mut config = program_trigger("prog");
    config.lifecycle.renew_mode = RenewMode::Auto;
    let producer = world.register(1, config);
    let reader = world.register(
        0,
        model_trigger("read", vec![program_block("program:17.report")]),
    );
    let manager = world
        .host
        .register(
            2,
            Ring::System,
            Rights::ALL,
            Arc::new(text_trigger("admin")),
            world.now,
        )
        .unwrap();
    world.host.allow_root(reader, producer, "read").unwrap();
    for right in ["hid", "stop", "run"] {
        world.host.allow_root(manager, producer, right).unwrap();
    }
    world.deliver("prog");
    world.settle();
    let revoke = |world: &mut World, command: &str| {
        let h = world.host.harness_mut();
        let mut turn = h
            .kernel_mut()
            .trigger(
                manager,
                Event::ExternalChannel {
                    channel: "admin".into(),
                },
                world.now,
                || true,
            )
            .unwrap();
        h.tg(&mut turn, command, world.now).unwrap();
        h.kernel_mut().fail(turn);
        world.settle();
    };
    revoke(&mut world, "revoke T2 hid");
    assert!(!world.host.kernel().permits(producer, Rights::HID));
    assert!(world.host.kernel().permits(producer, Rights::RUN));
    world.deliver("read");
    world.settle();

    world.host.withdraw_root(reader, producer, "read");
    world.deliver("read");
    world.settle();

    revoke(&mut world, "revoke T2 run");
    world.deliver("read");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3);
    assert!(suffix_text(&requests[0]).contains("program says hi"));
    assert!(suffix_text(&requests[1]).contains("not authorized"));
    assert!(suffix_text(&requests[2]).contains("producer stopped"));
    for request in &requests[1..] {
        assert!(!suffix_text(request).contains("program says hi"));
    }
    assert_eq!(world.events(EventKind::ProgramStarted).len(), 1);
}

#[test]
fn program_output_failure_does_not_publish_unpermitted_free_text() {
    let registry = program_reporter_with(Arc::new(|ctx| {
        ctx.text("partial marker");
        Err("error marker".into())
    }));
    let mut world = World::new(HostConfig::default(), vec![vec![completed()]], registry);
    let mut config = program_trigger("prog");
    config.output.free_text = false;
    config.lifecycle.renew_mode = RenewMode::Auto;
    let producer = world.register(1, config);
    let reader = world.register(0, model_trigger("read", vec![program_block("program:17.report")]));
    world.host.allow_root(reader, producer, "read").unwrap();
    world.deliver("prog");
    world.settle();
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert_eq!(aborted[0].data["reason"], "error marker");
    world.deliver("read");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 1);
    let text = suffix_text(&requests[0]);
    assert!(!text.contains("partial marker") && !text.contains("error marker"), "{text}");
    assert!(text.contains("[program program:17.report] failed: details withheld"), "{text}");
}

#[test]
fn program_output_free_text_follows_the_fired_version_in_model_inputs() {
    use hyperreactor_kernel::contract::ConfigVersion;
    let scripts = vec![vec![completed()], vec![completed()]];
    let mut world = World::new(HostConfig::default(), scripts, program_reporter());
    let mut config = program_trigger("prog");
    // One invocation per delivery, with no silent grace confirmation.
    config.lifecycle.renew_mode = RenewMode::Auto;
    let producer = world.register(1, config.clone());
    let reader = world.register(0, model_trigger("read", vec![program_block("program:17.report")]));
    world.host.allow_root(reader, producer, "read").unwrap();

    // The first invocation already fired with permission to publish text.
    world.deliver("prog");
    config.output.free_text = false;
    world.host.kernel_mut().replace_config(
        producer, Arc::new(config), ConfigVersion::new(2).unwrap(), world.now,
    ).unwrap();
    world.settle();
    world.deliver("read");
    world.settle();
    assert_eq!(world.events(EventKind::ProgramStarted).len(), 1);
    let first = suffix_text(&world.transport.requests()[0]);
    assert!(first.contains("program says hi"), "{first}");

    // A successful silent invocation clears the previous visible result.
    world.deliver("prog");
    world.settle();
    world.deliver("read");
    world.settle();
    assert_eq!(world.events(EventKind::ProgramStarted).len(), 2);
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2);
    let next = suffix_text(&requests[1]);
    assert!(!next.contains("program says hi"), "{next}");
    assert!(next.contains("[program program:17.report] empty"), "{next}");
}

#[test]
fn program_output_overlap_keeps_the_newer_publication_in_the_next_request() {
    for late in [
        LateOutput::Text,
        LateOutput::Empty,
        LateOutput::Error,
        LateOutput::Panic,
        LateOutput::AfterEdit,
    ] {
        check_overlapping_program_output(late);
    }
}

#[test]
fn program_output_uses_the_newer_producers_grant_for_a_shared_entry() {
    check_overlapping_program_output(LateOutput::OtherProducer);
}

#[test]
fn program_output_late_chunk_cannot_refresh_an_expired_result() {
    check_overlapping_program_output(LateOutput::AfterExpiry);
}

#[test]
fn program_output_eviction_fences_old_writers_and_allows_new_invocations() {
    check_overlapping_program_output(LateOutput::AfterEviction);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LateOutput {
    Text,
    Empty,
    Error,
    Panic,
    OtherProducer,
    AfterEdit,
    AfterExpiry,
    AfterEviction,
}

fn check_overlapping_program_output(late: LateOutput) {
    use LateOutput::*;
    use hyperreactor_kernel::contract::{ConfigVersion, config::Policy};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(AtomicBool::new(false));
    let (worker_entered, worker_gate) = (entered.clone(), gate.clone());
    let mut registry = program_reporter_with(Arc::new(move |ctx: &mut ProgramCtx| {
        if worker_entered.fetch_add(1, Ordering::SeqCst) == 0 {
            let limit = Instant::now() + Duration::from_secs(10);
            while !worker_gate.load(Ordering::SeqCst) && !ctx.cancelled() && Instant::now() < limit
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            match late {
                Error => return Err("older error".into()),
                Panic => panic!("older panic"),
                Empty => {}
                _ => ctx.text("older chunk"),
            }
        } else {
            ctx.text("new result");
        }
        Ok(())
    }));
    let mut host = HostConfig::default();
    let mut blocks = vec![program_block("program:17.report")];
    if late == AfterExpiry {
        blocks[0].max_age_ms = Some(50);
        blocks.push(BlockSpec {
            kind: BlockKind::Text,
            text: "status".into(),
            ..Default::default()
        });
    }
    if late == AfterEviction {
        host.concurrency.slots = 48;
        let mut fillers = ProgramSpec::new(
            18,
            ProgramLimits {
                concurrency: 2.try_into().unwrap(),
                pending_per_trigger: 4.try_into().unwrap(),
                default: ProgramPolicy::Ordered,
                rights: Rights::ALL,
            },
        );
        for i in 0..32 {
            fillers = fillers.entry(EntrySpec {
                name: format!("f{i}"),
                access: Access::Exclusive,
                default: ProgramPolicy::Ordered,
                rights: Rights::ALL,
                body: Body::Thread(Arc::new(move |_: &mut ProgramCtx| {
                    if i == 31 {
                        Err(format!("{}\u{00e9}tail", "x".repeat(4095)))
                    } else {
                        Ok(())
                    }
                })),
            });
        }
        assert!(registry.install(fillers));
        blocks.push(program_block("program:18.f31"));
    }
    let mut world = World::new(host, vec![vec![completed()], vec![completed()]], registry);
    let mut config = program_trigger_for("prog", 17, "report");
    config.target.policy = Policy::Parallel;
    config.schedule.max_inflight = Some(2);
    let producer = world.register(1, config.clone());
    let reader = world.register(0, model_trigger("read", blocks));
    world.host.allow_root(reader, producer, "read").unwrap();
    let limit = Instant::now() + Duration::from_secs(5);
    world.deliver("prog");
    while entered.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < limit, "first invocation did not start");
        world.step(1_000);
        std::thread::sleep(Duration::from_millis(1));
    }
    if late == AfterEdit {
        config.output.free_text = false;
        world
            .host
            .kernel_mut()
            .replace_config(
                producer,
                Arc::new(config),
                ConfigVersion::new(2).unwrap(),
                world.now,
            )
            .unwrap();
    }
    let other = if late == OtherProducer {
        let handle = world.register(2, program_trigger_for("other", 17, "report"));
        world.deliver("other");
        Some(handle)
    } else {
        world.deliver("prog");
        None
    };
    while world.events(EventKind::ProgramFinished).is_empty() {
        assert!(Instant::now() < limit, "second invocation did not finish");
        world.step(1_000);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(entered.load(Ordering::SeqCst), 2);
    let starts = world.events(EventKind::ProgramStarted);
    assert_eq!(
        world.events(EventKind::ProgramFinished)[0].round,
        starts[1].round
    );
    if late == AfterExpiry {
        world.step(60_000);
    }
    if late == AfterEviction {
        // Evict the new result using empty and failed invocations. The
        // blocked writer must not bring the evicted source back.
        for i in 0..32 {
            let key = format!("f{i}");
            let filler = world.register(i + 2, program_trigger_for(&key, 18, &key));
            if i == 31 {
                world.host.allow_root(reader, filler, "read").unwrap();
            }
            world.deliver(&key);
            while world.events(EventKind::ProgramFinished).len() < i + 2 {
                assert!(Instant::now() < limit, "filler {i} did not finish");
                world.step(1_000);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    gate.store(true, Ordering::SeqCst);
    world.settle();
    world.deliver("read");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 1);
    let text = suffix_text(&requests[0]);
    let expected = match late {
        OtherProducer => "[program program:17.report] failed: not authorized",
        AfterExpiry => "no program result within max_age_ms",
        AfterEviction | AfterEdit => "[program program:17.report] empty",
        _ => "new result",
    };
    assert!(
        text.contains(expected) && !text.contains("older"),
        "late={late:?} {:.155}",
        text
    );
    if let Some(other) = other {
        assert!(!text.contains("new result"));
        world.host.allow_root(reader, other, "read").unwrap();
        world.deliver("read");
        world.settle();
        let next = suffix_text(&world.transport.requests()[1]);
        assert!(next.contains("new result") && !next.contains("older"));
    }
    if late == AfterEviction {
        assert!(text.contains(&format!("failed: {}", "x".repeat(4095))));
        assert!(text.contains("truncated at 4096 bytes"));
        assert!(!text.contains("tail"));
        world.deliver("prog");
        world.settle();
        world.deliver("read");
        world.settle();
        let next = suffix_text(&world.transport.requests()[1]);
        assert!(next.contains("new result") && !next.contains("older"));
    }
}

#[test]
fn program_output_panic_discards_partial_text_and_keeps_host_diagnostics_local() {
    let text = read_program_output(
        Arc::new(|ctx| {
            ctx.text("incomplete result");
            // The host consumes this request after the text, before the panic.
            let _ = ctx.latest_frame();
            panic!("private panic message")
        }),
        true,
    );
    assert!(
        text.contains("[program program:17.report] failed:"),
        "{text}"
    );
    assert!(
        !text.contains("incomplete result") && !text.contains("private panic message"),
        "{text}"
    );
}

#[test]
fn program_output_panic_without_text_replaces_a_previous_result_after_an_edit() {
    use hyperreactor_kernel::contract::ConfigVersion;
    use std::sync::atomic::{AtomicBool, Ordering};
    let first = AtomicBool::new(true);
    let registry = program_reporter_with(Arc::new(move |ctx| {
        if first.swap(false, Ordering::SeqCst) {
            ctx.text("previous successful result");
            return Ok(());
        }
        panic!("private panic message")
    }));
    let mut world = World::new(HostConfig::default(), vec![vec![completed()]], registry);
    let mut config = program_trigger_for("prog", 17, "report");
    let producer = world.register(1, config.clone());
    let reader = world.register(
        0,
        model_trigger("read", vec![program_block("program:17.report")]),
    );
    world.host.allow_root(reader, producer, "read").unwrap();
    world.deliver("prog");
    world.settle();
    config.output.free_text = false;
    world
        .host
        .kernel_mut()
        .replace_config(
            producer,
            Arc::new(config),
            ConfigVersion::new(2).unwrap(),
            world.now,
        )
        .unwrap();
    world.deliver("prog");
    world.settle();
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1);
    assert!(
        aborted[0].data["reason"]
            .as_str()
            .unwrap()
            .contains("private panic message")
    );
    world.deliver("read");
    world.settle();
    let text = suffix_text(&world.transport.requests()[0]);
    assert!(
        text.contains("[program program:17.report] failed: details withheld"),
        "{text}"
    );
    assert!(
        !text.contains("previous successful result") && !text.contains("private panic message"),
        "{text}"
    );
}

#[test]
fn program_output_timeout_discards_partial_text_even_if_the_body_returns_ok() {
    let (release, gate) = std::sync::mpsc::channel();
    let gate = std::sync::Mutex::new(gate);
    let registry = program_reporter_with(Arc::new(move |ctx| {
        ctx.text("incomplete result");
        gate.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert!(ctx.cancelled());
        Ok(())
    }));
    let mut host = HostConfig::default();
    host.programs.call_timeout_ms = 1000;
    let mut world = World::new(host, vec![vec![completed()], vec![completed()]], registry);
    let producer = world.register(1, program_trigger_for("prog", 17, "report"));
    let reader = world.register(
        0,
        model_trigger("read", vec![program_block("program:17.report")]),
    );
    world.host.allow_root(reader, producer, "read").unwrap();
    world.deliver("prog");
    let limit = Instant::now() + Duration::from_secs(5);
    while !world
        .host
        .rounds()
        .iter()
        .any(|round| round.text.iter().any(|s| s == "incomplete result"))
    {
        assert!(Instant::now() < limit, "the worker did not publish text");
        world.step(0);
        std::thread::sleep(Duration::from_millis(1));
    }
    world.step(1_000_000);
    let cancelled = world.events(EventKind::ProgramCancelled);
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0].data["reason"], "timeout");
    // Read while the worker is still blocked, before its cancellation grace
    // expires. The host cannot wait for a Finish to hide incomplete data.
    world.deliver("read");
    while world.transport.requests().is_empty() {
        assert!(Instant::now() < limit, "no model read during cancellation");
        world.step(0);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.events(EventKind::ProgramFinished).is_empty());
    release.send(()).unwrap();
    world.settle();
    assert_eq!(
        world.events(EventKind::ProgramFinished)[0].data["status"],
        "cancelled"
    );
    world.deliver("read");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let text = suffix_text(request);
        assert!(
            text.contains("[program program:17.report] failed: details withheld")
                && !text.contains("incomplete result"),
            "{text}"
        );
    }
}

#[test]
fn program_output_preserves_a_utf8_prefix_across_chunks() {
    let text = read_program_output(
        Arc::new(|ctx| {
            ctx.text(format!("{}\u{00e9}", "x".repeat(4095)));
            ctx.text("Z");
            Ok(())
        }),
        true,
    );
    assert!(text.contains(&format!("{}\n[program", "x".repeat(4095))));
    assert!(!text.contains("xZ"));
    assert!(text.contains("truncated at 4096 bytes"));
}

#[test]
fn program_output_error_named_producer_stopped_still_requires_read_access() {
    let text = read_program_output(Arc::new(|_| Err("producer stopped".into())), false);
    assert!(text.contains("failed: not authorized"), "{text}");
}

fn read_program_output(
    body: hyperreactor_kernel::host::program::ProgramFn,
    allowed: bool,
) -> String {
    let mut world = World::new(
        HostConfig::default(),
        vec![vec![completed()]],
        program_reporter_with(body),
    );
    let producer = world.register(1, program_trigger_for("prog", 17, "report"));
    let reader = world.register(
        0,
        model_trigger("read", vec![program_block("program:17.report")]),
    );
    if allowed {
        world.host.allow_root(reader, producer, "read").unwrap();
    }
    world.deliver("prog");
    world.settle();
    world.deliver("read");
    world.settle();
    suffix_text(&world.transport.requests()[0])
}

#[test]
fn round118_program_result_max_age_ages_actual_output_but_not_static_definitions_or_queries() {
    let make_round = || vec![TransportEvent::TextDelta("ok".to_owned()), completed()];
    let scripts = vec![make_round(), make_round(), make_round()];
    let mut world = World::new(HostConfig::default(), scripts, program_reporter());
    let producer = world.register(1, program_trigger("prog"));
    let mut bounded = program_block("program:17.report");
    bounded.max_age_ms = Some(50);
    let both_blocks = vec![BlockSpec { kind: BlockKind::Text, text: "look".to_owned(), ..Default::default() }, bounded.clone()];
    let _model = world.register(0, model_trigger("m", both_blocks.clone()));
    let _only = world.register(2, model_trigger("monly", vec![bounded.clone()]));
    world.host.allow_root(_model, producer, "read").unwrap();
    world.host.allow_root(_only, producer, "read").unwrap();
    // Static installed definition, no invocation result yet: empty diagnostic is
    // observable and NEVER treated as a stale time-bearing sample.
    world.deliver("monly"); world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 1, "static program definition is an observation");
    let first = suffix_text(&requests[0]);
    assert!(first.contains("[program program:17.report] empty"), "{first}");
    assert!(!first.contains("no program result within max_age_ms"), "{first}");
    // A real invocation sets the host-runtime updated_us.
    world.deliver("prog"); world.settle();
    assert_eq!(world.transport.requests().len(), 1, "program round sends no model request");
    world.deliver("m"); world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2);
    let fresh = suffix_text(&requests[1]);
    assert!(fresh.contains("program says hi") && fresh.contains("[program program:17.report] text:"), "fresh actual result is sent: {fresh}");
    assert!(!fresh.contains("no program result within max_age_ms"), "{fresh}");
    // Age the same cached result beyond max_age_ms=50. It is now missing: the
    // static text keeps the round alive and carries an explicit note, never old output.
    world.step(60_000);
    world.deliver("m"); world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3, "static text still makes a request; stale result omitted");
    let stale = suffix_text(&requests[2]);
    assert!(!stale.contains("program says hi"), "stale cached program output must not be sent: {stale}");
    assert!(stale.contains("no program result within max_age_ms") && stale.contains("cached text is not sent"), "explicit missing diagnostic: {stale}");
    // With the program block as the only observation, the same stale result
    // fails closed: no new model request, explicit abort.
    let before = world.transport.requests().len();
    world.deliver("monly"); world.settle();
    assert_eq!(world.transport.requests().len(), before, "stale-only program result sends no request");
    let aborted: Vec<_> = world.host.bus().snapshot(0).into_iter().filter(|event| event.kind == EventKind::RoundAborted).filter_map(|event| event.data["reason"].as_str().map(str::to_owned)).collect();
    assert!(aborted.iter().any(|reason| reason.to_lowercase().contains("observation")), "abort names missing observation: {aborted:?}");
    // SQL in the same formal host remains fresh-at-assembly: no result cache time
    // exists to age, so a max_age field does not age definitions/results incorrectly.
    let mut config = HostConfig::default(); add_sql(&mut config, "r", "SELECT 1 AS value");
    let mut sql_world = World::new(config, vec![make_round()], ProgramRegistry::new());
    let mut sql = sql_block("r"); sql.max_age_ms = Some(1);
    let _sql_model = sql_world.register(0, model_trigger("sqlage", vec![sql]));
    sql_world.deliver("sqlage"); sql_world.settle();
    let sql_requests = sql_world.transport.requests();
    assert_eq!(sql_requests.len(), 1, "fresh SQL computed at assembly is observable");
    let sql_suffix = suffix_text(&sql_requests[0]);
    assert!(sql_suffix.contains("[sql] rows:"), "SQL result sent: {sql_suffix}");
    assert!(!sql_suffix.contains("max_age_ms"), "SQL has no stale cache semantics: {sql_suffix}");
}

#[test]
fn sql_program_and_signal_blocks_reach_the_model_suffix_with_distinct_states() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "latest",
        "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5",
    );
    add_sql(&mut config, "none", "SELECT cp,pos,body FROM items WHERE 0");
    add_sql(&mut config, "broken", "SELECT * FROM missing");
    add_sql(&mut config, "secret", "SELECT * FROM payloads");
    let wide = format!("SELECT '{}' AS padded", "x".repeat(4300));
    add_sql(&mut config, "wide", &wide);
    add_sql(&mut config, "gone", "SELECT 1 AS value");

    let make_round = |text: &str| {
        vec![
            TransportEvent::TextDelta(text.to_owned()),
            completed(),
        ]
    };
    let scripts = vec![
        make_round("alpha"),
        make_round("beta"),
        make_round("gamma"),
        make_round("post-revoke"),
        make_round("signal-ok"),
    ];
    let mut world = World::new(config, scripts, program_reporter());
    let _program = world.register(1, program_trigger("prog"));
    let model_blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "look".to_owned(),
            ..Default::default()
        },
        sql_block("latest"),
        sql_block("none"),
        sql_block("broken"),
        sql_block("secret"),
        sql_block("wide"),
        sql_block("gone"),
        program_block("program:17.report"),
    ];
    let _model = world.register(0, model_trigger("m", model_blocks));
    // The producer -> consumer read grant comes from the host's production
    // root-grant entry, not from a direct archive ACL write.
    world.host.allow_root(_model, _program, "read").unwrap();
    // Runtime unwiring of a named SQL program makes the `gone` block report
    // not-wired instead of an empty string.
    world.host.archive_mut().unregister("gone");

    // Round 1: the archive has its root but no items, broken/hidden queries are
    // distinguishable and the wide row declares truncation.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 1);
    let suffix = suffix_text(&requests[0]);
    assert!(suffix.contains("[sql] empty"), "empty tables are visible: {suffix}");
    assert!(
        suffix.contains("[sql] failed: query failed:") && suffix.contains("missing"),
        "a query error is visible and distinguishes itself from empty: {suffix}"
    );
    assert!(
        suffix.contains("[sql] failed: not authorized"),
        "hidden archive tables are refused without data: {suffix}"
    );
    assert!(suffix.contains("(truncated)"), "bounded output is marked: {suffix}");
    assert!(
        suffix.contains("[program program:17.report] empty"),
        "the not-yet-run Program block names its source and empty state: {suffix}"
    );
    assert!(
        suffix.contains("[sql] not-wired:"),
        "a disabled SQL program is distinguishable from empty: {suffix}"
    );
    assert!(!suffix.contains("program says hi"), "the program has not run yet");

    // A real Program writes its text; the next model round receives it.
    world.deliver("prog");
    world.settle();
    assert_eq!(world.transport.requests().len(), 1, "a program round sends no model request");

    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2);
    let suffix = suffix_text(&requests[1]);
    assert!(suffix.contains("alpha"), "the next round reads the commit written by round 1: {suffix}");
    assert!(suffix.contains("[sql] rows:"), "rows are visible: {suffix}");
    assert!(suffix.contains("program says hi"), "Program text reached the suffix: {suffix}");
    assert!(
        suffix.contains("[program program:17.report] text:"),
        "Program text is bounded, source-labelled and state-classified: {suffix}"
    );
    assert!(suffix.contains("[sql] failed: not authorized"));

    // Revoking read closes every SQL block for this Trigger: no old rows leak.
    world.host.withdraw_root(_model, _model, "read");
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3);
    let suffix = suffix_text(&requests[2]);
    assert!(suffix.contains("[sql] failed: not authorized"), "{suffix}");
    assert!(!suffix.contains("[sql] rows:"), "revoked SQL blocks return no rows: {suffix}");
    assert!(!suffix.contains("alpha"), "the revoked suffix does not repeat the old result: {suffix}");
    assert!(
        suffix.contains("[program program:17.report] text:") && suffix.contains("program says hi"),
        "the producer-authorized Program block is unaffected by the model's own SQL read withdrawal: {suffix}"
    );

    // Withdrawing the producer -> consumer root Read hides old Program text.
    world.host.withdraw_root(_model, _program, "read");
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4);
    let suffix = suffix_text(&requests[3]);
    assert!(
        suffix.contains("[program program:17.report] failed: not authorized"),
        "revoked Program text is distinguishable and forbidden: {suffix}"
    );
    assert!(!suffix.contains("program says hi"), "revoked Program text does not leak: {suffix}");

    // A signal payload becomes a text block for an external-triggered round.
    let mut signal_blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "react to signal".to_owned(),
        ..Default::default()
    }];
    signal_blocks.push(program_block("signal"));
    let _sig = world.register(
        2,
        model_trigger(
            "sig",
            signal_blocks,
        ),
    );
    let turns = world
        .host
        .kernel_mut()
        .deliver_with(
            Event::ExternalChannel {
                channel: "sig".to_owned(),
            },
            Some(json!("signal body text")),
            world.now,
            |_| true,
        )
        .unwrap();
    assert_eq!(turns.len(), 1);
    for turn in turns {
        world.host.dispatch(turn, world.now);
    }
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 5);
    let suffix = suffix_text(&requests[4]);
    assert!(suffix.contains("signal body text"), "signal payload reaches the request: {suffix}");
}
fn signal_payloads(request: &ModelRequest) -> Vec<Value> {
    let Some(last) = request.input.last() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(content) = last["content"].as_array() {
        for part in content {
            if let Some(text) = part["text"].as_str()
                // The payload is compact JSON. Other keys (read-authorization
                // epoch, subscriber, source, ...) may sort before "emission"
                // in serde_json's ordered map, so identify it by its parsed
                // shape, not by its prefix.
                && text.starts_with('{')
                && let Ok(value) = serde_json::from_str::<Value>(text)
                && value.get("emission").is_some()
            {
                out.push(value);
            }
        }
    }
    out
}

fn signal_trigger(name: &str, blocks: Vec<BlockSpec>) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Signal;
    config.source.signal = Some(SignalSpec {
        name: name.to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.input.blocks = blocks;
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

// ---------------------------------------------------------------------------
// W6.5 async write-then-read
// ---------------------------------------------------------------------------

#[test]
fn a_slow_archive_write_defers_only_the_sql_round_and_recovers_on_release() {
    let db = temp_db("w6-5-stall");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    add_sql(
        &mut config,
        "latest",
        "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5",
    );
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("delta".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, program_reporter());
    world.path = Some(db.clone());
    let model_blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "look".to_owned(),
            ..Default::default()
        },
        sql_block("latest"),
    ];
    let model_handle = world.register(0, model_trigger("m", model_blocks));
    let _program = world.register(1, program_trigger("prog"));

    // Make every checkpoint insert slow so the first commit's asynchronous
    // writer stays busy while another round is emitted.
    let slow = rusqlite::Connection::open(&db).unwrap();
    slow.execute_batch(
        "CREATE TRIGGER slow_insert BEFORE INSERT ON checkpoints BEGIN \
         SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL \
         SELECT x+1 FROM c WHERE x < 12000000) SELECT x FROM c); END;",
    )
    .unwrap();

    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 1, "the committing round sent its request");
    assert!(!world.host.archive().writes_ready(), "the writer is still owed the commit");

    // Trigger the SQL round (deferred, no request) and an independent program.
    world.deliver("m");
    world.deliver("prog");
    for _ in 0..500 {
        world.step(1_000);
        if !world.events(EventKind::ProgramFinished).is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!world.events(EventKind::ProgramFinished).is_empty(), "the independent program finished");
    assert_eq!(
        world.transport.requests().len(),
        1,
        "the SQL round did not send a stale request while the write was pending"
    );

    // The slow writer catches up on its own; without advancing the host clock
    // the deferred SQL round retries and sends its request. No waiter thread
    // is spawned.
    let mut sent = false;
    for _ in 0..30_000 {
        world.step(0);
        if world.transport.requests().len() >= 2 {
            sent = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(sent, "the deferred SQL round resumed once the writer caught up");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2, "the recovered SQL round sent its request");
    let suffix = suffix_text(&requests[1]);
    assert!(suffix.contains("[sql] rows:"), "rows are visible: {suffix}");
    assert!(suffix.contains("alpha"), "the query saw the commit written while it was deferred: {suffix}");
    assert_eq!(world.host.archive().sql().barriers_started(), 0);
    assert!(world.host.archive().head(Some(model_handle)).is_some(), "the recovered commit is mapped");
    assert!(world.events(EventKind::RoundAborted).is_empty(), "the deferred round did not time out");
    drop(slow);
    drop(world);
    cleanup(&db);
}

#[test]
fn a_failed_archive_write_is_explicit_and_never_substitutes_an_old_value() {
    let db = temp_db("w6-5-fail");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    add_sql(
        &mut config,
        "latest",
        "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5",
    );
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("unused".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, program_reporter());
    world.path = Some(db.clone());
    let model_blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "look".to_owned(),
            ..Default::default()
        },
        sql_block("latest"),
    ];
    let model_handle = world.register(0, model_trigger("m", model_blocks));
    let _program = world.register(1, program_trigger("prog"));

    // Make every checkpoint insert fail once this round commits.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON checkpoints BEGIN \
         SELECT RAISE(ABORT, 'injected write failure'); END;",
    )
    .unwrap();

    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 1);
    assert!(
        world.host.archive().head(Some(model_handle)).is_none(),
        "a failed write is not visible as a node"
    );

    world.deliver("m");
    world.deliver("prog");
    let mut aborted = false;
    for _ in 0..300 {
        world.step(10_000);
        std::thread::sleep(Duration::from_millis(1));
        if let Some(event) = world.events(EventKind::RoundAborted).last() {
            let reason = event.data["reason"].as_str().unwrap_or_default();
            if reason.contains("archive writes are not visible") {
                aborted = true;
                break;
            }
        }
    }
    assert!(aborted, "the failed write's SQL round reports an explicit visibility failure");
    assert_eq!(world.transport.requests().len(), 1, "no SQL request was sent with an old value");
    assert!(!world.events(EventKind::ProgramFinished).is_empty(), "the independent program finished");
    assert!(!world.host.archive().writes_ready(), "the stopped writer is not reported ready");
    assert!(!world.host.archive().caught_up());
    assert_eq!(world.host.archive().sql().barriers_started(), 0);

    // Removing the fault lets the next demand-driven retry restart the writer;
    // the pending commit becomes visible and the next SQL round reads it.
    conn.execute_batch("DROP TRIGGER fail_insert").unwrap();
    world.deliver("m");
    let mut recovered = false;
    for _ in 0..500 {
        world.step(10_000);
        std::thread::sleep(Duration::from_millis(1));
        if world.transport.requests().len() >= 2 {
            recovered = true;
            break;
        }
    }
    assert!(recovered, "the restarted writer allowed the SQL round to send: aborts={:?}", world.events(EventKind::RoundAborted));
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2, "only the recovered round sent after visibility");
    let suffix = suffix_text(&requests[1]);
    assert!(suffix.contains("[sql] rows:") && suffix.contains("alpha"), "the recovered commit is visible: {suffix}");
    assert!(world.host.archive().writer_restarts() >= 1, "a bounded writer restart occurred");
    assert!(world.host.archive().head(Some(model_handle)).is_some());
    assert_eq!(world.host.archive().sql().barriers_started(), 0);
    drop(conn);
    drop(world);
    cleanup(&db);
}
// ---------------------------------------------------------------------------
// W6.6 SQL change signals
// ---------------------------------------------------------------------------

#[test]
fn committed_sql_change_can_wake_a_subscriber_during_the_next_batch() {
    check_signal_boundary("unchanged");
}

#[test]
fn a_deferred_change_poll_excludes_edited_and_revoked_subscribers() {
    check_signal_boundary("edited");
    check_signal_boundary("revoked");
}

fn check_signal_boundary(case: &str) {
    let db = temp_db(&format!("w6-signal-watermark-{case}"));
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    add_sql(&mut config, "latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos");
    let scripts = ["alpha", "delta", "seen"].map(|value| {
        vec![TransportEvent::TextDelta(value.to_owned()), completed()]
    }).to_vec();
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    world.path = Some(db.clone());
    let source = world.register(0, text_trigger("src"));
    world.deliver("src");
    world.settle();
    let consumer = world.register(1, signal_trigger(
        "sql-change", vec![sql_block("latest"), program_block("signal")],
    ));
    world.host.allow_root(consumer, source, "read").unwrap();
    world.settle();
    assert_eq!(world.transport.requests().len(), 1);

    let lock = rusqlite::Connection::open(&db).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    world.deliver("src");
    world.settle_rounds_only(0);
    assert!(!world.host.archive().writes_ready());
    world.step(0);
    lock.execute_batch("ROLLBACK").unwrap();
    assert!(world.host.archive().await_writes(Duration::from_secs(5)));
    if case == "revoked" {
        world.host.withdraw_root(consumer, source, "read");
    } else if case == "edited" {
        let mgr = world.host.register(2, Ring::System, Rights::ALL, Arc::new(text_trigger("mgr")), world.now).unwrap();
        world.host.allow_root(mgr, consumer, "write:identity.group").unwrap();
        let h = world.host.harness_mut();
        let mut turn = h.kernel_mut().trigger(
            mgr, Event::ExternalChannel { channel: "mgr".to_owned() }, world.now, || true,
        ).unwrap();
        h.tg(&mut turn, r#"set T2 {"identity":{"group":"new"}}"#, world.now).unwrap();
        h.kernel_mut().fail(turn);
    }
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let later = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![json!({"role":"user","content":"later"})], vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    ).unwrap();
    world.host.archive().commit(None, later).unwrap();
    for _ in 0..4 { world.step(0); }
    let waiting = world.host.rounds().iter().filter(|r| r.source == consumer).count();
    assert_eq!(world.transport.requests().len(), 2, "the new SQL input has its own later watermark");
    lock.execute_batch("ROLLBACK").unwrap();
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(waiting, usize::from(case == "unchanged"), "wrong early delivery for {case}");
    if case == "revoked" {
        assert_eq!(requests.len(), 2, "the subscriber lost its read grant");
    } else {
        assert_eq!(requests.len(), 3, "one committed change, one signal");
        assert!(suffix_text(&requests[2]).contains("delta"));
    }
}

#[test]
fn sql_change_signals_only_authorized_consumers_on_b_and_c_with_the_same_text() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body, CASE WHEN body LIKE '%FAIL%' THEN body \
         ELSE '$.content' END) AS value \
         FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    // Round 2 keeps the source value A while resuming the two consumers that
    // the formal config created disabled: their first tracked result is A, the
    // baseline recorded before they started listening.
    let scripts = vec![
        vec![TransportEvent::TextDelta("A".to_owned()), completed()],
        vec![
            call("e1", "tg", r#"{"cmd":"resume T2"}"#),
            call("e2", "tg", r#"{"cmd":"resume T3"}"#),
            TransportEvent::TextDelta("A".to_owned()),
            completed(),
        ],
        vec![TransportEvent::TextDelta("B".to_owned()), completed()],
        vec![TransportEvent::TextDelta("B".to_owned()), completed()],
        vec![TransportEvent::TextDelta("FAIL".to_owned()), completed()],
        vec![TransportEvent::TextDelta("B".to_owned()), completed()],
        vec![TransportEvent::TextDelta("C".to_owned()), completed()],
    ];
    let source_blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "source".to_owned(),
        ..Default::default()
    }];
    let consumer_blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "react".to_owned(),
            ..Default::default()
        },
        sql_block("source_latest"),
        program_block("signal"),
    ];
    // Start from a formal configuration: root_grants carry the producer ->
    // consumer Read authorization; no test writes archive ACL rows directly.
    config.triggers = vec![
        plan_trigger(
            model_trigger("src", source_blocks),
            0,
            "system",
            &[("T1", "T2", "resume"), ("T1", "T3", "resume")],
        ),
        plan_trigger(
            {
                let mut config = signal_trigger("sql-change", consumer_blocks.clone());
                config.lifecycle.enabled = false;
                config
            },
            1,
            "system",
            &[("T2", "T1", "read")],
        ),
        plan_trigger(
            {
                let mut config = signal_trigger("sql-change", consumer_blocks);
                config.lifecycle.enabled = false;
                config
            },
            2,
            "system",
            &[("T3", "T1", "read")],
        ),
    ];
    // Formal check needs a named page/model even though this test supplies a
    // scripted transport and a recording device directly to the host.
    config.device.url = "about:blank".to_owned();
    config.model = Some(hyperreactor_kernel::host::config::ModelConfig::Script(
        hyperreactor_kernel::host::config::ScriptModelConfig {
            path: "w6-script.json".to_owned(),
            ..Default::default()
        },
    ));
    let formal = serde_json::to_string(&config).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("formal W6 config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let c1 = handles["T2"];
    let c2 = handles["T3"];
    let commit_source = |world: &mut World, value: &str| {
        world.deliver("src");
        world.settle();
        let _ = value;
    };

    // Establish the baseline A before the consumers subscribe, so the first
    // poll they see is exactly A (no signal).
    commit_source(&mut world, "A");
    assert_eq!(world.transport.requests().len(), 1, "baseline A sends no consumer signal");

    // The production root grants really gave both consumers archive Read on
    // the producer branch.
    let source_head = world.host.archive().head(Some(source)).expect("source root");
    assert!(world.host.archive().reaches(c1, Ring::System, source_head, Verb::Read).unwrap());
    assert!(world.host.archive().reaches(c2, Ring::System, source_head, Verb::Read).unwrap());

    // A again: still no signal.
    commit_source(&mut world, "A");
    world.settle();
    assert_eq!(world.transport.requests().len(), 2, "same A sends no consumer signal");
    assert!(world.refusals().is_empty(), "resume commands were refused: {:?}", world.refusals());

    // B wakes both consumers once each.
    commit_source(&mut world, "B");
    assert_eq!(
        world.transport.requests().len(),
        5,
        "source B plus one consumer round each"
    );

    // B again, then a failed query, then B again: no signal for any of them.
    commit_source(&mut world, "B");
    commit_source(&mut world, "FAIL");
    commit_source(&mut world, "B");
    assert_eq!(
        world.transport.requests().len(),
        8,
        "repeated B and the failed query do not signal, and failure does not refresh the success baseline"
    );

    // Withdraw consumer 2's configured root read before C through the host
    // permission chain (Harness right + archive grant).
    world.host.withdraw_root(c2, source, "read");
    assert!(!world.host.archive().reaches(c2, Ring::System, source_head, Verb::Read).unwrap());
    assert!(world.host.archive().reaches(c1, Ring::System, source_head, Verb::Read).unwrap());
    commit_source(&mut world, "C");
    assert_eq!(
        world.transport.requests().len(),
        10,
        "C signals only the still-authorized consumer"
    );

    let requests = world.transport.requests();
    let mut payloads = Vec::new();
    let mut consumer_count = 0;
    for request in &requests {
        let found = signal_payloads(request);
        if found.is_empty() {
            continue;
        }
        consumer_count += 1;
        let suffix = suffix_text(request);
        for payload in &found {
            assert_eq!(payload["source"], "sql:source_latest");
            assert!(payload["fingerprint"].is_u64(), "the difference summary is present: {payload}");
            assert!(payload["version"].is_i64(), "the archive version is present: {payload}");
            let text = payload["text"].as_str().unwrap();
            assert!(
                suffix.contains(text),
                "the round's SQL block text matches the signal's version: payload={text:?} suffix={suffix:?}"
            );
            payloads.push(payload.clone());
        }
    }
    assert_eq!(consumer_count, 3, "exactly three consumer rounds were woken");
    let emissions: Vec<u64> = payloads
        .iter()
        .map(|payload| payload["emission"].as_u64().unwrap())
        .collect();
    assert_eq!(emissions, vec![1, 2, 3], "emission ids are monotonic and unique");
    let summary: Vec<(String, String)> = payloads
        .iter()
        .map(|payload| {
            (
                payload["subscriber"].as_str().unwrap().to_owned(),
                payload["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(summary[0].0, "T2");
    assert_eq!(summary[1].0, "T3");
    assert_eq!(summary[2].0, "T2");
    assert!(summary[0].1.contains("B") && !summary[0].1.contains("A"));
    assert!(summary[1].1.contains("B"));
    assert!(summary[2].1.contains("C"));
    assert!(
        !summary.iter().any(|(_, text)| text.contains("FAIL") || text.contains("not authorized")),
        "a failed query is never delivered as a change signal: {summary:?}"
    );
    assert!(
        !summary.iter().any(|(subscriber, text)| subscriber == "T3" && text.contains("C")),
        "the revoked consumer received no C change: {summary:?}"
    );
}
// ---------------------------------------------------------------------------
// W6.1 context fork: base / self children and failed parent
// ---------------------------------------------------------------------------

fn handle_by_channel(host: &Host, channel: &str) -> Option<Handle> {
    for handle in host.live_handles() {
        if host
            .kernel()
            .config(handle)
            .is_some_and(|config| {
                config
                    .source
                    .external
                    .as_ref()
                    .is_some_and(|external| external.channel == channel)
            })
        {
            return Some(handle);
        }
    }
    None
}

fn child_patch(channel: &str) -> String {
    json!({
        "source": {"kind": "external", "external": {"channel": channel}},
        "limits": {"max_fires": 20, "expires_at_us": 900_000_000},
        "input": {"blocks": [{"kind": "text", "text": "child looks"}]},
        "lifecycle": {"renew_mode": "auto"},
    })
    .to_string()
}

fn tg_new(line: &str, channel: &str) -> String {
    json!({"cmd": format!("new {line} {}", child_patch(channel))}).to_string()
}

#[test]
fn model_base_and_self_children_fork_from_their_prefix_and_append_independently() {
    let base = tg_new("base", "cb");
    let own = tg_new("self", "cs");
    let scripts = vec![
        vec![
            TransportEvent::TextDelta("alpha".to_owned()),
            completed(),
        ],
        vec![
            call("c1", "tg", &base),
            call("c2", "tg", &own),
            TransportEvent::TextDelta("reply".to_owned()),
            completed(),
        ],
        vec![
            TransportEvent::TextDelta("base-out".to_owned()),
            completed(),
        ],
        vec![
            TransportEvent::TextDelta("self-out".to_owned()),
            completed(),
        ],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let parent = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    world.deliver("m");
    world.settle();
    let c1 = world.host.archive().head(Some(parent)).expect("round 1 commit");
    assert!(world.refusals().is_empty());

    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "both tg creates succeeded: {:?}", world.refusals());
    let c2 = world.host.archive().head(Some(parent)).expect("round 2 commit");
    assert_ne!(c1, c2);
    let base_handle = handle_by_channel(&world.host, "cb").expect("the base child exists");
    let self_handle = handle_by_channel(&world.host, "cs").expect("the self child exists");
    assert_ne!(base_handle, self_handle);

    // Each child appends to the shared archive from its own prefix.
    world.deliver("cb");
    world.settle();
    assert!(world.refusals().is_empty(), "base child ran: {:?}", world.refusals());
    let base_head = world.host.archive().head(Some(base_handle)).expect("base commit");
    world.deliver("cs");
    world.settle();
    assert!(world.refusals().is_empty(), "self child ran: {:?}", world.refusals());
    let self_head = world.host.archive().head(Some(self_handle)).expect("self commit");

    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4, "parent twice, then base and self once each");
    let base_req = plain_text(&requests[2]);
    let self_req = plain_text(&requests[3]);
    assert!(
        base_req.contains("alpha") && !base_req.contains("reply"),
        "base forks from the round's starting prefix: {base_req}"
    );
    assert!(
        self_req.contains("alpha") && self_req.contains("reply"),
        "self's endpoint includes the parent's committed output: {self_req}"
    );

    let archive = world.host.harness_mut().archive_mut().unwrap();
    assert_eq!(archive.node(base_head).unwrap().unwrap().parent, Some(c1));
    assert_eq!(archive.node(self_head).unwrap().unwrap().parent, Some(c2));
    assert_eq!(archive.node(base_head).unwrap().unwrap().parent != archive.node(self_head).unwrap().unwrap().parent, true);
    assert!(archive.load(c1).unwrap().items().any(|item| item.to_string().contains("alpha")));
    assert!(archive.load(c2).unwrap().items().any(|item| item.to_string().contains("reply")));
    assert!(archive.load(base_head).unwrap().items().any(|item| item.to_string().contains("base-out")));
    assert!(archive.load(self_head).unwrap().items().any(|item| item.to_string().contains("self-out")));
    // Neither child overwrote the parent head or the old history.
    assert_eq!(world.host.archive().head(Some(parent)), Some(c2));
}

#[test]
fn a_failed_parent_round_leaves_no_staged_child_or_commit_while_base_is_usable() {
    let base = tg_new("base", "cb");
    let own = tg_new("self", "cs");
    let scripts = vec![
        vec![
            call("c1", "tg", &base),
            call("c2", "tg", &own),
            TransportEvent::Failed {
                error: "parent stream broke".to_owned(),
            },
        ],
        vec![
            TransportEvent::TextDelta("base-after-failure".to_owned()),
            completed(),
        ],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let parent = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    let before = world
        .host
        .archive()
        .sql_query(&RoundRef::host(0), "SELECT count(*) AS n FROM checkpoints", &[])
        .unwrap();
    assert!(before.text().contains("[1]"), "only the initial saved prefix exists: {}", before.text());

    world.deliver("m");
    world.settle();
    assert!(!world.events(EventKind::RoundAborted).is_empty(), "the parent round aborted");
    assert_eq!(world.transport.requests().len(), 1);
    // `new base` is a complete instance at its own starting prefix; `new self`
    // waits for the commit and must leave nothing when that commit fails.
    let base_child = handle_by_channel(&world.host, "cb").expect("the base child is fully created");
    assert!(handle_by_channel(&world.host, "cs").is_none(), "no half-created self child survived");
    assert_eq!(world.host.live_handles(), vec![parent, base_child]);
    assert_eq!(world.host.archive().head(Some(parent)), Some(1), "no commit was invented");
    let after = world
        .host
        .archive()
        .sql_query(&RoundRef::host(0), "SELECT count(*) AS n FROM checkpoints", &[])
        .unwrap();
    assert!(after.text().contains("[1]"), "the archive has no partial node: {}", after.text());

    // The base child is not half-created: it appends on its own after the
    // failed parent, without reviving a parent commit.
    world.deliver("cb");
    world.settle();
    let base_head = world.host.archive().head(Some(base_child)).expect("the base child committed");
    assert_eq!(world.host.archive().head(Some(parent)), Some(1), "the parent still has no commit");
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        assert_eq!(archive.node(base_head).unwrap().unwrap().parent, Some(1));
        assert!(archive.load(base_head).unwrap().items().any(|item| item.to_string().contains("base-after-failure")));
    }
}
// ---------------------------------------------------------------------------
// W6.2 fixed-node periodic branch and refused anchors
// ---------------------------------------------------------------------------

#[test]
fn a_fixed_node_periodic_child_runs_three_rounds_on_its_anchor_prefix() {
    let periodic_patch = |_anchor: i64| {
        json!({
            "source": {"kind": "periodic", "period_ms": 1000},
            "limits": {"max_fires": 3, "expires_at_us": 900_000_000, "budget": {"rpm_class": "reserved"}},
            "input": {"blocks": [{"kind": "text", "text": "fixed child"}]},
            "lifecycle": {"renew_mode": "auto"},
            "context": {"follow": false},
        })
        .to_string()
    };
    let mut scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("beta".to_owned()), completed()],
        vec![TransportEvent::TextDelta("spawn".to_owned()), completed()],
    ];
    // Round 4's command is filled in after node C3 is known.
    scripts.push(vec![]);
    for text in ["one", "two", "three"] {
        scripts.push(vec![
            TransportEvent::TextDelta(text.to_owned()),
            completed(),
        ]);
    }
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let parent = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    for _ in 0..3 {
        world.deliver("m");
        world.settle();
    }
    let c3 = world.host.archive().head(Some(parent)).expect("round 3 commit");
    // Replace the placeholder script for round 4 (the transport pops in order).
    {
        let transport = &world.transport;
        let mut queue = transport.source.lock().unwrap();
        // The first three scripts were already popped; round 4 is next.
        assert_eq!(queue.len(), 4, "round 4 plus three child scripts remain");
        let command = json!({"cmd": format!("new C{c3} {}", periodic_patch(c3))}).to_string();
        let round4 = vec![
            call("c1", "tg", &command),
            TransportEvent::TextDelta("manager".to_owned()),
            completed(),
        ];
        *queue = std::iter::once(round4).chain(queue.drain(1..)).collect();
    }
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "fixed-node child creation refused: {:?}", world.refusals());
    let c4 = world.host.archive().head(Some(parent)).expect("round 4 commit");
    let child = world
        .host
        .live_handles()
        .into_iter()
        .find(|handle| *handle != parent)
        .expect("the fixed-node child exists");

    // Advance the host clock across three 1 s periods; the child commits three
    // rounds on its anchored prefix.
    for _ in 0..8_000 {
        world.step(1_000);
        if world.transport.requests().len() >= 7 {
            break;
        }
        std::thread::sleep(Duration::from_micros(50));
    }
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 7, "four parent rounds and three fixed-node child rounds");
    assert!(world.refusals().is_empty(), "child rounds refused: {:?}", world.refusals());
    let first_child = stable_prefix_text(&requests[4]);
    assert!(first_child.contains("alpha") && first_child.contains("beta"), "the anchor prefix holds earlier history: {first_child}");
    assert!(!first_child.contains("spawn"), "the anchored node's own output is not in its prefix: {first_child}");
    assert!(!first_child.contains("manager"), "later parent output is not in the fixed prefix: {first_child}");
    assert!(first_child.contains("fixed child"));

    let child_head = world.host.archive().head(Some(child)).expect("the child committed");
    assert_eq!(world.host.archive().head(Some(parent)), Some(c4), "the periodic child did not move the parent head");
    // A fixed follow=false child sends the same anchored prefix in all three
    // rounds: its own committed outputs/tool results never enter later requests.
    assert_eq!(stable_prefix_text(&requests[5]), first_child, "round 2 keeps the fixed prefix outside volatile notices");
    assert_eq!(stable_prefix_text(&requests[6]), first_child, "round 3 keeps the fixed prefix outside volatile notices");
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        assert!(archive.load(child_head).unwrap().items().any(|item| item.to_string().contains("three")));
        assert!(archive.load(c3).unwrap().items().any(|item| item.to_string().contains("spawn")));
        assert!(archive.load(c4).unwrap().items().any(|item| item.to_string().contains("manager")));
        let rows = archive
            .select_as(
                &Principal::host(),
                "SELECT id,parent,trigger_id FROM checkpoints WHERE trigger_id IS NOT NULL AND trigger_id <> 'T1' ORDER BY id",
                &[],
            )
            .unwrap();
        assert_eq!(rows.len(), 3, "three fixed-node periodic commits: {rows:?}");
        let parents: std::collections::BTreeSet<i64> = rows
            .iter()
            .map(|row| row[1].as_i64().expect("each fixed child commit has a parent"))
            .collect();
        assert_eq!(parents.len(), 1, "follow=false commits stay siblings at the fixed anchor prefix: {rows:?}");
        let fixed_parent = *parents.iter().next().unwrap();
        let fixed_items: String = archive
            .load(fixed_parent)
            .unwrap()
            .items()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(fixed_items.contains("alpha") && fixed_items.contains("beta"), "{fixed_items}");
        assert!(!fixed_items.contains("spawn") && !fixed_items.contains("manager"));
    }
}

#[test]
fn invalid_node_anchors_and_unknown_anchors_are_refused_without_moving_the_round() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![
            call(
                "c1",
                "tg",
                &json!({"cmd": format!("new node:999 {}", child_patch("cb"))}).to_string(),
            ),
            call(
                "c2",
                "tg",
                &json!({"cmd": format!("new C999 {}", child_patch("cs"))}).to_string(),
            ),
            call(
                "c3",
                "tg",
                r#"{"cmd":"new T999 {\"limits\":{\"max_fires\":1}}"}"#,
            ),
            TransportEvent::TextDelta("next".to_owned()),
            completed(),
        ],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let parent = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    world.deliver("m");
    world.settle();
    let c1 = world.host.archive().head(Some(parent)).expect("first commit");
    world.deliver("m");
    world.settle();
    let refusals = world.refusals();
    assert_eq!(refusals.len(), 3, "all three invalid anchors were refused: {refusals:?}");
    for refusal in &refusals {
        assert_eq!(refusal.data["op"], "tg");
        let reason = refusal.data["reason"].as_str().unwrap_or_default();
        assert!(!reason.is_empty(), "{refusal:?}");
    }
    assert_eq!(world.host.live_handles(), vec![parent], "no child was created for an invalid anchor");
    let c2 = world.host.archive().head(Some(parent)).expect("the valid round still committed");
    assert_ne!(c1, c2);
    let archive = world.host.harness_mut().archive_mut().unwrap();
    assert_eq!(archive.node(c2).unwrap().unwrap().parent, Some(c1));
    assert!(archive.load(c2).unwrap().items().any(|item| item.to_string().contains("next")));
}

// ---------------------------------------------------------------------------
// W6.2 follow-tail, accumulated rewind gate and cross-branch authorization
// ---------------------------------------------------------------------------

#[test]
fn a_follow_true_node_anchored_child_advances_through_three_rounds() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("beta".to_owned()), completed()],
        vec![],
        vec![TransportEvent::TextDelta("follow-one".to_owned()), completed()],
        vec![TransportEvent::TextDelta("follow-two".to_owned()), completed()],
        vec![TransportEvent::TextDelta("follow-three".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let parent = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    for _ in 0..2 {
        world.deliver("m");
        world.settle();
    }
    let c2 = world.host.archive().head(Some(parent)).expect("round 2 commit");
    {
        let transport = &world.transport;
        let mut queue = transport.source.lock().unwrap();
        assert_eq!(queue.len(), 4, "round 3 plus three child scripts remain");
        let patch = json!({
            "source": {"kind": "periodic", "period_ms": 1000},
            "limits": {"max_fires": 3, "expires_at_us": 900_000_000, "budget": {"rpm_class": "reserved"}},
            "input": {"blocks": [{"kind": "text", "text": "follow child"}]},
            "lifecycle": {"renew_mode": "auto"},
            "context": {"follow": true},
        })
        .to_string();
        let round3 = vec![
            call("c1", "tg", &json!({"cmd": format!("new C{c2} {patch}")}).to_string()),
            TransportEvent::TextDelta("manager".to_owned()),
            completed(),
        ];
        *queue = std::iter::once(round3).chain(queue.drain(1..)).collect();
    }
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "follow child creation refused: {:?}", world.refusals());
    let child = world
        .host
        .live_handles()
        .into_iter()
        .find(|handle| *handle != parent)
        .expect("the follow child exists");
    for _ in 0..8_000 {
        world.step(1_000);
        if world.transport.requests().len() >= 6 {
            break;
        }
        std::thread::sleep(Duration::from_micros(50));
    }
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 6, "three parent rounds and three follow child rounds");
    assert!(world.refusals().is_empty(), "follow rounds refused: {:?}", world.refusals());
    let first = plain_text(&requests[3]);
    let second = plain_text(&requests[4]);
    let third = plain_text(&requests[5]);
    assert!(first.contains("alpha") && !first.contains("beta") && !first.contains("manager"), "first follow child prefix: {first}");
    assert!(second.contains("follow-one") && !second.contains("follow-two"), "second round follows the committed tail: {second}");
    assert!(third.contains("follow-one") && third.contains("follow-two") && !third.contains("follow-three"), "third round follows the committed tail: {third}");
    assert!(!third.contains("beta") && !third.contains("manager"), "the anchor node's own output and later parent output stay out: {third}");
    let rows = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let rows = archive
            .select_as(&Principal::host(), "SELECT id,parent FROM checkpoints WHERE trigger_id='T2' ORDER BY id", &[])
            .unwrap();
        assert_eq!(rows.len(), 3, "three follow child commits: {rows:?}");
        assert_eq!(rows[1][1].as_i64(), rows[0][0].as_i64(), "second commit follows the first: {rows:?}");
        assert_eq!(rows[2][1].as_i64(), rows[1][0].as_i64(), "third commit follows the second: {rows:?}");
        assert!(archive.load(rows[2][0].as_i64().unwrap()).unwrap().items().any(|item| item.to_string().contains("follow-three")));
        assert!(archive.load(c2).unwrap().items().any(|item| item.to_string().contains("beta")));
        rows
    };
    let child_head = world.host.archive().head(Some(child)).expect("child head");
    assert_eq!(Some(child_head), rows[2][0].as_i64());
    assert_eq!(world.host.archive().head(Some(parent)), Some(4), "the parent head is its own latest commit, not the child");
}

#[test]
fn a_rewind_gate_threshold_child_runs_three_rounds_on_a_trimmed_fixed_prefix() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("old-one".to_owned()), completed()],
        vec![TransportEvent::TextDelta("middle-two".to_owned()), completed()],
        vec![TransportEvent::TextDelta("anchor-three".to_owned()), completed()],
        vec![],
        vec![TransportEvent::TextDelta("cut-child-one".to_owned()), completed()],
        vec![TransportEvent::TextDelta("cut-child-two".to_owned()), completed()],
        vec![TransportEvent::TextDelta("cut-child-three".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let parent = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m")), world.now)
        .unwrap();
    for _ in 0..3 {
        world.deliver("m");
        world.settle();
    }
    let c3 = world.host.archive().head(Some(parent)).expect("round 3 anchor");
    {
        let transport = &world.transport;
        let mut queue = transport.source.lock().unwrap();
        assert_eq!(queue.len(), 4, "round 4 plus three child scripts remain");
        let patch = json!({
            "source": {"kind": "periodic", "period_ms": 1000},
            "limits": {"max_fires": 3, "expires_at_us": 900_000_000, "budget": {"rpm_class": "reserved"}},
            "input": {"blocks": [{"kind": "text", "text": "trimmed child"}]},
            "lifecycle": {"renew_mode": "auto"},
            "context": {"follow": false, "rewind_gate": {"turns": 1}},
        })
        .to_string();
        let round4 = vec![
            call("c1", "tg", &json!({"cmd": format!("new C{c3} {patch}")}).to_string()),
            TransportEvent::TextDelta("manager".to_owned()),
            completed(),
        ];
        *queue = std::iter::once(round4).chain(queue.drain(1..)).collect();
    }
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "rewind child creation refused: {:?}", world.refusals());
    let child = world
        .host
        .live_handles()
        .into_iter()
        .find(|handle| *handle != parent)
        .expect("the trimmed child exists");
    let anchors = world.host.harness_mut().drain_anchor_events();
    let mut trimmed_seen = false;
    for event in anchors {
        if let hyperreactor_kernel::harness::AnchorEvent::Bound { node, trimmed: Some(trim), .. } = event
            && node == c3
        {
            trimmed_seen = true;
            assert_eq!(trim.gate, "turns");
            assert_eq!(trim.budget, 1);
            assert!(trim.before > trim.after, "the accumulated amount crossed the gate: {trim:?}");
            assert_eq!(trim.after, 1, "the turn gate left one kept segment: {trim:?}");
            assert!(!trim.cut.is_empty(), "the oldest segment was cut: {trim:?}");
        }
    }
    assert!(trimmed_seen, "binding C{c3} reported the accumulated rewind trim");
    for _ in 0..8_000 {
        world.step(1_000);
        if world.transport.requests().len() >= 7 {
            break;
        }
        std::thread::sleep(Duration::from_micros(50));
    }
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 7, "four parent rounds and three trimmed child rounds");
    let first = stable_prefix_text(&requests[4]);
    for request in &requests[4..7] {
        assert_eq!(stable_prefix_text(request), first, "all three rounds bind the same trimmed fixed prefix outside volatile notices");
    }
    assert!(first.contains("middle-two"), "the kept segment reaches the child: {first}");
    for excluded in ["old-one", "anchor-three", "manager", "cut-child-one", "cut-child-two"] {
        assert!(!first.contains(excluded), "trimmed fixed prefix must not contain {excluded}: {first}");
    }
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let rows = archive
            .select_as(&Principal::host(), "SELECT id,parent FROM checkpoints WHERE trigger_id='T2' ORDER BY id", &[])
            .unwrap();
        assert_eq!(rows.len(), 3, "three trimmed child commits: {rows:?}");
        let trimmed_parent = rows[0][1].as_i64().expect("trimmed root parent");
        assert_eq!(rows[1][1].as_i64(), Some(trimmed_parent));
        assert_eq!(rows[2][1].as_i64(), Some(trimmed_parent));
        let root = archive.node(trimmed_parent).unwrap().expect("trimmed root was saved");
        assert_eq!(root.parent, None, "the trimmed prefix is a new self-contained root");
        let root_items: String = archive.load(trimmed_parent).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join("\n");
        assert!(root_items.contains("middle-two") && !root_items.contains("old-one"), "{root_items}");
        let old_one: String = archive.load(c3).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join("\n");
        assert!(old_one.contains("anchor-three"), "the anchor node and older history remain inspectable: {old_one}");
    }
   let child_head = world.host.archive().head(Some(child)).expect("child head");
   let rows = world.host.harness_mut().archive_mut().unwrap().select_as(&Principal::host(), "SELECT id FROM checkpoints WHERE trigger_id='T2' ORDER BY id", &[]).unwrap();
   assert_eq!(child_head, rows[2][0].as_i64().unwrap());
}

#[test]
fn cross_branch_node_anchor_needs_product_read_and_denial_never_moves_the_anchor() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("beta".to_owned()), completed()],
        vec![TransportEvent::TextDelta("own".to_owned()), completed()],
        vec![
            call("c1", "tg", &json!({"cmd": format!("new C__ANCHOR__ {}", child_patch("intr"))}).to_string()),
            TransportEvent::TextDelta("intruder".to_owned()),
            completed(),
        ],
        vec![
            call("c1", "tg", &json!({"cmd": format!("new C__ANCHOR__ {}", child_patch("allowed"))}).to_string()),
            TransportEvent::TextDelta("approved".to_owned()),
            completed(),
        ],
        vec![TransportEvent::TextDelta("child-ran".to_owned()), completed()],
        vec![
            call("e1", "edit", r#"[{"Keep":2}]"#),
            TransportEvent::TextDelta("after-refusal".to_owned()),
            completed(),
        ],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let source = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(text_trigger("m1")), world.now)
        .unwrap();
    let consumer = world
        .host
        .register(1, Ring::System, Rights::ALL, Arc::new(text_trigger("m2")), world.now)
        .unwrap();
    for _ in 0..2 {
        world.deliver("m1");
        world.settle();
    }
    let c2 = world.host.archive().head(Some(source)).expect("source round 2 commit");
    {
        let mut queue = world.transport.source.lock().unwrap();
        for script in queue.iter_mut() {
            for event in script.iter_mut() {
                if let TransportEvent::FunctionArgsDone { arguments, .. } = event {
                    *arguments = arguments.replace("__ANCHOR__", &c2.to_string());
                }
            }
        }
    }
    world.deliver("m2");
    world.settle();
    let own = world.host.archive().head(Some(consumer)).expect("consumer initial commit");
    let count_before = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM checkpoints", &[]).unwrap()[0][0].as_i64().unwrap()
    };
    assert!(world.host.archive().reaches(consumer, Ring::System, c2, Verb::Read).unwrap() == false, "consumer starts without source Read");

    // The anchor node c2 exists, but it belongs to another branch the consumer
    // may not read: the command is refused and never falls back to its own node.
    world.deliver("m2");
    world.settle();
    let refusals = world.refusals();
    assert_eq!(refusals.len(), 1, "cross-branch anchor refused once: {refusals:?}");
    assert_eq!(refusals[0].data["op"], "tg");
    let reason = refusals[0].data["reason"].as_str().unwrap_or_default();
    assert!(!reason.is_empty(), "{refusals:?}");
    assert!(handle_by_channel(&world.host, "intr").is_none(), "no child was created from the unauthorized anchor");
    assert_eq!(world.host.live_handles(), vec![source, consumer]);
    let own_after_refusal = world.host.archive().head(Some(consumer)).expect("consumer round still committed");
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        assert_eq!(archive.node(own_after_refusal).unwrap().unwrap().parent, Some(own), "the refusal did not silently switch anchors: the round committed from its own prefix");
        assert_eq!(archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM checkpoints", &[]).unwrap()[0][0].as_i64(), Some(count_before + 1), "only the consumer's own commit was added");
    }
    assert_eq!(world.host.archive().head(Some(source)), Some(c2), "source head unchanged");

    // Production root grant gives the consumer archive Read on the source branch.
    world.host.allow_root(consumer, source, "read").unwrap();
    assert!(world.host.archive().reaches(consumer, Ring::System, c2, Verb::Read).unwrap());
    world.deliver("m2");
    world.settle();
    assert_eq!(world.refusals().len(), 1, "no new refusal after the product root read: {:?}", world.refusals());
    let allowed = handle_by_channel(&world.host, "allowed").expect("the authorized child exists");
    world.deliver("allowed");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 6, "source two, consumer three, child one");
    let child_request = plain_text(&requests[5]);
    assert!(child_request.contains("alpha"), "the child starts from context before the anchor: {child_request}");
    assert!(!child_request.contains("beta") && !child_request.contains("own"), "anchor node's own output is excluded: {child_request}");
    assert_eq!(world.host.archive().head(Some(source)), Some(c2));
    let source_before_edit = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM checkpoints", &[]).unwrap()[0][0].as_i64().unwrap()
    };

    // The read-only anchored child is not escalated to Edit on the source branch.
    world.deliver("allowed");
    world.settle();
    let refusals = world.refusals();
    assert_eq!(refusals.len(), 2, "the child's edit was refused: {refusals:?}");
    assert_eq!(refusals[1].data["op"], "edit");
    assert!(refusals[1].data["reason"].as_str().unwrap_or_default().contains("not authorized"), "{refusals:?}");
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let edits = archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM edit_index", &[]).unwrap();
        assert_eq!(edits[0][0].as_i64(), Some(0), "no edit node was published: {edits:?}");
        let after = archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM checkpoints", &[]).unwrap()[0][0].as_i64().unwrap();
        assert_eq!(after, source_before_edit + 1, "only the child's ordinary commit was added");
        let old = archive.load(c2).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join(" ");
        assert!(old.contains("beta"), "the anchor node and old content remain reviewable: {old}");
    }
   let _ = allowed;
}

// ---------------------------------------------------------------------------
// W6.3 optimistic concurrency for Edit and pending-commit visibility
// ---------------------------------------------------------------------------

#[test]
fn concurrent_edits_from_one_in_flight_prefix_publish_one_winner_and_reject_the_stale_round() {
    let config = HostConfig::default();
    let mut trigger = text_trigger("m");
    trigger.schedule.max_inflight = Some(2);
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![
            call("e1", "edit", r#"[{"Keep":1},{"Edit":[1,"winner-one"]}]"#),
            completed(),
        ],
        vec![
            call("e2", "edit", r#"[{"Keep":1},{"Edit":[1,"winner-two"]}]"#),
            completed(),
        ],
        vec![TransportEvent::TextDelta("after-edit".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handle = world.register(0, trigger);
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty());

    // Two in-flight rounds share the same committed prefix. Each asks for an
    // Edit of it; the first moves the head, the second must not publish a
    // sibling or overwrite the winning prefix.
    world.deliver("m");
    world.deliver("m");
    world.settle();
    let edited = world.host.archive_mut().drain_events();
    assert_eq!(edited.len(), 1, "exactly one concurrent Edit was published: {edited:?}");
    let edit_node = match edited[0] {
        hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node, .. } => node,
    };
    let winner_text = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let text: String = archive.load(edit_node).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join(" ");
        assert!(text.contains("winner-one") ^ text.contains("winner-two"), "one winning edit text is present: {text}");
        if text.contains("winner-one") { "winner-one" } else { "winner-two" }
    };
    let loser_text = if winner_text == "winner-one" { "winner-two" } else { "winner-one" };
    let refusals = world.refusals();
    assert_eq!(refusals.len(), 1, "the stale edit is explicitly refused: {refusals:?}");
    assert!(refusals[0].data["reason"].as_str().unwrap_or_default().contains("stale edit"), "{refusals:?}");
    let aborted: Vec<_> = world
        .events(EventKind::RoundAborted)
        .into_iter()
        .filter(|event| event.data["reason"].as_str().unwrap_or_default().contains("archive edit conflict"))
        .collect();
    assert_eq!(aborted.len(), 1, "the stale concurrent round is aborted without committing");
    {
        let head = world.host.archive().head(Some(handle)).expect("committed head");
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let edits = archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM edit_index", &[]).unwrap();
        assert_eq!(edits[0][0].as_i64(), Some(1), "one edit row only: {edits:?}");
        let commits = archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM checkpoints WHERE trigger_id='T1'", &[]).unwrap();
        assert_eq!(commits[0][0].as_i64(), Some(3), "baseline commit, edit node and the winner's commit only: {commits:?}");
        let text: String = archive.load(head).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join(" ");
        assert!(text.contains(winner_text), "the winning edit stays in the head prefix: {text}");
    }
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4, "three edit-window requests plus follow-up");
    let follow = plain_text(&requests[3]);
    assert!(follow.contains(winner_text), "the next round reads the winning edited prefix: {follow}");
    assert!(!follow.contains(loser_text), "the losing concurrent edit is absent: {follow}");
    assert!(!follow.contains("alpha"), "the original alpha was replaced by the winning edit: {follow}");
}

#[test]
fn an_edit_in_the_round_after_a_pending_commit_waits_for_visibility_and_succeeds() {
    let db = temp_db("w6-3-pending-edit");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![
            call("s1", "sql", r#"{"query":"SELECT count(*) AS n FROM checkpoints"}"#),
            call("e1", "edit", r#"[{"Keep":1},{"Edit":[1,"edited-while-pending"]}]"#),
            completed(),
        ],
        vec![TransportEvent::TextDelta("after-edit".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    world.path = Some(db.clone());
    let _handle = world.register(0, text_trigger("m"));
    let slow = rusqlite::Connection::open(&db).unwrap();
    slow.execute_batch(
        "CREATE TRIGGER slow_insert BEFORE INSERT ON checkpoints BEGIN \
         SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL \
         SELECT x+1 FROM c WHERE x < 4000000) SELECT x FROM c); END;",
    )
    .unwrap();

    // Round 1 commits, but its archive point is still pending.
    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 1);
    assert!(!world.host.archive().writes_ready(), "the writer is still owed the first commit");

    // Round 2 has no SQL block, so it starts and sends its request at once; its
    // model Edit arrives while the previous point is still unstamped.
    world.deliver("m");
    let mut sent = false;
    for _ in 0..20_000 {
        world.step(0);
        if world.transport.requests().len() >= 2 {
            sent = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(sent, "the non-SQL edit round was not held back at start");
    // Keep host time fixed while the slow writer catches up; the committing
    // round must wait rather than reject with "no visible checkpoint".
    let mut edited = false;
    for _ in 0..20_000 {
        world.step(0);
        let count = {
            let archive = world.host.harness_mut().archive_mut().unwrap();
            archive.select_as(&Principal::host(), "SELECT count(*) AS n FROM edit_index", &[]).unwrap()[0][0].as_i64().unwrap_or(0)
        };
        if count == 1 {
            edited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(edited, "the pending edit eventually published after the writer stamped the previous commit; refusals={:?}", world.refusals());
    assert!(
        !world.refusals().iter().any(|event| event.data["reason"].as_str().unwrap_or_default().contains("no visible checkpoint")),
        "pending edit must not be refused for invisibility: {:?}",
        world.refusals()
    );
    assert!(
        !world.events(EventKind::RoundAborted).iter().any(|event| event.data["reason"].as_str().unwrap_or_default().contains("no visible checkpoint")),
        "pending edit round was not aborted for invisibility"
    );
    world.settle();
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3);
    let follow = plain_text(&requests[2]);
    assert!(follow.contains("edited-while-pending"), "the next round reads the edited prefix: {follow}");
    assert!(follow.contains("NotYetVisible") && follow.contains("[sql] failed: not yet visible"), "a SQL tool call during pending writes gets the explicit not-yet-visible state, not stale rows: {follow}");
    {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        let row = archive.select_as(&Principal::host(), "SELECT node FROM edit_index LIMIT 1", &[]).unwrap();
        let edit_node = row[0][0].as_i64().expect("one edit node");
        let edited: String = archive.load(edit_node).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join(" ");
        assert!(edited.contains("edited-while-pending") && !edited.contains("alpha"), "the edit node replaced alpha: {edited}");
    }
    drop(slow);
    drop(world);
    cleanup(&db);
}

// ---------------------------------------------------------------------------
// W6.5 writer failure recovery and bounded pending diagnostics
// ---------------------------------------------------------------------------

#[test]
fn a_failed_writer_recovers_for_plain_model_rounds_without_a_sql_waiter() {
    let db = temp_db("w6-5-plain-recover");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("beta".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    world.path = Some(db.clone());
    let handle = world.register(0, text_trigger("m"));
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON checkpoints BEGIN \
         SELECT RAISE(ABORT, 'injected write failure'); END;",
    )
    .unwrap();

    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 1);
    let mut failed = false;
    for _ in 0..2_000 {
        if world.host.archive().writer_failed() {
            failed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(failed, "the injected batch failed the writer");
    assert!(world.host.archive().has_unwritten());
    assert!(
        world.host.archive().commit_ready().is_err(),
        "the commit preflight explicitly refuses a stopped writer"
    );
    assert!(world.host.archive().head(Some(handle)).is_none(), "the failed point is not visible");

    // Clear the fault. No SQL block or SQL waiter exists; the plain next round
    // must still drive the bounded recovery and both commits land.
    conn.execute_batch("DROP TRIGGER fail_insert;").unwrap();
    world.deliver("m");
    let mut recovered = false;
    for _ in 0..2_000 {
        world.step(1_000);
        if world.host.archive().writer_restarts() >= 1 && world.host.archive().writes_ready() {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(recovered, "the plain next round triggered writer recovery without a SQL waiter");
    world.settle();
    assert!(world.host.archive().writes_ready());
    assert_eq!(world.host.archive().pending_points(), 0, "stamped recovery points are pruned");
    assert!(world.refusals().is_empty());
    assert!(
        !world.events(EventKind::RoundAborted).iter().any(|event| event.data["reason"].as_str().unwrap_or_default().contains("archive")),
        "no round was falsely aborted by the earlier archive failure"
    );
    let head = world.host.archive().head(Some(handle)).expect("the second commit is visible");
    let all: String = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        archive.load(head).unwrap().items().map(|item| item.to_string()).collect::<Vec<_>>().join(" ")
    };
   assert!(all.contains("alpha") && all.contains("beta"), "both points were re-enqueued and archived: {all}");
   drop(conn);
   drop(world);
   cleanup(&db);
}

// ---------------------------------------------------------------------------
// W6.4 Program text bounds, states, source visibility and authorization
// ---------------------------------------------------------------------------

fn program_trigger_for(channel: &str, id: u64, function: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: channel.to_owned() });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef { id, version: None, function: function.to_owned() });
    config.limits.max_fires = Some(100);
    config.limits.expires_at_us = Some(1_000_000_000);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

#[test]
fn program_text_is_bounded_authorized_source_labelled_and_distinguishable() {
    let mut registry = program_reporter();
    let add = |registry: &mut ProgramRegistry, id: u64, name: &str, body: hyperreactor_kernel::host::program::ProgramFn| {
        registry.install(
            ProgramSpec::new(
                id,
                ProgramLimits {
                    concurrency: 4.try_into().unwrap(),
                    pending_per_trigger: 8.try_into().unwrap(),
                    default: ProgramPolicy::Ordered,
                    rights: Rights::ALL,
                },
            )
            .entry(EntrySpec {
                name: name.to_owned(),
                access: Access::Concurrent(2.try_into().unwrap()),
                default: ProgramPolicy::Ordered,
                rights: Rights::ALL,
                body: Body::Thread(body),
            }),
        );
    };
    let long: hyperreactor_kernel::host::program::ProgramFn = Arc::new(|ctx| {
        ctx.renew();
        ctx.text(&"x".repeat(6000));
        Ok(())
    });
    let failing: hyperreactor_kernel::host::program::ProgramFn = Arc::new(|ctx| {
        ctx.text("partial-before-fail");
        Err("boom".to_owned())
    });
    let silent: hyperreactor_kernel::host::program::ProgramFn = Arc::new(|_ctx| Ok(()));
    add(&mut registry, 18, "long", long);
    add(&mut registry, 19, "fail", failing);
    add(&mut registry, 20, "silent", silent);

    let scripts = vec![
        vec![TransportEvent::TextDelta("model-1".to_owned()), completed()],
        vec![TransportEvent::TextDelta("model-2".to_owned()), completed()],
        vec![
            call("stop-long", "tg", r#"{"cmd":"stop T3 all"}"#),
            TransportEvent::TextDelta("model-3".to_owned()),
            completed(),
        ],
        vec![TransportEvent::TextDelta("model-4".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, registry);
    let prog_report = world.register(1, program_trigger_for("prog17", 17, "report"));
    let prog_long = world.register(2, program_trigger_for("prog18", 18, "long"));
    let prog_fail = world.register(3, program_trigger_for("prog19", 19, "fail"));
    let prog_silent = world.register(4, program_trigger_for("prog20", 20, "silent"));
    let blocks = vec![
        program_block("program:17.report"),
        program_block("program:18.long"),
        program_block("program:19.fail"),
        program_block("program:20.silent"),
        program_block("program:99.nope"),
    ];
    let model = world
        .host
        .register(0, Ring::System, Rights::ALL, Arc::new(model_trigger("m", blocks)), world.now)
        .unwrap();
    for producer in [prog_report, prog_long, prog_fail, prog_silent] {
        world.host.allow_root(model, producer, "read").unwrap();
    }
    world.host.allow_root(model, prog_long, "stop").unwrap();

    // Before any Program ran, installed sources are empty and a missing source
    // is explicitly not wired; neither is an empty string.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    let first = suffix_text(&requests[0]);
    assert!(first.contains("[program program:17.report] empty"), "{first}");
    assert!(first.contains("[program program:18.long] empty"), "{first}");
    assert!(first.contains("[program program:19.fail] empty"), "{first}");
    assert!(first.contains("[program program:20.silent] empty"), "{first}");
    assert!(first.contains("[program program:99.nope] not-wired:"), "{first}");

    for channel in ["prog17", "prog18", "prog19", "prog20"] {
        world.deliver(channel);
        world.settle();
    }
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2);
    let second = suffix_text(&requests[1]);
    assert!(second.contains("[program program:17.report] text:"), "{second}");
    assert!(second.contains("program says hi"), "{second}");
    assert!(second.contains("[program program:18.long] text:"), "{second}");
    assert!(second.contains("(truncated at 4096 bytes)"), "bounded Program text declares truncation: {}", &second[..second.len().min(500)]);
    assert!(second.contains(&"x".repeat(4096)), "Program kept the bounded prefix");
    assert!(!second.contains(&"x".repeat(4097)), "Program text kept at most the per-source cap");
    assert!(second.contains("[program program:19.fail] failed: boom"), "{second}");
    assert!(!second.contains("partial-before-fail"), "a failed Program does not keep partial old text");
    assert!(second.contains("[program program:20.silent] empty"), "{second}");

    // Stop the long producer and withdraw the report producer's root Read: old
    // bytes are cleared and the next round sees explicit non-leaking states.
    world.deliver("m");
    world.settle();
    assert!(world.refusals().is_empty(), "stop command refused: {:?}", world.refusals());
    world.host.withdraw_root(model, prog_report, "read");
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4);
    let fourth = suffix_text(&requests[3]);
    assert!(fourth.contains("[program program:18.long] failed: producer stopped"), "{}", &fourth[..fourth.len().min(1200)]);
    assert!(!fourth.contains(&"x".repeat(32)), "stopped producer's old text is cleared");
    assert!(fourth.contains("[program program:17.report] failed: not authorized"), "{fourth}");
    assert!(!fourth.contains("program says hi"), "revoked Program text never leaks: {fourth}");
    assert!(fourth.contains("[program program:19.fail] failed: boom"), "{fourth}");
    assert!(fourth.contains("[program program:20.silent] empty"), "{fourth}");
    let _ = (prog_report, prog_fail, prog_silent);
}

#[test]
fn the_model_sql_tool_reports_rows_errors_and_refusals_as_tool_results() {
    let scripts = vec![
        vec![
            call("s1", "sql", r#"{"query":"SELECT 1 AS value"}"#),
            TransportEvent::TextDelta("first".to_owned()),
            completed(),
        ],
        vec![
            call("s2", "sql", r#"{"query":"SELECT * FROM missing_table"}"#),
            TransportEvent::TextDelta("second".to_owned()),
            completed(),
        ],
        vec![
            call("s3", "sql", r#"{"query":"SELECT * FROM payloads"}"#),
            TransportEvent::TextDelta("third".to_owned()),
            completed(),
        ],
        vec![TransportEvent::TextDelta("fourth".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let _handle = world.register(0, text_trigger("m"));
    for _ in 0..4 {
        world.deliver("m");
        world.settle();
    }
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4);
    assert!(world.refusals().is_empty(), "sql tool outcomes are tool results, not refusals: {:?}", world.refusals());
    let second = plain_text(&requests[1]);
    assert!(second.contains("\"state\":\"Rows\""), "the rows tool result: {second}");
    assert!(second.contains("SELECT 1") == false);
    let third = plain_text(&requests[2]);
    assert!(third.contains("\"state\":\"Failed\"") && third.contains("query failed:"), "the error tool result: {third}");
    assert!(third.contains("missing_table"), "{third}");
    let fourth = plain_text(&requests[3]);
    assert!(fourth.contains("not authorized"), "the hidden table refusal reaches the model: {fourth}");
    assert!(!fourth.contains("payloads ="), "no hidden row data is returned: {fourth}");
}

#[test]
fn host_try_new_reports_an_unopenable_archive_path_instead_of_running_unwired() {
    let dir = temp_db("w6-archive-is-directory");
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = HostConfig::default();
    config.archive.path = Some(dir.to_string_lossy().into_owned());
    let device = Arc::new(RecordingDevice::default());
    let result = Host::try_new(
        config,
        HostDeps {
            device,
            output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
            model: None,
            bus: Default::default(),
            programs: ProgramRegistry::new(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let error = match result {
        Ok(_) => panic!("an archive path that is a directory must not open as an unwired host"),
        Err(error) => error,
    };
    assert!(error.contains("archive.path") && error.contains("cannot be opened"), "{error}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_stale_plain_round_from_the_edited_prefix_is_aborted_and_cannot_overwrite_the_edit() {
    let mut trigger = text_trigger("m");
    trigger.schedule.max_inflight = Some(2);
    let scripts = vec![
        (0, vec![TransportEvent::TextDelta("alpha".to_owned()), completed()]),
        (0, vec![call("e1", "edit", r#"[{"Keep":1},{"Edit":[1,"winner-edit"]}]"#), completed()]),
        (300, vec![TransportEvent::TextDelta("late-plain".to_owned()), completed()]),
        (0, vec![TransportEvent::TextDelta("after".to_owned()), completed()]),
    ];
    let transport = DelayedTransport::new(scripts);
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.security.policy = open_policy();
    let model_transport: Arc<dyn ModelTransport + Send + Sync> = Arc::new(transport.clone());
    let mut host = Host::new(
        config,
        HostDeps {
            device: Arc::new(RecordingDevice::default()),
            output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
            model: Some(model_transport),
            bus: Default::default(),
            programs: ProgramRegistry::new(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut now = NOW;
    let handle = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), now).unwrap();
    host.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now);
    for _ in 0..10_000 {
        now += 1_000;
        host.step(now);
        if transport.requests().len() >= 1 && host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!(transport.requests().len(), 1, "baseline committed");
    // Both in-flight rounds start from the same archived prefix: the Edit is
    // applied first; the delayed ordinary response has no Edit intent at all.
    host.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now);
    host.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now);
    for _ in 0..20_000 {
        now += 1_000;
        host.step(now);
        if transport.requests().len() >= 3 && host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    assert_eq!(transport.requests().len(), 3, "the edit and the late plain round both answered");
    for _ in 0..5_000 {
        now += 1_000;
        host.step(now);
        if host.archive().writes_ready() && host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    let edited = host.archive_mut().drain_events();
    assert_eq!(edited.len(), 1, "only the winning Edit published a node: {edited:?}");
    let aborted: Vec<String> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundAborted)
        .filter_map(|event| event.data["reason"].as_str().map(str::to_owned))
        .collect();
    assert!(
        aborted.iter().any(|reason| reason.contains("archive commit conflict") && reason.contains("stale archive commit")),
        "the stale plain round is aborted explicitly before commit: {aborted:?}"
    );
    let refused = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("intent.refused".to_owned()))
        .count();
    assert_eq!(refused, 0, "the stale plain round involved no Edit refusal");
    let head = host.archive().head(Some(handle)).expect("winning branch archived");
    {
        let archive = host.harness_mut().archive_mut().unwrap();
        let items: Vec<String> = archive.load(head).unwrap().items().map(|item| item.to_string()).collect();
        assert!(items.iter().any(|item| item.contains("winner-edit")), "winner archived: {items:?}");
        assert!(items.iter().all(|item| !item.contains("late-plain")), "late plain output never archived: {items:?}");
    }
    let committed: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::RoundCommitted)
        .collect();
    assert_eq!(committed.len(), 2, "baseline + winning edit round committed; stale round never emitted RoundCommitted");
    // The next round, including its suffix, is built from the edited winner
    // branch; neither the overwritten text nor the late plain output leaks.
    host.deliver(Event::ExternalChannel { channel: "m".to_owned() }, now);
    for _ in 0..20_000 {
        now += 1_000;
        host.step(now);
        if transport.requests().len() >= 4 && host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    for _ in 0..5_000 {
        now += 1_000;
        host.step(now);
        if host.archive().writes_ready() { break; }
        std::thread::sleep(Duration::from_micros(200));
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 4);
    let next = plain_text(&requests[3]);
    assert!(next.contains("winner-edit"), "next prefix keeps the winner: {next}");
    assert!(!next.contains("late-plain"), "next prefix excludes the rejected plain round: {next}");
    assert!(!next.contains("alpha"), "next prefix excludes the replaced alpha: {next}");
}

#[test]
fn field_scoped_root_read_never_widens_into_archive_branch_read() {
    let mut world = World::new(
        HostConfig::default(),
        vec![vec![TransportEvent::TextDelta("alpha".to_owned()), completed()]],
        ProgramRegistry::new(),
    );
    let source = world.register(0, text_trigger("src"));
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).expect("source commit visible");
    let consumer = world.register(1, text_trigger("c"));
    for field_op in ["read:source"] {
        world.host.allow_root(consumer, source, field_op).unwrap();
        assert!(world.host.harness().has(consumer, source, field_op), "Harness keeps the field grant {field_op}");
        assert!(
            !world.host.archive().reaches(consumer, Ring::Reactor, head, Verb::Read).unwrap(),
            "field-scoped {field_op} must not become whole-branch archive Read"
        );
        world.host.withdraw_root(consumer, source, field_op);
        assert!(!world.host.harness().has(consumer, source, field_op));
        assert!(!world.host.archive().reaches(consumer, Ring::Reactor, head, Verb::Read).unwrap());
    }
    world.host.allow_root(consumer, source, "read").unwrap();
    assert!(world.host.harness().has(consumer, source, "read"));
    assert!(world.host.archive().reaches(consumer, Ring::Reactor, head, Verb::Read).unwrap());
    world.host.withdraw_root(consumer, source, "read");
    assert!(!world.host.harness().has(consumer, source, "read"));
    assert!(!world.host.archive().reaches(consumer, Ring::Reactor, head, Verb::Read).unwrap());
}

#[test]
fn forty_consecutive_ordinary_model_rounds_commit_on_the_default_private_archive() {
    let rounds = 40usize;
    let scripts = (0..rounds)
        .map(|index| vec![TransportEvent::TextDelta(format!("round-{index}")), completed()])
        .collect();
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let mut trigger = text_trigger("m");
    trigger.schedule.max_inflight = Some(1);
    let handle = world.register(0, trigger);
    for index in 0..rounds {
        let before = world.transport.requests().len();
        world.deliver("m");
        let mut progressed = false;
        for _ in 0..4_000 {
            world.step(1_000);
            if world.transport.requests().len() > before
                && world.host.rounds().is_empty()
                && world.host.llm_rounds().is_empty()
            {
                progressed = true;
                break;
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        assert!(progressed, "ordinary round {index} started and completed without an archive abort");
    }
    for _ in 0..20_000 {
        world.step(1_000);
        if world.host.archive().writes_ready()
            && world.host.rounds().is_empty()
            && world.host.llm_rounds().is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(world.host.archive().is_wired());
    assert!(world.host.archive().writes_ready(), "the writer catches up all {rounds} commits");
    assert!(!world.host.archive().writer_failed(), "the default private archive writer stays healthy");
    assert_eq!(world.transport.requests().len(), rounds, "every round reached the transport");
    let committed = world.events(EventKind::RoundCommitted).len();
    assert_eq!(committed, rounds, "every ordinary model round emitted RoundCommitted");
    let aborted = world.events(EventKind::RoundAborted);
    assert!(aborted.is_empty(), "no archive commit failed or aborted: {aborted:?}");
    let failed_commits: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| serde_json::to_string(&event.data).unwrap_or_default().contains("archive commit failed"))
        .collect();
    assert!(failed_commits.is_empty(), "no archive commit failure was reported: {failed_commits:?}");
    let head = world.host.archive().head(Some(handle)).expect("final committed node is mapped and visible");
    let archive = world.host.harness_mut().archive_mut().unwrap();
    let items: Vec<String> = archive.load(head).unwrap().items().map(|item| item.to_string()).collect();
    assert!(items.iter().any(|item| item.contains("round-39")), "the last ordinary round is archived: {items:?}");
}

// ---------------------------------------------------------------------------
// W6-r2: explicit archive mode contract, lifecycle and query watermarks
// ---------------------------------------------------------------------------

/// A HostConfig that passes the formal `HostConfig::check` validation: the
/// validator insists on a named device page and model route even when the test
/// supplies a recording device and a scripted transport directly.
fn checkable(mut config: HostConfig) -> HostConfig {
    config.device.url = "about:blank".to_owned();
    config.model = Some(ModelConfig::Script(ScriptModelConfig {
        path: "w6-script.json".to_owned(),
        ..Default::default()
    }));
    config
}

fn host_deps_for_config_check() -> HostDeps {
    HostDeps {
        device: Arc::new(RecordingDevice::default()),
        output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
        model: None,
        bus: Default::default(),
        programs: ProgramRegistry::new(),
        runners: Vec::new(),
        clock: Arc::new(ManualClock::new(NOW)),
    }
}

#[test]
fn archive_mode_contract_is_ephemeral_by_default_and_refuses_pure_memory_explicitly() {
    // 1. `memory` is refused at configuration validation with the reason and
    // the alternatives named, both as a typed config and as raw JSON.
    let mut memory = HostConfig::default();
    memory.archive.mode = Some(ArchiveMode::Memory);
    let text = serde_json::to_string(&checkable(memory.clone())).unwrap();
    assert!(text.contains("\"mode\":\"memory\""), "{text}");
    let errors = HostConfig::check(&text, NOW).err().expect("mode=memory is refused");
    let error = errors
        .iter()
        .find(|error| error.path == "archive.mode")
        .unwrap_or_else(|| panic!("archive.mode error expected, got {errors:?}"));
    assert!(
        error.message.contains("memory")
            && error.message.contains("SQLITE_LOCKED")
            && error.message.contains("ephemeral")
            && error.message.contains("archive.path"),
        "the refusal names the cause and the supported choices: {}",
        error.message
    );
    let raw = r#"{"archive":{"mode":"memory"}}"#;
    let errors = HostConfig::check(raw, NOW).err().expect("raw mode=memory is refused");
    assert!(
        errors.iter().any(|error| error.path == "archive.mode" && error.message.contains("SQLITE_LOCKED")),
        "{errors:?}"
    );
    let refused = Host::try_new(checkable(memory), host_deps_for_config_check())
        .err()
        .expect("try_new cannot silently open another backing store for memory");
    assert!(refused.contains("archive.mode") && refused.contains("memory"), "{refused}");

    // 2. Contradictory or incomplete combinations are refused, valid ones pass.
    let mut ephemeral_with_path = HostConfig::default();
    ephemeral_with_path.archive.path = Some("should-not-be-used.sqlite".to_owned());
    ephemeral_with_path.archive.mode = Some(ArchiveMode::Ephemeral);
    let errors = HostConfig::check(&serde_json::to_string(&checkable(ephemeral_with_path)).unwrap(), NOW)
        .err()
        .expect("ephemeral + path is refused");
    assert!(
        errors.iter().any(|error| error.path == "archive.mode" && error.message.contains("cannot be combined")),
        "{errors:?}"
    );
    let mut durable_without_path = HostConfig::default();
    durable_without_path.archive.mode = Some(ArchiveMode::Durable);
    let errors = HostConfig::check(&serde_json::to_string(&checkable(durable_without_path)).unwrap(), NOW)
        .err()
        .expect("durable without path is refused");
    assert!(
        errors.iter().any(|error| error.path == "archive.mode" && error.message.contains("requires archive.path")),
        "{errors:?}"
    );
    let mut explicit_ephemeral = HostConfig::default();
    explicit_ephemeral.archive.mode = Some(ArchiveMode::Ephemeral);
    let (checked_ephemeral, _) = HostConfig::check(
        &serde_json::to_string(&checkable(explicit_ephemeral)).unwrap(),
        NOW,
    )
    .expect("explicit ephemeral passes the formal check");

    // 3. The default is `ephemeral`: a real SQLite file in the process temp
    // directory, already on disk while the host is alive, gone after drop.
    let world = World::new(HostConfig::default(), vec![], ProgramRegistry::new());
    let location = world.host.archive().location().expect("the default host is wired").to_owned();
    let path = PathBuf::from(&location);
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("hyperreact-archive-host-"), "temp archive name: {name}");
    assert!(name.ends_with(".sqlite"), "temp archive name: {name}");
    assert_eq!(
        path.parent().expect("a parent directory"),
        std::env::temp_dir().as_path(),
        "the ephemeral archive stays inside the process temp directory"
    );
    assert!(path.is_file(), "the default is an on-disk file, not pure memory: {location}");
    let header = std::fs::read(&path).expect("read the temp file header");
    assert!(header.starts_with(b"SQLite format 3\0"), "a real SQLite file on disk: {location}");
    drop(world);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut sidecar = path.clone().into_os_string();
        sidecar.push(suffix);
        assert!(
            !PathBuf::from(sidecar).exists(),
            "a clean drop removes the ephemeral file and its {suffix:?} sidecar: {location}"
        );
    }

    // 4. The formally checked explicit ephemeral config reaches the same
    // behavior through World::new (the real HostConfig::check path).
    let explicit_world = World::new(checked_ephemeral, vec![], ProgramRegistry::new());
    let explicit_location = explicit_world.host.archive().location().expect("wired").to_owned();
    assert!(PathBuf::from(&explicit_location).is_file(), "{explicit_location}");
    assert!(explicit_location.contains("hyperreact-archive-host-"), "{explicit_location}");
    drop(explicit_world);
    assert!(!PathBuf::from(&explicit_location).exists(), "explicit ephemeral is cleaned on drop");

    // 5. Durable: archive.path is opened at that exact path, never moved into
    // %TEMP% and never deleted by the host.
    let db = temp_db("w6-r2-mode-durable");
    let mut durable = HostConfig::default();
    durable.archive.path = Some(db.to_string_lossy().into_owned());
    durable.archive.mode = Some(ArchiveMode::Durable);
    let (checked_durable, _) = HostConfig::check(
        &serde_json::to_string(&checkable(durable)).unwrap(),
        NOW,
    )
    .expect("durable + path passes the formal check");
    let durable_world = World::new(checked_durable, vec![], ProgramRegistry::new());
    assert_eq!(
        durable_world.host.archive().location(),
        Some(db.to_string_lossy().as_ref()),
        "the durable archive stays exactly at archive.path"
    );
    assert!(db.is_file(), "the durable archive exists at its path");
    drop(durable_world);
    assert!(db.is_file(), "drop never deletes a caller-supplied durable archive");
    cleanup(&db);
}

#[test]
fn a_full_archive_writer_fails_explicitly_and_a_restart_commits_the_pending_point() {
    // A page-capped ephemeral archive: SQLite fails the writer with
    // SQLITE_FULL ("database or disk is full") instead of the test filling
    // the real disk.
    let mut host = ArchiveHost::ephemeral_limited(200).expect("page-capped ephemeral archive");
    let location = host.location().expect("wired").to_owned();
    let small = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![json!({"role": "user", "content": "fits"})],
        vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    host.commit(None, small).unwrap();
    assert!(host.await_writes(Duration::from_secs(5)), "the small commit fits under the cap");
    assert!(!host.writer_failed());
    assert!(host.query_watermarks().is_empty(), "no query was run yet");

    // A payload far beyond the cap makes the next writer batch fail.
    let big = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![json!({"role": "user", "content": "x".repeat(1_600_000)})],
        vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    host.commit(None, big).unwrap();
    let mut failed = false;
    for _ in 0..2_000 {
        if host.writer_failed() {
            failed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(failed, "the capped writer stops and is reported failed");
    let reason = host.writer_failure().expect("the writer keeps SQLite's failure reason");
    assert!(reason.to_lowercase().contains("full"), "SQLITE_FULL is named: {reason}");
    let preflight = host.commit_ready().expect_err("a failed writer refuses new commits explicitly");
    assert!(preflight.to_string().contains("writer failed"), "{preflight}");
    assert!(!host.await_writes(Duration::from_millis(30)), "the failed commit is not visible");

    // A SQL tool read must not substitute the old committed view: it gets the
    // explicit not-yet-visible outcome and records the unmet watermark.
    let blocked = host
        .sql_query(&RoundRef::host(0), "SELECT count(*) AS n FROM checkpoints", &[])
        .expect("not-yet-visible is an explicit SqlText, not a query error");
    assert_eq!(blocked, hyperreactor_kernel::sql_source::SqlText::Failed("not yet visible".into()));
    let record = host.query_watermarks().last().cloned().expect("the gated read is recorded");
    assert_eq!((record.kind, record.state.as_str()), ("tool", "NotYetVisible"));
    assert!(record.required > record.visible_tickets, "the required watermark was not reached: {record:?}");
    assert!(!record.reached() && !record.succeeded(), "{record:?}");
    assert!(host.writes_ready() == false && host.head(None).is_none());

    // Restarting the writer opens a fresh, uncapped connection and re-enqueues
    // only the unstamped point: the commit is not lost.
    assert!(host.recover_writer(), "a failed writer can be restarted on a fresh connection");
    assert!(host.await_writes(Duration::from_secs(5)), "the restarted writer commits the pending point");
    assert!(!host.writer_failed(), "the fresh writer stays healthy");
    assert!(host.writer_restarts() >= 1);
    let rows = host
        .sql_query(&RoundRef::host(0), "SELECT count(*) AS n FROM checkpoints", &[])
        .expect("the query succeeds once the watermark is visible");
    match rows {
        hyperreactor_kernel::sql_source::SqlText::Rows { text, .. } => {
            assert!(text.contains("2"), "both the small and the big checkpoint are visible: {text}")
        }
        other => panic!("expected rows after the restart, got {other:?}"),
    }
    let record = host.query_watermarks().last().cloned().expect("the successful read is recorded");
    assert_eq!((record.kind, record.state.as_str()), ("tool", "Rows"));
    assert!(record.succeeded() && record.reached(), "{record:?}");
    assert!(record.visible_tickets >= record.required && record.visible_version >= 2, "{record:?}");
    assert!(host.query_watermarks().iter().all(|record| !record.succeeded() || record.reached()));
    let close = host.close();
    assert!(close.is_ok(), "close joins the writer: {close:?}");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(!PathBuf::from(format!("{location}{suffix}")).exists(), "ephemeral file cleaned: {suffix}");
    }
}

#[test]
fn a_reader_holding_a_snapshot_does_not_block_concurrent_commits_or_lose_any() {
    let rounds = 12usize;
    let scripts: Vec<Vec<TransportEvent>> = (0..rounds)
        .map(|index| vec![TransportEvent::TextDelta(format!("wave-{index}")), completed()])
        .collect();
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let _handle = world.register(0, text_trigger("m"));
    let location = world.host.archive().location().expect("wired").to_owned();

    // An independent connection opens a WAL read snapshot and keeps it open
    // for the whole batch of commits.
    let reader = rusqlite::Connection::open(&location).expect("open the ephemeral file as a reader");
    reader.execute_batch("BEGIN").unwrap();
    let before: i64 = reader
        .query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0))
        .unwrap();
    assert!(before >= 1, "the initial root checkpoint exists before the snapshot");

    for index in 0..rounds {
        world.deliver("m");
        world.settle();
        assert_eq!(world.transport.requests().len(), index + 1, "round {index} reached the transport");
    }
    assert!(
        !world.host.archive().writer_failed(),
        "a held reader snapshot never makes the WAL writer fail"
    );
    assert!(world.host.archive().writes_ready(), "every commit is visible after the batch");
    let old_view: i64 = reader
        .query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0))
        .unwrap();
    assert_eq!(old_view, before, "the held snapshot keeps its old view while commits proceed");

    // Another reader opened now sees every single commit: none was lost.
    let fresh = rusqlite::Connection::open(&location).unwrap();
    let visible: i64 = fresh
        .query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0))
        .unwrap();
    assert_eq!(visible, before + rounds as i64, "one checkpoint per committed round, none lost");
    for index in 0..rounds {
        let found: i64 = fresh
            .query_row(
                "SELECT count(*) FROM items WHERE body LIKE ?1",
                [format!("%wave-{index}%")],
                |row| row.get(0),
            )
            .unwrap();
        assert!(found >= 1, "round {index} output is in the archive");
    }
    assert_eq!(world.events(EventKind::RoundCommitted).len(), rounds);
    assert!(world.events(EventKind::RoundAborted).is_empty());

    // Release the reader; the archive still cleans up on a clean host drop.
    reader.execute_batch("COMMIT").unwrap();
    drop(reader);
    drop(fresh);
    drop(world);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(!PathBuf::from(format!("{location}{suffix}")).exists(), "cleaned: {suffix}");
    }
}

fn deferred_sql_world(tag: &str) -> (World, PathBuf) {
    let db = temp_db(tag);
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    add_sql(&mut config, "latest", "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5");
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("delta".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    world.path = Some(db.clone());
    world.register(0, model_trigger("m", vec![sql_block("latest")]));
    world.deliver("m");
    world.settle();
    world.host.archive().clear_query_watermarks();
    (world, db)
}

#[test]
fn deferred_context_rebinds_when_recovery_resets_writer_tickets() {
    let (mut world, db) = deferred_sql_world("w6-rebind-watermark");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_deferred BEFORE INSERT ON checkpoints BEGIN
         SELECT RAISE(ABORT, 'injected write failure'); END;",
    ).unwrap();
    let point = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![json!({"role":"user","content":"replay"})], vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    ).unwrap();
    world.host.archive().commit(None, point).unwrap();
    let old = world.host.archive().writer_watermark().0;
    for _ in 0..2000 {
        if world.host.archive().writer_failed() { break; }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.host.archive().writer_failed());
    world.deliver("m");
    assert_eq!(world.transport.requests().len(), 1);
    // Host::deliver -> drive -> maintain_archive auto-recovers a failed writer
    // at the bounded recovery interval even while fail_deferred is still
    // installed. That fresh writer must actually fail against the installed
    // trigger before this test drops it: otherwise a direct recover_writer()
    // races the fresh writer thread and correctly returns false because the
    // writer is not failed yet. Synchronize on the genuine failed state, then
    // exercise the separate manual recovery path and its ticket reset.
    assert_eq!(world.host.archive().writer_restarts(), 1, "deliver auto-recovers the failed writer once");
    for _ in 0..2000 {
        if world.host.archive().writer_failed() { break; }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(world.host.archive().writer_failed(), "auto-recovered fresh writer must fail against fail_deferred while the trigger is still installed");
    conn.execute_batch("DROP TRIGGER fail_deferred").unwrap();
    assert!(world.host.archive_mut().recover_writer());
    assert_eq!(world.host.archive().writer_restarts(), 2, "manual direct recovery after trigger removal");
    let replacement = world.host.archive().writer_watermark().0;
    assert!(replacement > 0 && replacement < old);
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(suffix_text(&requests[1]).contains("alpha"));
    let records = world.host.archive().query_watermarks();
    let record = records.iter().find(|r| r.kind == "context" && r.succeeded()).unwrap();
    assert_eq!(record.required, replacement);
    assert!(record.reached());
}

#[test]
fn deferred_context_waits_for_its_own_watermark_not_a_later_locked_batch() {
    let (mut world, db) = deferred_sql_world("w6-fixed-watermark");
    let lock = rusqlite::Connection::open(&db).unwrap();
    let enqueue = |world: &World, text: &str| {
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let point = hyperreactor_kernel::prompt::CachePoint::committed(
            vec![json!({"role":"user","content":text})], vec![],
            hyperreactor_kernel::inference::Protocol::Functions,
        ).unwrap();
        world.host.archive().commit(None, point).unwrap();
        world.host.archive().writer_watermark().0
    };
    let required = enqueue(&world, "earlier");
    world.deliver("m");
    world.step(0);
    assert_eq!(world.transport.requests().len(), 1);
    lock.execute_batch("ROLLBACK").unwrap();
    assert!(world.host.archive().await_writes(Duration::from_secs(5)));

    // Do not step the scheduler between releasing the first batch and
    // holding the second. Only the original round's read can be ready.
    let later = enqueue(&world, "later");
    assert!(later > required);
    for _ in 0..100 {
        world.step(0);
        if world.transport.requests().len() == 2 { break; }
        std::thread::sleep(Duration::from_millis(1));
    }
    let requests = world.transport.requests();
    let records = world.host.archive().query_watermarks();
    let fresh = world.host.archive().sql_query(
        &RoundRef::host(0), "SELECT count(*) AS n FROM checkpoints", &[],
    ).unwrap();
    lock.execute_batch("ROLLBACK").unwrap();
    assert_eq!(requests.len(), 2, "later writes must not starve a deferred SQL block");
    assert!(suffix_text(&requests[1]).contains("alpha"));
    let record = records.iter().find(|r| r.kind == "context" && r.succeeded()).unwrap();
    assert_eq!(record.required, required);
    assert!(record.reached() && record.visible_tickets < later);
    assert_eq!(record.waited_us, 0);
    assert_eq!(fresh, hyperreactor_kernel::sql_source::SqlText::Failed("not yet visible".into()));
    world.settle();
}

#[test]
fn successful_queries_record_the_required_watermark_and_the_visible_version() {
    let db = temp_db("w6-r2-watermark");
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    add_sql(
        &mut config,
        "latest",
        "SELECT cp,pos,body FROM items ORDER BY cp DESC,pos DESC LIMIT 5",
    );
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![TransportEvent::TextDelta("unrelated".to_owned()), completed()],
        vec![TransportEvent::TextDelta("delta".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    world.path = Some(db.clone());
    let model_blocks = vec![
        BlockSpec { kind: BlockKind::Text, text: "look".to_owned(), ..Default::default() },
        sql_block("latest"),
    ];
    let model_handle = world.register(0, model_trigger("m", model_blocks));
    let _other = world.register(1, text_trigger("other"));

    // Hold the writer on the first commit with a slow checkpoints insert.
    let slow = rusqlite::Connection::open(&db).unwrap();
    slow.execute_batch(
        "CREATE TRIGGER slow_insert BEFORE INSERT ON checkpoints BEGIN \
         SELECT count(*) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL \
         SELECT x+1 FROM c WHERE x < 3000000) SELECT x FROM c); END;",
    )
    .unwrap();
    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 1, "the committing round sent its request");
    assert!(!world.host.archive().writes_ready(), "the writer still owes the commit");
    world.host.archive().clear_query_watermarks();

    // A SQL read while v is not visible must fail explicitly, never answer
    // from the previous snapshot.
    let blocked = world
        .host
        .archive()
        .sql_query(&RoundRef::host(0), "SELECT count(*) AS n FROM checkpoints", &[])
        .expect("not-yet-visible is an explicit SqlText");
    assert_eq!(blocked, hyperreactor_kernel::sql_source::SqlText::Failed("not yet visible".into()));
    let record = world.host.archive().query_watermarks().last().cloned().unwrap();
    assert_eq!((record.kind, record.state.as_str()), ("tool", "NotYetVisible"));
    assert!(record.required > record.visible_tickets && !record.reached(), "{record:?}");
    assert_eq!(record.pending, 1, "one commit is still owed: {record:?}");
    assert_eq!(record.covered, 0, "no barrier has recorded the pending commit as visible: {record:?}");

    // The SQL round waits; an unrelated Trigger that reads no SQL block is
    // not blocked by the pending archive write.
    world.deliver("m");
    world.deliver("other");
    let mut other_sent = false;
    for _ in 0..200 {
        world.step(0);
        if world.transport.requests().len() >= 2 {
            other_sent = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(other_sent, "the unrelated Trigger sent its request while the SQL round was deferred");
    let pending_requests = world.transport.requests();
    assert_eq!(pending_requests.len(), 2, "only the earlier alpha request and the plain trigger's request were sent");
    assert!(suffix_text(&pending_requests[1]).contains("look"), "the second request is the plain trigger's, not the deferred SQL round");
    assert!(!suffix_text(&pending_requests[1]).contains("[sql]"), "the plain trigger has no SQL block");
    assert!(world.events(EventKind::RoundAborted).is_empty(), "the deferred SQL round has not timed out");

    // Release: the deferred SQL round is retried without advancing the host
    // clock (no timeout fallback) and reads only after the watermark.
    let mut sent = false;
    for _ in 0..40_000 {
        world.step(0);
        if world.transport.requests().len() >= 3 {
            sent = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(sent, "the deferred SQL round resumed once the writer caught up");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3);
    let suffix = suffix_text(&requests[2]);
    assert!(suffix.contains("[sql] rows:") && suffix.contains("alpha"), "the SQL block saw the committed alpha: {suffix}");
    assert_eq!(world.host.archive().sql().barriers_started(), 0, "the visibility wait needed no helper thread");
    assert_eq!(world.host.archive().head(Some(model_handle)).is_some(), true);

    let records = world.host.archive().query_watermarks();
    let context: Vec<_> = records.iter().filter(|record| record.kind == "context").collect();
    let success = context
        .iter()
        .rev()
        .find(|record| record.succeeded())
        .unwrap_or_else(|| panic!("the assembled SQL block records its watermark: {records:?}"));
    assert!(success.state == "Rows" || success.state == "Empty", "{success:?}");
    assert!(success.reached(), "the successful context query observed its required watermark: {success:?}");
    assert!(success.visible_tickets >= success.required, "{success:?}");
    assert!(success.visible_version >= 2, "the visible version is the committed node id: {success:?}");
    assert_eq!(success.waited_us, 0, "the host deferred instead of blocking on the scheduler thread");
    assert!(records.iter().all(|record| !record.succeeded() || record.reached()), "{records:?}");
    let failed_reads: Vec<_> = records.iter().filter(|record| !record.succeeded()).collect();
    assert!(failed_reads.iter().any(|record| record.state == "NotYetVisible"), "{records:?}");

    drop(slow);
    drop(world);
    cleanup(&db);
}

// ---------------------------------------------------------------------------
// W6-r2: dynamic tg grant/revoke mirrored into the archive ACL
// ---------------------------------------------------------------------------

#[test]
fn tg_grant_and_revoke_mirror_archive_read_and_preserve_other_live_sources() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    // T1 produces; T2 consumes SQL; T3 and T4 are managers. The formal config
    // grants each a use-level read on T1 and gives T2 a separate root Read on
    // T4's branch; a host root grant "@read" (the manage level, which the
    // config table cannot spell) lets both managers issue tg grant/revoke.
    config.triggers = vec![
        plan_trigger(
            model_trigger("src", vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }]),
            0,
            "system",
            &[("T3", "T1", "read"), ("T4", "T1", "read")],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger("mgr", vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }]),
            2,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger("mgr2", vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }]),
            3,
            "system",
            &[("T2", "T4", "read")],
        ),
    ];
    let tg = |cmd: &str| vec![call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)), completed()];
    let scripts = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("asked-before-grant".to_owned()), completed()],
        tg("grant T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-after-grant".to_owned()), completed()],
        vec![
            call("c", "tg", r#"{"cmd":"grant T2 T1 read"}"#),
            TransportEvent::TextDelta("t4-visible".to_owned()),
            completed(),
        ],
        tg("revoke T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-after-revoke".to_owned()), completed()],
        vec![TransportEvent::TextDelta("asked-after-root".to_owned()), completed()],
        tg("revoke T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-after-refused-revoke".to_owned()), completed()],
        vec![TransportEvent::TextDelta("asked-after-withdraw".to_owned()), completed()],
    ];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("dynamic ACL config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let mgr = handles["T3"];
    let mgr2 = handles["T4"];
    let source_head = world.host.archive().head(Some(source)).expect("T1 root");
    let reader_head = world.host.archive().head(Some(reader)).expect("T2 root");
    let t4_head = world.host.archive().head(Some(mgr2)).expect("T4 root");

    // The host-issued "@read" root grant gives both managers the manage level
    // for Read on T1. T2's root Read on T4 is a separate live source; T2 has
    // no archive Read on T1 yet.
    world.host.allow_root(mgr, source, "@read").expect("manage-level root read for T3");
    world.host.allow_root(mgr2, source, "@read").expect("manage-level root read for T4");
    assert!(world.host.harness().has(mgr, source, "@read"));
    assert!(world.host.harness().has(mgr2, source, "@read"));
    assert!(world.host.archive().reaches(reader, Ring::System, t4_head, Verb::Read).unwrap(), "root grant T2 -> T4 read is mirrored in the archive");
    assert!(!world.host.archive().reaches(reader, Ring::System, source_head, Verb::Read).unwrap());

    // 1. Before any grant T2's SQL block is not authorized to see T1's rows.
    // T2 can still read its own branch and T4's branch, so the scoped query
    // runs but the ACL filters T1's nodes away: Empty, never Rows and never
    // alpha.
    world.deliver("src");
    world.settle();
    world.deliver("reader");
    world.settle();
    let before = suffix_text(world.transport.requests().last().unwrap());
    assert!(before.contains("[sql] empty"), "pre-grant SQL block sees no T1 rows: {before}");
    assert!(!before.contains("[sql] rows:") && !before.contains("alpha"), "pre-grant SQL block leaks no rows: {before}");

    // 2. A real model-issued tg grant (not allow_root) gives T2 a second
    // authorization source and mirrors it into the archive ACL.
    world.deliver("mgr");
    world.settle();
    assert!(
        world.host.harness().has(reader, source, "read"),
        "the Harness recorded the dynamic read grant; refusals={:?}",
        world.refusals()
    );
    assert!(world.host.archive().reaches(reader, Ring::System, source_head, Verb::Read).unwrap(), "the archive ACL mirrors the dynamic grant");
    world.deliver("reader");
    world.settle();
    let after = suffix_text(world.transport.requests().last().unwrap());
    assert!(after.contains("[sql] rows:") && after.contains("alpha"), "the granted reader sees the context rows: {after}");

    // 3. The Harness permission store refuses an identical live grant from a
    // second operator, so T4's attempt is refused and T3 remains the only
    // dynamic source. T4's own round still commits t4-visible on its branch.
    let refusals_before_duplicate = world.refusals().len();
    world.deliver("mgr2");
    world.settle();
    let duplicate_refusals: Vec<_> = world.refusals().into_iter().skip(refusals_before_duplicate).collect();
    assert!(
        !duplicate_refusals.is_empty(),
        "the duplicate dynamic grant is refused by the permission store: {duplicate_refusals:?}"
    );
    assert!(world.host.harness().has(reader, source, "read"), "T3's live grant is still the source of record");

    // 4. T3's real tg revoke removes the only dynamic source. The next SQL
    // read, context injection and direct SQL tool query show no T1 rows;
    // unrelated sources (T2's own branch Read+Edit, T2's root Read on T4) are
    // preserved.
    world.deliver("mgr");
    world.settle();
    assert!(!world.host.harness().has(reader, source, "read"), "no live Harness read on T1 remains");
    let archive = world.host.archive();
    assert!(!archive.reaches(reader, Ring::System, source_head, Verb::Read).unwrap(), "the archive Read row on T1 is released with its source");
    assert!(archive.reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(), "T2's own-branch bootstrap Read is untouched");
    assert!(archive.reaches(reader, Ring::System, reader_head, Verb::Edit).unwrap(), "T2's own-branch bootstrap Edit is untouched");
    assert!(archive.reaches(reader, Ring::System, t4_head, Verb::Read).unwrap(), "T2's independent root Read on T4 is untouched");
    let direct_t1 = archive.sql_query(
        &RoundRef::trigger(reader, Ring::System, source_head),
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1')",
        &[],
    );
    assert!(matches!(direct_t1, Ok(hyperreactor_kernel::sql_source::SqlText::Empty)), "the next SQL tool read returns no T1 rows: {direct_t1:?}");
    let direct_t4 = archive
        .sql_query(
            &RoundRef::trigger(reader, Ring::System, t4_head),
            "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T4') AND json_extract(body,'$.role')='assistant'",
            &[],
        )
        .expect("the independent root Read on T4 still authorizes its rows");
    match direct_t4 {
        hyperreactor_kernel::sql_source::SqlText::Rows { text, .. } => {
            assert!(text.contains("t4-visible"), "the unrelated T4 branch is still readable: {text}")
        }
        other => panic!("expected T4 rows, got {other:?}"),
    }
    world.deliver("reader");
    world.settle();
    let after_revoke = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_revoke.contains("[sql] empty") || after_revoke.contains("[sql] failed: not authorized"), "the next context injection shows no T1 view: {after_revoke}");
    assert!(!after_revoke.contains("[sql] rows:") && !after_revoke.contains("alpha"), "the revoked reader gets no old rows: {after_revoke}");

    // 5. A host root grant on T1 is an independent source a tg operator cannot
    // revoke; it restores T1 access and survives T3's refused revoke.
    world.host.allow_root(reader, source, "read").unwrap();
    world.deliver("reader");
    world.settle();
    let with_root = suffix_text(world.transport.requests().last().unwrap());
    assert!(with_root.contains("[sql] rows:") && with_root.contains("alpha"), "a host root Read restores access: {with_root}");
    let refusals_before_root_revoke = world.refusals().len();
    world.deliver("mgr");
    world.settle();
    assert!(world.host.harness().has(reader, source, "read"), "a Trigger cannot revoke the host-issued root read");
    assert!(world.host.archive().reaches(reader, Ring::System, source_head, Verb::Read).unwrap(), "the root-granted archive Read survives the refused tg revoke");
    let root_refusals: Vec<_> = world.refusals().into_iter().skip(refusals_before_root_revoke).collect();
    assert!(!root_refusals.is_empty(), "the tg revoke of a host root grant is reported as refused");
    world.deliver("reader");
    world.settle();
    let after_refused = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_refused.contains("[sql] rows:") && after_refused.contains("alpha"), "T2 still reads through the root grant: {after_refused}");

    // 6. The trusted host withdrawal still closes the root source and the T1
    // read while T2's T4 Read and own branch remain intact.
    world.host.withdraw_root(reader, source, "read");
    assert!(!world.host.archive().reaches(reader, Ring::System, source_head, Verb::Read).unwrap());
    assert!(world.host.archive().reaches(reader, Ring::System, t4_head, Verb::Read).unwrap(), "withdrawing the T1 root Read preserves the T4 source");
    world.deliver("reader");
    world.settle();
    let after_withdraw = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_withdraw.contains("[sql] empty") || after_withdraw.contains("[sql] failed: not authorized"), "withdraw_root still closes the read: {after_withdraw}");
    assert!(!after_withdraw.contains("[sql] rows:") && !after_withdraw.contains("alpha"), "{after_withdraw}");
}

#[test]
fn a_tg_revoke_stops_change_signals_and_a_regrant_resumes_from_the_new_view() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    config.triggers = vec![
        plan_trigger(
            model_trigger("src", vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }]),
            0,
            "system",
            &[("T3", "T1", "read")],
        ),
        plan_trigger(
            signal_trigger(
                "sql-change",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                    program_block("signal"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger("mgr", vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }]),
            2,
            "system",
            &[],
        ),
    ];
    let tg = |cmd: &str| vec![call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)), completed()];
    let scripts = vec![
        source_events_text(&["A"]).remove(0),
        tg("grant T2 T1 read"),
        source_events_text(&["B"]).remove(0),
        tg("revoke T2 T1 read"),
        source_events_text(&["C"]).remove(0),
        tg("grant T2 T1 read"),
        source_events_text(&["D"]).remove(0),
    ];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("signal ACL config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let consumer = handles["T2"];
    let mgr = handles["T3"];
    // The manage level for Read lets T3's real tg commands issue/revoke the
    // use-level grant T2 will hold.
    world.host.allow_root(mgr, source, "@read").expect("manage-level root read for T3");
    let head = world.host.archive().head(Some(source)).unwrap();

    // Baseline A with the consumer unauthorized: its restricted (own-branch)
    // view is the baseline, so no consumer request is sent yet.
    world.deliver("src");
    world.settle();
    assert_eq!(world.transport.requests().len(), 1, "baseline A sends no consumer signal");

    // T3's real tg grant makes T2 authorized. The first authorized poll sees
    // Rows(A), which is new relative to the unauthorized baseline, so the
    // newly granted subscriber receives A once.
    world.deliver("mgr");
    world.settle();
    assert!(world.host.archive().reaches(consumer, Ring::System, head, Verb::Read).unwrap());
    let after_grant = world.transport.requests().len();
    assert_eq!(after_grant, 3, "grant request + first authorized consumer signal for A: {:?}", world.refusals());
    let granted_requests = world.transport.requests();
    let granted_payloads = signal_payloads(granted_requests.last().unwrap());
    assert_eq!(granted_payloads.len(), 1, "the newly granted consumer gets A once: {granted_payloads:?}; request={}", plain_text(granted_requests.last().unwrap()));
    assert!(granted_payloads[0]["text"].as_str().unwrap().contains("A"));

    // B changes: exactly one authorized consumer round, carrying B and the
    // read-authorization epoch the payload was emitted under.
    world.deliver("src");
    world.settle();
    assert_eq!(world.transport.requests().len(), 5, "the B source request, the earlier three, and one consumer signal");
    let requests = world.transport.requests();
    let consumer_b = requests.last().unwrap();
    let payloads_b = signal_payloads(consumer_b);
    assert_eq!(payloads_b.len(), 1, "one SQL signal payload for B: {payloads_b:?}");
    assert!(payloads_b[0]["text"].as_str().unwrap().contains("B") && !payloads_b[0]["text"].as_str().unwrap().contains("A"), "{}", payloads_b[0]);
    let epoch_b = payloads_b[0]["acl_epoch"].as_u64().expect("the payload records its read-authorization epoch");
    assert!(payloads_b[0]["source"] == "sql:source_latest");

    // T3 revokes T2's read via a real tg command. The next change C must not
    // be signalled and no consumer request may carry C.
    world.deliver("mgr");
    world.settle();
    assert!(!world.host.archive().reaches(consumer, Ring::System, head, Verb::Read).unwrap(), "tg revoke removed the archive Read");
    let after_revoke = world.transport.requests().len();
    world.deliver("src");
    world.settle();
    assert_eq!(world.transport.requests().len(), after_revoke + 1, "only the source round for C is sent; the revoked consumer is not signalled");
    let after_c = world.transport.requests();
    let c_request = after_c.last().unwrap();
    assert!(signal_payloads(c_request).is_empty(), "C never reaches the revoked consumer");

    // Re-granting resumes delivery from the new view: the first authorized
    // poll after the revocation baseline sees C (the value that was withheld
    // while revoked) and reports it once, as a change with the new epoch. It
    // never replays the pre-revocation B. D is then the next real change.
    world.deliver("mgr");
    world.settle();
    assert!(world.host.archive().reaches(consumer, Ring::System, head, Verb::Read).unwrap());
    assert_eq!(world.transport.requests().len(), after_revoke + 3, "the re-grant round plus one signal for the newly authorized view");
    let regrant_requests = world.transport.requests();
    let c_after_regrant = regrant_requests.last().unwrap();
    let payloads_c = signal_payloads(c_after_regrant);
    assert_eq!(payloads_c.len(), 1, "one SQL signal payload for the new C view: {payloads_c:?}");
    let text_c = payloads_c[0]["text"].as_str().unwrap();
    assert!(text_c.contains("C") && !text_c.contains("A") && !text_c.contains("B"), "the resumed view is C only: {text_c}");
    let epoch_c = payloads_c[0]["acl_epoch"].as_u64().expect("epoch present after re-grant");
    assert!(epoch_c > epoch_b, "the revocation advanced the read-authorization epoch: {epoch_b} -> {epoch_c}");
    world.deliver("src");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), after_revoke + 5, "source D and its consumer signal follow");
    let consumer_d = requests.last().unwrap();
    let payloads_d = signal_payloads(consumer_d);
    assert_eq!(payloads_d.len(), 1, "one SQL signal payload for D: {payloads_d:?}");
    let text_d = payloads_d[0]["text"].as_str().unwrap();
    assert!(text_d.contains("D") && !text_d.contains("B") && !text_d.contains("C"), "{text_d}");
    let epoch_d = payloads_d[0]["acl_epoch"].as_u64().expect("epoch present for D");
    assert!(epoch_d >= epoch_c, "no authorization was lost between C and D: {epoch_c} -> {epoch_d}");
    assert!(epoch_d > epoch_b, "the revocation advanced the read-authorization epoch: {epoch_b} -> {epoch_d}");
    let suffix_d = suffix_text(consumer_d);
    assert!(suffix_d.contains("[sql] rows:") && suffix_d.contains("D"), "the reauthorized consumer's block reads D: {suffix_d}");
    assert!(world.refusals().is_empty(), "the tg grant/revoke commands were not refused: {:?}", world.refusals());
    // T1's branch Read was released for T2 only; T2's own branch is intact.
    let consumer_head = world.host.archive().head(Some(consumer)).unwrap();
    assert!(world.host.archive().reaches(consumer, Ring::System, consumer_head, Verb::Read).unwrap());
}

// ---------------------------------------------------------------------------
// W6-r2: writer-completion wake-up of a completely idle formal host
// ---------------------------------------------------------------------------

/// Shared observation of the real-clock idle loop fixture. The correctness
/// test asserts only deterministic/structural facts: each round enters a
/// signal-awaiting idle StopHandle::wait, and that wait is ended by a writer
/// completion (generation changed and the writer's done-ticket watermark
/// advanced). Wall-clock latencies are recorded only by the opt-in ignored
/// probe below, never as a pass/fail threshold in the mandatory suite.
#[derive(Clone)]
struct WakeTelemetry {
    /// Host-loop `Instant` when each RoundCommitted for T1 was observed.
    commits: Vec<Instant>,
    /// Transport arrival `Instant` and request text of each SQL change-signal
    /// consumer request.
    consumer_requests: Vec<(Instant, String)>,
    /// Whether the host had no live round at the last observation.
    idle: bool,
    /// Whether every archive write was visible at the last observation.
    writer_caught_up: bool,
    /// True from just before StopHandle::wait on a signal-awaiting idle wait
    /// until that wait returns.
    in_signal_idle_wait: bool,
    /// Number of signal-awaiting idle waits entered (host idle, no near
    /// deadline, a T1 commit not yet turned into a consumer signal).
    signal_idle_waits: usize,
    /// Those waits that returned with the StopHandle generation changed AND
    /// the writer's done-ticket watermark advanced: a real writer completion
    /// notifier wake (not a timer or an external wake).
    writer_wakes_observed: usize,
    /// Diagnostic wait durations only; no wall-clock threshold is asserted.
    max_idle_wait_ms: f64,
}

impl WakeTelemetry {
    fn new() -> Self {
        Self {
            commits: Vec::new(),
            consumer_requests: Vec::new(),
            idle: false,
            writer_caught_up: false,
            in_signal_idle_wait: false,
            signal_idle_waits: 0,
            writer_wakes_observed: 0,
            max_idle_wait_ms: 0.0,
        }
    }
}

/// Transport for the idle-host fixture: T1 rounds take scripted deltas; a
/// request carrying the SQL-change payload is recorded with its arrival time
/// and answered with an empty completion (it is the consumer round).
#[derive(Clone)]
struct WakeTransport {
    scripts: Arc<Mutex<VecDeque<Vec<TransportEvent>>>>,
    telemetry: Arc<Mutex<WakeTelemetry>>,
}

impl ModelTransport for WakeTransport {
    fn stream_into(&self, request: ModelRequest, cancel: CancelToken, sink: EventSink) {
        let text = plain_text(&request);
        let consumer = text.contains("\"source\":\"sql:source_latest\"") && text.contains("\"emission\"");
        let events = if consumer {
            let at = Instant::now();
            self.telemetry.lock().unwrap().consumer_requests.push((at, text));
            vec![TransportEvent::Completed { usage: None }]
        } else {
            self.scripts.lock().unwrap().pop_front().unwrap_or_else(|| {
                vec![TransportEvent::Failed { error: "idle wake script queue is empty".to_owned() }]
            })
        };
        // The last EventSink drop wakes the same StopHandle as the writer.
        // Finish this fixture's one- or two-event script before returning to
        // the loop so a delayed transport close cannot end a writer wait.
        for event in events {
            if !sink.send(event) {
                break;
            }
        }
        drop(sink);
        cancel.acknowledge();
    }
}

enum WakeCommand {
    Deliver(&'static str),
    Stop,
}

/// Run the real-clock formal-Host idle-loop fixture for `rounds` rounds and
/// return what the loop observed.
///
/// Determinism: before each round the driver thread takes the SQLite WAL write
/// lock on the host's own archive file, so the writer CANNOT finish the T1
/// commit until the driver has observed that the host loop is provably inside
/// its signal-awaiting StopHandle::wait. The driver then releases the lock and
/// waits (10 s deadline) for the consumer request. Only the writer completion
/// notifier (the T1 commit) can end that wait promptly: both Triggers have
/// only a far-future expiry (~11.5 days) and no near timer. Every round is
/// therefore forced through the idle-wait -> writer wake path exactly once;
/// the mandatory test asserts those exact counts instead of sampling after the
/// fact or imposing a wall-clock latency threshold.
fn run_idle_wake_fixture(rounds: usize) -> WakeTelemetry {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    // Only a far-future expiry bounds each Trigger (formal config requires
    // one bound); there is no near timer. After the producer commits, the
    // next wake is the expiry ~11 days away, so only a writer completion
    // notification (or an external wake) can produce the signal promptly.
    let far_expiry = 1_000_000_000_000u64;
    let mut producer = model_trigger("src", vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }]);
    producer.limits.expires_at_us = Some(far_expiry);
    producer.limits.max_fires = None;
    let mut consumer = signal_trigger(
        "sql-change",
        vec![
            BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
            sql_block("source_latest"),
            program_block("signal"),
        ],
    );
    consumer.limits.expires_at_us = Some(far_expiry);
    consumer.limits.max_fires = None;
    config.triggers = vec![
        plan_trigger(producer, 0, "system", &[("T2", "T1", "read")]),
        plan_trigger(consumer, 1, "system", &[]),
    ];
    let mut config = checkable(config);
    config.tools.enabled = false;
    config.security.policy = open_policy();
    let (config, resolved) = HostConfig::check(&serde_json::to_string(&config).unwrap(), NOW)
        .unwrap_or_else(|errors| panic!("idle wake config is invalid: {errors:?}"));
    let telemetry = Arc::new(Mutex::new(WakeTelemetry::new()));
    let scripts: VecDeque<Vec<TransportEvent>> = (0..rounds)
        .map(|index| vec![TransportEvent::TextDelta(format!("value-{index}")), completed()])
        .collect();
    let transport = WakeTransport { scripts: Arc::new(Mutex::new(scripts)), telemetry: telemetry.clone() };
    let clock = Arc::new(hyperreactor_kernel::host::MonotonicClock::new());
    let mut host = Host::new(
        config,
        HostDeps {
            device: Arc::new(RecordingDevice::default()),
            output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
            model: Some(Arc::new(transport)),
            bus: Default::default(),
            programs: ProgramRegistry::new(),
            runners: Vec::new(),
            clock: clock.clone(),
        },
    );
    let mut handles: HashMap<String, Handle> = HashMap::new();
    for trigger in &resolved.triggers {
        let handle = host
            .register(trigger.slot, trigger.ring, trigger.rights, trigger.config.clone(), clock.now_us())
            .expect("idle fixture trigger registers");
        handles.insert(trigger.id.clone(), handle);
    }
    for trigger in &resolved.triggers {
        for grant in &trigger.grants {
            host.allow_root(handles[&grant.holder], handles[&grant.target], &grant.op).unwrap();
        }
    }
    let source = handles["T1"];
    let location = host.archive().location().expect("the idle fixture archive is on disk").to_owned();

    let (tx, rx) = std::sync::mpsc::channel::<WakeCommand>();
    let stop = host.stop_handle();
    let driver_telemetry = telemetry.clone();
    let driver_stop = stop.clone();
    // The driver only sends commands, holds the SQLite write lock and reads
    // shared telemetry; the test thread owns the Host because Host is
    // deliberately not Send (some program runners are not safe to move).
    let driver = std::thread::spawn(move || -> Result<(), String> {
        let wait_until = |pred: &dyn Fn(&WakeTelemetry) -> bool, timeout: Duration| -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                if pred(&driver_telemetry.lock().unwrap()) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let lock = rusqlite::Connection::open(&location)
            .map_err(|error| format!("open the fixture's write-lock connection: {error}"))?;
        for index in 0..rounds {
            if !wait_until(
                &|t| t.idle && t.writer_caught_up && t.commits.len() == index && t.consumer_requests.len() == index,
                Duration::from_secs(10),
            ) {
                return Err(format!("cycle {index}: host did not settle before the next round"));
            }
            lock.execute_batch("BEGIN IMMEDIATE")
                .map_err(|error| format!("cycle {index}: BEGIN IMMEDIATE: {error}"))?;
            let armed_before = driver_telemetry.lock().unwrap().signal_idle_waits;
            let armed = (|| -> Result<(), String> {
                tx.send(WakeCommand::Deliver("src"))
                    .map_err(|_| "loop ended before deliver".to_owned())?;
                // Wake the loop so it notices the command (the command channel
                // itself has no notifier).
                driver_stop.wake();
                if !wait_until(
                    &|t| {
                        t.signal_idle_waits > armed_before
                            && t.in_signal_idle_wait
                            && t.commits.len() == index + 1
                            && t.consumer_requests.len() == index
                    },
                    Duration::from_secs(10),
                ) {
                    return Err(format!(
                        "cycle {index}: the loop never reached the signal idle wait while the writer was blocked"
                    ));
                }
                Ok(())
            })();
            if let Err(error) = armed {
                let _ = lock.execute_batch("ROLLBACK");
                return Err(error);
            }
            // Release the write lock. The T1 commit can now finish; only the
            // writer completion notifier (the T1 commit) can end the loop's
            // idle wait promptly (the other deadline is the ~11.5 day expiry).
            lock.execute_batch("COMMIT")
                .map_err(|error| format!("cycle {index}: COMMIT: {error}"))?;
            if !wait_until(&|t| t.consumer_requests.len() == index + 1, Duration::from_secs(10)) {
                return Err(format!("cycle {index}: writer completion did not wake the idle host into the SQL change signal"));
            }
            if !wait_until(&|t| t.writer_wakes_observed >= index + 1, Duration::from_secs(10)) {
                return Err(format!("cycle {index}: the signal arrived without a writer-notifier wake being observed"));
            }
        }
        if !wait_until(
            &|t| t.idle && t.writer_caught_up && t.commits.len() == rounds && t.consumer_requests.len() == rounds,
            Duration::from_secs(10),
        ) {
            return Err("fixture did not settle after the last round".to_owned());
        }
        let _ = tx.send(WakeCommand::Stop);
        driver_stop.wake();
        Ok(())
    });

    // The loop mirrors hr-host run_loop: step with the real clock, then sleep
    // on the host StopHandle for next_wake_us() (here the far-future expiry).
    let loop_telemetry = telemetry.clone();
    let loop_clock = clock.clone();
    let stop_handle = host.stop_handle();
    let mut cursor = 0u64;
    loop {
        let seen = stop_handle.generation();
        let now = loop_clock.now_us();
        while let Ok(command) = rx.try_recv() {
            match command {
                WakeCommand::Deliver(channel) => {
                    host.deliver(Event::ExternalChannel { channel: channel.to_owned() }, now);
                }
                WakeCommand::Stop => stop_handle.stop(),
            }
        }
        if stop_handle.is_stopped() {
            break;
        }
        host.step(now);
        for event in host.bus().snapshot(cursor) {
            cursor = event.seq;
            if event.kind == EventKind::RoundCommitted && event.trigger == Some(source) {
                loop_telemetry.lock().unwrap().commits.push(Instant::now());
            }
        }
        let next = host.next_wake_us();
        let no_near_deadline = next.is_none_or(|at| at.saturating_sub(now) > 60_000_000);
        let idle = host.rounds().is_empty() && host.llm_rounds().is_empty();
        let writer_caught_up = host.archive().writes_ready();
        let signal_wait = {
            let mut t = loop_telemetry.lock().unwrap();
            t.idle = idle;
            t.writer_caught_up = writer_caught_up;
            idle && no_near_deadline && t.commits.len() > t.consumer_requests.len()
        };
        if stop_handle.is_stopped() {
            break;
        }
        if stop_handle.generation() != seen {
            continue;
        }
        let timeout = next
            .map(|at| Duration::from_micros(at.saturating_sub(now)))
            .or(Some(Duration::from_secs(3)));
        let writer_done_before = host.archive().writer_watermark().1;
        if signal_wait {
            let mut t = loop_telemetry.lock().unwrap();
            t.signal_idle_waits += 1;
            t.in_signal_idle_wait = true;
        }
        let wait_started = Instant::now();
        stop_handle.wait(timeout, seen);
        if signal_wait {
            let writer_done_after = host.archive().writer_watermark().1;
            let mut t = loop_telemetry.lock().unwrap();
            t.in_signal_idle_wait = false;
            let waited_ms = wait_started.elapsed().as_secs_f64() * 1000.0;
            if waited_ms > t.max_idle_wait_ms {
                t.max_idle_wait_ms = waited_ms;
            }
            // Either the notifier woke the wait, or the wake landed between
            // computing `seen` and entering the wait (which returns
            // immediately with a changed generation): in both cases the
            // generation changed and the writer's done tickets advanced while
            // the loop was in this signal-awaiting idle wait.
            if stop_handle.generation() != seen && writer_done_after > writer_done_before {
                t.writer_wakes_observed += 1;
            }
        }
    }
    driver.join().expect("driver thread joins").expect("idle wake driver");
    let snapshot = {
        let t = telemetry.lock().unwrap();
        t.clone()
    };
    snapshot
}

#[test]
fn an_idle_formal_host_is_woken_by_the_writer_to_emit_sql_change_signals() {
    let rounds = 16usize;
    let t = run_idle_wake_fixture(rounds);
    assert_eq!(t.commits.len(), rounds, "one T1 RoundCommitted per round was observed");
    assert_eq!(t.consumer_requests.len(), rounds, "one SQL change-signal consumer request per round");
    for (index, (_, text)) in t.consumer_requests.iter().enumerate() {
        assert!(text.contains("[sql] rows:"), "cycle {index}: the signalled round carried fresh SQL rows");
        assert!(text.contains(&format!("value-{index}")), "cycle {index}: the consumer sees the committed value");
    }
    // Deterministic observability: the driver held the SQLite write lock until
    // the loop was inside its signal-awaiting idle wait, so every round had to
    // pass through the wait once, and every such wait ended with a changed
    // StopHandle generation plus an advanced writer done-ticket watermark.
    assert_eq!(
        t.signal_idle_waits, rounds,
        "each round entered the signal-awaiting idle wait exactly once (writer blocked until then)"
    );
    assert_eq!(
        t.writer_wakes_observed, rounds,
        "each of the {rounds} signal-awaiting idle waits was ended by a writer completion notifier: generation changed and the writer's done-ticket watermark advanced"
    );
    assert!(!t.in_signal_idle_wait, "the loop is not left inside a wait flag");
    println!(
        "W6_R2_IDLE_WAKE_DETERMINISTIC rounds={rounds} signal_idle_waits={} writer_wakes_observed={} max_idle_wait_ms={:.3}",
        t.signal_idle_waits, t.writer_wakes_observed, t.max_idle_wait_ms
    );
}

/// Opt-in real-time probe (not part of the mandatory correctness gate). The
/// mandatory test above proves the wake path structurally; this ignored test
/// records commit-observed -> signal-arrival latencies in this fixture (the
/// driver's 1 ms polling to notice `in_signal_idle_wait` and then release the
/// write lock is part of the measured interval). Run with
/// `cargo test --offline --all-features --test w6_context idle_writer_wake_latency_opt_in -- --ignored --nocapture`.
#[test]
#[ignore = "opt-in wall-clock latency probe; correctness is gated by the deterministic writer_wakes_observed assertions"]
fn idle_writer_wake_latency_opt_in() {
    let rounds = 16usize;
    let t = run_idle_wake_fixture(rounds);
    assert_eq!(t.commits.len(), rounds);
    assert_eq!(t.consumer_requests.len(), rounds);
    assert_eq!(t.signal_idle_waits, rounds);
    assert_eq!(t.writer_wakes_observed, rounds);
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let latencies: Vec<f64> = (0..rounds)
        .map(|index| ms(t.consumer_requests[index].0.saturating_duration_since(t.commits[index])))
        .collect();
    let mut ordered = latencies.clone();
    ordered.sort_by(|a, b| a.partial_cmp(b).unwrap());
    for (index, latency) in latencies.iter().enumerate() {
        println!("W6_R2_IDLE_WAKE_OPTIN round={index} commit_to_signal_ms={latency:.3}");
    }
    println!(
        "W6_R2_IDLE_WAKE_OPTIN_SUMMARY rounds={rounds} min_ms={:.3} p50_ms={:.3} p99_ms={:.3} max_ms={:.3} signal_idle_waits={} writer_wakes_observed={} max_idle_wait_ms={:.3} (wall clock, single non-controlled run; includes driver 1 ms lock-release polling; no pass/fail threshold)",
        ordered[0],
        ordered[ordered.len() / 2],
        ordered[(ordered.len() * 99) / 100],
        ordered.last().copied().unwrap_or(0.0),
        t.signal_idle_waits,
        t.writer_wakes_observed,
        t.max_idle_wait_ms
    );
}

// ---------------------------------------------------------------------------
// W6.7 P1: budget-triggered compaction -> authorized new node(s), same round
// ---------------------------------------------------------------------------

#[test]
fn a_budget_triggered_compaction_plan_runs_after_authorization_into_new_nodes_without_an_extra_model_call() {
    use hyperreactor_kernel::budget::ModelLimits;
    let far_expiry = 1_000_000_000_000u64;
    let mut config = HostConfig::default();
    // A deliberately small window: the first two rounds fit, the third request
    // over committed history does not, and only compaction of history can fit.
    config.budget.model = Some(ModelLimits {
        name: "tiny-compaction".to_owned(),
        context: 220,
        max_output: 24,
        default_output: 24,
        ..Default::default()
    });
    let mut trigger = model_trigger(
        "m",
        vec![BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() }],
    );
    trigger.input.tools.core = false;
    trigger.input.tools.tail = vec!["sql".to_owned()];
    trigger.limits.max_fires = Some(100);
    trigger.limits.expires_at_us = Some(far_expiry);
    config.triggers = vec![plan_trigger(trigger, 0, "system", &[])];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("compaction config is invalid: {errors:?}"));
    let scripts = vec![
        // Round 1: a real sql tool call and its result (an indivisible pair)
        // plus a little assistant text.
        vec![
            call("s1", "sql", r#"{"query":"SELECT 1 AS value"}"#),
            TransportEvent::TextDelta("first".to_owned()),
            completed(),
        ],
        // Round 2: fits with the small history and commits a big assistant item.
        vec![TransportEvent::TextDelta("B".repeat(900)), completed()],
        // Round 3 (the budget-triggered one): its request is only sent after
        // authorized compaction, using this scripted reply.
        vec![TransportEvent::TextDelta("compacted-ok".to_owned()), completed()],
        // Round 4 reads the compacted prefix.
        vec![TransportEvent::TextDelta("after".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let handle = handles["T1"];

    // Round 1 fits and commits the tool pair.
    world.deliver("m");
    world.settle();
    assert_eq!(world.transport.requests().len(), 1, "round 1 was sent: aborted={:?}", world.events(EventKind::RoundAborted));
    // Round 2 fits and commits the big item.
    world.deliver("m");
    world.settle();
    assert_eq!(world.transport.requests().len(), 2, "round 2 was sent: aborted={:?}", world.events(EventKind::RoundAborted));
    assert!(world.events(EventKind::RoundAborted).is_empty());
    let old_head = world.host.archive().head(Some(handle)).expect("round 2 committed a visible node");
    let old_items: Vec<Value> = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        archive.load(old_head).unwrap().items().cloned().collect()
    };
    let count_pair = |items: &[Value]| -> (usize, usize) {
        let calls = items.iter().filter(|item| item["type"] == "function_call" && item["call_id"] == "s1").count();
        let results = items.iter().filter(|item| item["type"] == "function_call_output" && item["call_id"] == "s1").count();
        (calls, results)
    };
    let (old_calls, old_results) = count_pair(&old_items);
    assert_eq!((old_calls, old_results), (1, 1), "the pre-compaction history really carries a tool call/result pair: {old_items:?}");
    assert!(world.host.compaction_plan(handle).is_none(), "no budget-triggered plan before the over-budget request");

    // Round 3 without authorization: the plan is reported, no over-budget
    // request is sent, and the round fails with an explicit OverBudget reason.
    world.deliver("m");
    world.settle();
    assert_eq!(world.transport.requests().len(), 2, "no over-budget request was sent without authorization");
    let aborted = world.events(EventKind::RoundAborted);
    let last_reason = aborted.last().and_then(|event| event.data["reason"].as_str().map(str::to_owned)).unwrap_or_default();
    assert!(
        last_reason.contains("OverBudget") && last_reason.contains("authorization"),
        "the refused compaction reports OverBudget and the missing authorization: {last_reason}"
    );
    let plan = world.host.compaction_plan(handle).cloned().expect("the fitting plan was recorded for the Trigger");
    assert!(plan.fits(), "the reported plan fits the window: {plan:?}");
    assert!(!plan.steps.is_empty());
    assert!(plan.before_tokens > plan.limit, "the plan was triggered by an over-budget estimate: {} > {}", plan.before_tokens, plan.limit);
    assert!(plan.after_tokens <= plan.limit, "the plan brings the request inside the window: {} <= {}", plan.after_tokens, plan.limit);
    assert!(plan.steps.iter().any(|step| step.authorization.required), "the steps require the history-edit authorization: {plan:?}");
    let planned_events: Vec<_> = world
        .host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("compaction.planned".to_owned()))
        .collect();
    assert_eq!(planned_events.len(), 1, "exactly one compaction plan was reported on the bus");
    assert_eq!(planned_events[0].data["steps"], plan.steps.len());
    assert_eq!(planned_events[0].data["trigger"], "T1");
    assert!(world.events(EventKind::RoundCommitted).len() == 2, "the unauthorized attempt committed nothing");
    assert_eq!(world.host.archive().head(Some(handle)), Some(old_head), "the unauthorized attempt changed no mapped head");

    // Authorization: the next budget-triggered round executes the plan steps
    // as immutable archive edit nodes and assembles that same round again.
    world.host.authorize_compaction(handle);
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3, "exactly ONE request was sent for the authorized round (no extra model call): aborted={:?}", world.events(EventKind::RoundAborted));
    let new_head = world.host.archive().head(Some(handle)).expect("a new node is mapped after compaction");
    assert_ne!(new_head, old_head, "compaction published new immutable node(s)");
    let archive = world.host.harness_mut().archive_mut().unwrap();
    let new_items: Vec<Value> = archive.load(new_head).unwrap().items().cloned().collect();
    let (new_calls, new_results) = count_pair(&new_items);
    assert_eq!(new_calls, new_results, "authorized compaction never splits a tool call from its result: {new_calls} vs {new_results}");
    assert!(new_calls <= 1 && new_results <= 1, "a pair is kept whole or removed whole");
    assert!(new_items.len() < old_items.len(), "history was actually shortened: {} -> {}", old_items.len(), new_items.len());
    let old_again: Vec<Value> = archive.load(old_head).unwrap().items().cloned().collect();
    assert_eq!(old_again, old_items, "the old node stays immutable and loadable");
    // The final head is this round's ordinary commit; its lineage passes
    // through the edit node(s) the authorized plan published over old_head.
    let chain = archive.chain(new_head).unwrap();
    let edit_nodes: Vec<i64> = chain
        .iter()
        .copied()
        .filter(|node| archive.node(*node).unwrap().is_some_and(|info| info.edited_from.is_some() || info.edited_into.is_some()))
        .collect();
    assert!(!edit_nodes.is_empty(), "the compacted lineage carries edit publication(s): chain={chain:?}");
    assert!(
        edit_nodes.iter().any(|node| archive.node(*node).unwrap().unwrap().edited_from == Some(old_head)),
        "the first compacting edit was derived from the old head {old_head}: edit nodes={edit_nodes:?}"
    );
    assert_eq!(archive.node(new_head).unwrap().unwrap().parent, edit_nodes.last().copied(), "the round's commit sits on the compacted edit node");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1, "only the unauthorized attempt was aborted");
    assert!(world.events(EventKind::RoundAborted).iter().all(|event| event.data["reason"].as_str().is_some_and(|reason| reason.contains("authorization"))), "the single abort is the unauthorized plan, not compaction execution");

    // The next round runs from the compacted prefix: it carries the compacted
    // round's output and no longer the removed large item.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 4, "round 4 was sent");
    let round4 = plain_text(&requests[3]);
    assert!(round4.contains("compacted-ok"), "the next round reads the new prefix: {round4}");
    assert!(!round4.contains(&"B".repeat(100)), "the compacted-away big item is gone from the next request");
    assert!(
        world.host.archive().reaches(handle, Ring::System, new_head, Verb::Edit).unwrap(),
        "the Trigger still holds its own-branch Edit grant after the edit branch moved"
    );
}

// ---------------------------------------------------------------------------
// W6-r2b: silent Harness cascade -> full archive Read reconciliation
// ---------------------------------------------------------------------------

/// P0 regression (review W6-r5 A): withdrawing the managing root read
/// `@read` from T3 cascades inside the Harness and removes T2's derived use
/// read without a GrantChanged event. The archive Read ledger must be
/// reconciled at once: the next SQL tool read and the next context injection
/// see no old T1 rows, and only re-authorizing the upstream manager restores
/// the delegated access.
#[test]
fn withdrawing_the_managing_root_read_cascades_to_the_delegated_archive_read_and_context() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    config.triggers = vec![
        plan_trigger(
            model_trigger("src", vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }]),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger("mgr", vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }]),
            2,
            "system",
            &[],
        ),
    ];
    let tg = |cmd: &str| vec![call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)), completed()];
    let scripts = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("asked-before".to_owned()), completed()],
        tg("grant T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-after-grant".to_owned()), completed()],
        vec![TransportEvent::TextDelta("asked-after-withdraw".to_owned()), completed()],
        tg("grant T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-after-regrant".to_owned()), completed()],
    ];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("cascade config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let mgr = handles["T3"];
    // T3 holds the managing root read on T1 and mirrors it into archive Read.
    world.host.allow_root(mgr, source, "@read").expect("manage-level root read for T3");
    let head = world.host.archive().head(Some(source)).unwrap();

    world.deliver("src");
    world.settle();
    world.deliver("reader");
    world.settle();
    let before = suffix_text(world.transport.requests().last().unwrap());
    assert!(before.contains("[sql] empty") && !before.contains("alpha"), "pre-grant reader sees no T1 rows: {before}");

    // T3's real tg grant delegates a use-level read to T2 (derived from T3's
    // managing grant inside the Harness) and mirrors it into the archive ACL.
    world.deliver("mgr");
    world.settle();
    assert!(world.host.harness().has(reader, source, "read"), "T3 delegated a use read to T2");
    assert!(world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "archive mirrors the delegated read");
    world.deliver("reader");
    world.settle();
    let after_grant = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_grant.contains("[sql] rows:") && after_grant.contains("alpha"), "the delegated reader sees T1 rows: {after_grant}");

    // Withdraw T3's managing root read: Harness::withdraw cascades through
    // PermStore::revoke without any GrantChanged event. The archive must not
    // keep T2's Read: reconcile right here, before the next read/injection.
    world.host.withdraw_root(mgr, source, "@read");
    assert!(!world.host.harness().has(reader, source, "read"), "Harness cascade revoked T2's derived use read");
    assert!(
        !world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "the archive Read ledger drops T2's delegated Read with the silent cascade"
    );
    assert!(world.host.archive().reaches(reader, Ring::System, head_of_own_branch(&world, reader), Verb::Read).unwrap(), "T2's own-branch Read stays");
    let direct = world.host.archive().sql_query(
        &RoundRef::trigger(reader, Ring::System, head),
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1')",
        &[],
    );
    assert!(matches!(direct, Ok(hyperreactor_kernel::sql_source::SqlText::Empty)), "the next SQL tool read sees no T1 rows: {direct:?}");
    world.deliver("reader");
    world.settle();
    let after_withdraw = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        (after_withdraw.contains("[sql] empty") || after_withdraw.contains("[sql] failed: not authorized"))
            && !after_withdraw.contains("[sql] rows:")
            && !after_withdraw.contains("alpha"),
        "the next context injection after the cascade carries no old T1 rows: {after_withdraw}"
    );

    // Only re-authorizing the upstream manager and its fresh delegation
    // restores T2's archive Read.
    world.host.allow_root(mgr, source, "@read").expect("re-authorize the managing root read");
    world.deliver("mgr");
    world.settle();
    assert!(world.host.harness().has(reader, source, "read"), "the re-authorized manager delegated again");
    assert!(world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "the archive read is restored by a new live grant");
    world.deliver("reader");
    world.settle();
    let after_regrant = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_regrant.contains("[sql] rows:") && after_regrant.contains("alpha"), "reads resume only after re-authorization: {after_regrant}");
    assert!(world.refusals().is_empty(), "the tg grant commands were not refused: {:?}", world.refusals());
}

fn head_of_own_branch(world: &World, handle: Handle) -> i64 {
    world.host.archive().head(Some(handle)).expect("the Trigger has a visible head")
}

/// P0 regression, change-signal path (review W6-r5 A): after the managing
/// root read is withdrawn, the cascaded loss of T2's delegated Read must stop
/// SQL change signals; C is not delivered. After the manager is re-authorized
/// and delegates again, D is delivered with the new authorization epoch.
#[test]
fn withdrawing_the_managing_root_read_stops_delegated_sql_change_signals_until_reauthorized() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    config.triggers = vec![
        plan_trigger(
            model_trigger("src", vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }]),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            signal_trigger(
                "sql-change",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                    program_block("signal"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger("mgr", vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }]),
            2,
            "system",
            &[],
        ),
    ];
    let tg = |cmd: &str| vec![call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)), completed()];
    let scripts = vec![
        source_events_text(&["A"]).remove(0),
        tg("grant T2 T1 read"),
        source_events_text(&["B"]).remove(0),
        source_events_text(&["C"]).remove(0),
        tg("grant T2 T1 read"),
        source_events_text(&["D"]).remove(0),
    ];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("cascade signal config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let consumer = handles["T2"];
    let mgr = handles["T3"];
    world.host.allow_root(mgr, source, "@read").expect("manage-level root read for T3");
    let head = world.host.archive().head(Some(source)).unwrap();

    world.deliver("src");
    world.settle();
    world.deliver("mgr");
    world.settle();
    assert!(world.host.archive().reaches(consumer, Ring::System, head, Verb::Read).unwrap());
    let after_grant = world.transport.requests();
    let granted_payloads = signal_payloads(after_grant.last().unwrap());
    assert_eq!(granted_payloads.len(), 1, "the newly delegated consumer gets the first authorized view A: {granted_payloads:?}");
    assert!(granted_payloads[0]["text"].as_str().unwrap().contains("A"));
    world.deliver("src");
    world.settle();
    let after_b = world.transport.requests();
    let payloads_b = signal_payloads(after_b.last().unwrap());
    assert_eq!(payloads_b.len(), 1, "B is delivered as one SQL signal: {payloads_b:?}");
    assert!(payloads_b[0]["text"].as_str().unwrap().contains("B"));
    let epoch_b = payloads_b[0]["acl_epoch"].as_u64().expect("B payload has acl_epoch");

    // Withdraw the managing root read; the Harness cascade removes T2's use
    // read silently and the archive ledger must reconcile in the same call.
    world.host.withdraw_root(mgr, source, "@read");
    assert!(!world.host.harness().has(consumer, source, "read"), "the cascade revoked T2's delegated use read");
    assert!(!world.host.archive().reaches(consumer, Ring::System, head, Verb::Read).unwrap(), "the archive Read is reconciled immediately");
    let after_withdraw = world.transport.requests().len();
    world.deliver("src");
    world.settle();
    let after_c = world.transport.requests();
    assert_eq!(after_c.len(), after_withdraw + 1, "C sends only the source round; the revoked consumer gets no signal");
    assert!(signal_payloads(after_c.last().unwrap()).is_empty(), "no consumer request carries C after the cascade");
    let direct = world.host.archive().sql_query(
        &RoundRef::trigger(consumer, Ring::System, head),
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1')",
        &[],
    );
    assert!(matches!(direct, Ok(hyperreactor_kernel::sql_source::SqlText::Empty)), "the next SQL tool read sees no T1 rows: {direct:?}");

    // Re-authorize the upstream manager and delegate again: the first new
    // authorized view C is delivered once with a new epoch, then D follows.
    world.host.allow_root(mgr, source, "@read").expect("re-authorize the managing root read");
    world.deliver("mgr");
    world.settle();
    assert!(world.host.archive().reaches(consumer, Ring::System, head, Verb::Read).unwrap(), "a fresh delegation restores the archive Read");
    let after_regrant = world.transport.requests();
    let resumed = signal_payloads(after_regrant.last().unwrap());
    assert_eq!(resumed.len(), 1, "the first newly authorized view after re-delegation is a signal: {resumed:?}");
    let text_c = resumed[0]["text"].as_str().unwrap();
    assert!(text_c.contains("C") && !text_c.contains("A") && !text_c.contains("B"), "the resumed signal carries only the new view C: {text_c}");
    let epoch_c = resumed[0]["acl_epoch"].as_u64().expect("epoch after re-authorization");
    assert!(epoch_c > epoch_b, "the cascade advanced the read-authorization epoch: {epoch_b} -> {epoch_c}");
    world.deliver("src");
    world.settle();
    let after_d = world.transport.requests();
    let payloads_d = signal_payloads(after_d.last().unwrap());
    assert_eq!(payloads_d.len(), 1, "D is delivered after re-authorization: {payloads_d:?}");
    assert!(payloads_d[0]["text"].as_str().unwrap().contains("D"));
    assert!(world.refusals().is_empty(), "the re-authorized tg grant was not refused: {:?}", world.refusals());
}

/// Preservation regression (review W6-r5 B): T2 also holds a live host
/// manage-level root read `@read` on T1 (mirrored as RootRead + archive Read).
/// Revoking T3's dynamic use-level read through tg must keep the archive Read
/// justified by that stronger live root source; only withdrawing the manage
/// root read itself closes it.
#[test]
fn a_manage_level_root_read_is_preserved_when_a_dynamic_use_read_is_revoked() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = \
         (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') \
         AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    config.triggers = vec![
        plan_trigger(
            model_trigger("src", vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }]),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger("mgr", vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }]),
            2,
            "system",
            &[],
        ),
    ];
    let tg = |cmd: &str| vec![call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)), completed()];
    let scripts = vec![
        source_events_text(&["alpha"]).remove(0),
        tg("grant T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-under-manage".to_owned()), completed()],
        tg("revoke T2 T1 read"),
        vec![TransportEvent::TextDelta("asked-after-dynamic-revoke".to_owned()), completed()],
        vec![TransportEvent::TextDelta("asked-after-withdraw-manage".to_owned()), completed()],
    ];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("manage preservation config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let mgr = handles["T3"];
    world.host.allow_root(mgr, source, "@read").expect("T3 manage-level root read");
    world.host.allow_root(reader, source, "@read").expect("T2 manage-level root read");
    let head = world.host.archive().head(Some(source)).unwrap();
    assert!(world.host.harness().has(reader, source, "@read"), "T2 holds the manage-level root read");
    assert!(world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "allow_root(@read) mirrors archive Read for T2");

    world.deliver("src");
    world.settle();
    world.deliver("mgr");
    world.settle();
    // The use-level dynamic grant can coexist with the manage-level live root
    // grant (different level), and T2 reads T1's archived rows.
    assert!(world.host.harness().has(reader, source, "read"), "T3 delegated a use-level read to T2");
    assert!(world.host.harness().has(reader, source, "@read"), "T2's manage-level root read is still live");
    world.deliver("reader");
    world.settle();
    let granted = suffix_text(world.transport.requests().last().unwrap());
    assert!(granted.contains("[sql] rows:") && granted.contains("alpha"), "T2 reads alpha while both sources are live: {granted}");

    // Revoke only the dynamic use-level grant. The Harness no longer has a
    // use read, but the stronger @read root grant is still live and its
    // archive Read mirror must survive the release of the weaker source.
    world.deliver("mgr");
    world.settle();
    assert!(!world.host.harness().has(reader, source, "read"), "the use-level delegation was revoked");
    assert!(world.host.harness().has(reader, source, "@read"), "the manage-level root read is still live");
    assert!(
        world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "the archive Read justified by the live manage-level root source is preserved"
    );
    let direct = world.host.archive().sql_query(
        &RoundRef::trigger(reader, Ring::System, head),
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1')",
        &[],
    );
    assert!(matches!(direct, Ok(hyperreactor_kernel::sql_source::SqlText::Rows { .. })), "the SQL tool still reads T1 rows through the manage root grant: {direct:?}");
    world.deliver("reader");
    world.settle();
    let after_dynamic = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_dynamic.contains("[sql] rows:") && after_dynamic.contains("alpha"), "the context still carries alpha after the dynamic revoke: {after_dynamic}");
    assert!(world.refusals().is_empty(), "both the grant and revoke were accepted: {:?}", world.refusals());

    // Withdrawing the manage-level root read itself closes the last source.
    world.host.withdraw_root(reader, source, "@read");
    assert!(!world.host.harness().has(reader, source, "@read"), "the manage-level root read was withdrawn");
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "withdrawing the manage root read closes the archive Read");
    world.deliver("reader");
    world.settle();
    let after_manage = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        (after_manage.contains("[sql] empty") || after_manage.contains("[sql] failed: not authorized"))
            && !after_manage.contains("[sql] rows:")
            && !after_manage.contains("alpha"),
        "no old T1 rows remain after withdrawing the manage-level root read: {after_manage}"
    );
}

#[test]
fn failed_sqlite_revoke_denies_the_reader_until_the_row_is_reclaimed() {
    use hyperreactor_kernel::history::Principal;
    let mut world = World::new(
        HostConfig::default(),
        vec![vec![TransportEvent::TextDelta("alpha".to_owned()), completed()]],
        ProgramRegistry::new(),
    );
    let source = world.register(0, text_trigger("src"));
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).unwrap();
    let reader = world.register(1, text_trigger("c"));
    let other = world.register(2, text_trigger("other"));
    world.host.allow_root(reader, source, "read").unwrap();
    world.host.allow_root(other, source, "read").unwrap();
    let who = Principal::new("T2", Ring::Reactor, 0).unwrap();
    let peer = world.host.archive().open_connection().unwrap();
    assert!(peer.may_read(&who, head).unwrap());
    let db = rusqlite::Connection::open(world.host.archive().location().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_acl_delete BEFORE DELETE ON grants
         WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;",
    ).unwrap();
    world.host.withdraw_root(reader, source, "read");
    assert!(!world.host.harness().has(reader, source, "read"));
    assert!(!world.host.archive().reaches(reader, Ring::Reactor, head, Verb::Read).unwrap());
    assert!(!peer.may_read(&who, head).unwrap());
    assert!(world.host.archive().reaches(other, Ring::Reactor, head, Verb::Read).unwrap());
    db.execute_batch("DROP TRIGGER reject_acl_delete;").unwrap();
    world.host.step(NOW + 5_000_000);
    assert!(!peer.may_read(&who, head).unwrap());
    world.host.allow_root(reader, source, "read").unwrap();
    assert!(peer.may_read(&who, head).unwrap());
}

// W6-r5b probe C, including the interval with only delegated management.
#[test]
fn delegated_management_cannot_latch_a_revoked_archive_read() {
    let mut config = HostConfig::default();
    add_sql(
        &mut config,
        "source_latest",
        "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos",
    );
    config.triggers = vec![
        plan_trigger(
            model_trigger(
                "src",
                vec![BlockSpec {
                    kind: BlockKind::Text,
                    text: "source".to_owned(),
                    ..Default::default()
                }],
            ),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec {
                        kind: BlockKind::Text,
                        text: "react".to_owned(),
                        ..Default::default()
                    },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "mgr",
                vec![BlockSpec {
                    kind: BlockKind::Text,
                    text: "manage".to_owned(),
                    ..Default::default()
                }],
            ),
            2,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "op",
                vec![BlockSpec {
                    kind: BlockKind::Text,
                    text: "operate".to_owned(),
                    ..Default::default()
                }],
            ),
            3,
            "system",
            &[],
        ),
    ];
    let tg = |cmd: &str| {
        vec![
            call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)),
            completed(),
        ]
    };
    let scripts = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("pre".to_owned()), completed()],
        tg("grant T2 T1 read"),
        tg("grant T2 T1 read @"),
        tg("revoke T2 T1 read"),
        vec![
            TransportEvent::TextDelta("manage-only".to_owned()),
            completed(),
        ],
        tg("revoke T2 T1 read @"),
        vec![
            TransportEvent::TextDelta("after-all-revoked".to_owned()),
            completed(),
        ],
    ];
    let formal = serde_json::to_string(&checkable(config)).expect("formal config serializes");
    let (config, resolved) = HostConfig::check(&formal, NOW)
        .unwrap_or_else(|errors| panic!("probe C config is invalid: {errors:?}"));
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let mgr = handles["T3"];
    let op = handles["T4"];
    world
        .host
        .allow_root(mgr, source, "@read")
        .expect("mgr manage root read");
    world
        .host
        .allow_root(op, source, "@@read")
        .expect("op manage_manage root read");
    assert!(
        world.host.harness().has(op, source, "@@read"),
        "op holds @@read"
    );
    let head = world.host.archive().head(Some(source)).unwrap();
    world.deliver("src");
    world.settle();
    world.deliver("reader");
    world.settle();
    world.deliver("mgr");
    world.settle();
    assert!(
        world.host.harness().has(reader, source, "read"),
        "T3 delegated use read; refusals={:?}",
        world.refusals()
    );
    world.deliver("op");
    world.settle();
    assert!(
        world.host.harness().has(reader, source, "@read"),
        "T4 delegated manage-level read; refusals={:?}",
        world.refusals()
    );
    let after_both_grants = world
        .host
        .archive()
        .reaches(reader, Ring::System, head, Verb::Read)
        .unwrap();
    world.deliver("mgr");
    world.settle();
    let after_use_revoke_use = world.host.harness().has(reader, source, "read");
    let after_use_revoke_manage = world.host.harness().has(reader, source, "@read");
    let after_use_revoke_archive = world
        .host
        .archive()
        .reaches(reader, Ring::System, head, Verb::Read)
        .unwrap();
    assert!(after_both_grants);
    assert!(!after_use_revoke_use && after_use_revoke_manage);
    assert!(
        !after_use_revoke_archive,
        "delegated management alone must not retain the archive Read"
    );
    world.deliver("reader");
    world.settle();
    let suffix = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        !suffix.contains("alpha"),
        "management-only reader saw data: {suffix}"
    );
    world.deliver("op");
    world.settle();
    for op in ["read", "@read", "@@read", "get", "@get", "@@get"] {
        assert!(!world.host.harness().has(reader, source, op), "{op}");
    }
    assert!(
        !world
            .host
            .archive()
            .reaches(reader, Ring::System, head, Verb::Read)
            .unwrap()
    );
    world.deliver("reader");
    world.settle();
    let suffix = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        !suffix.contains("alpha"),
        "revoked reader saw data: {suffix}"
    );
}

// ---------------------------------------------------------------------------
// W6.5 seal (full-context-archive): bounded queue refusal at the formal host
// entry, SQL tool read-your-writes under a stalled writer, and read-only
// archive refusal.
// ---------------------------------------------------------------------------

#[test]
fn the_formal_host_defers_a_commit_while_the_archive_queue_is_full_then_commits_exactly_once() {
    use hyperreactor_kernel::{archive_host::WRITE_QUEUE, inference::Protocol, prompt::CachePoint};
    let capacity = WRITE_QUEUE;
    let scripts = vec![
        vec![TransportEvent::TextDelta("deferred-round".to_owned()), completed()],
        vec![TransportEvent::TextDelta("next-round".to_owned()), completed()],
    ];
    let config = HostConfig::default();
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    let head_before = world.host.archive().head(Some(handle));
    let location = world.host.archive().location().expect("wired ephemeral archive").to_owned();

    // Hold the database write lock while filling the bounded archive channel.
    let lock = rusqlite::Connection::open(&location).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut accepted = 0usize;
    let mut refusal = None;
    for index in 0..capacity + 64 {
        let point = CachePoint::committed(
            vec![json!({"role":"assistant","content": format!("filler-{index}")})],
            vec![],
            Protocol::Functions,
        )
        .unwrap();
        match world.host.archive().commit(None, point) {
            Ok(()) => {
                accepted += 1;
                assert!(accepted <= capacity + 32, "the writer channel plus one in-flight batch bounds accepted points");
            }
            Err(error) => {
                refusal = Some(error.to_string());
                break;
            }
        }
    }
    let refusal = refusal.expect("the bounded archive queue fills while the writer is blocked");
    assert!(refusal.contains("queue is full"), "the low-level ArchiveHost commit refuses explicitly: {refusal}");
    assert!(accepted >= capacity, "the accepted firehose reached the queue capacity: {accepted}");
    assert!(world.host.archive().pending_points() <= capacity + 32, "the recovery list stays bounded");
    assert!(!world.host.archive().writer_failed(), "a blocked writer is slow, not failed");
    let pending_before = world.host.archive().pending_points();

    // A model round reaching the full archive must remain pending, not abort,
    // take its turn, consume its suffix/output or claim a committed node.
    world.deliver("m");
    let mut blocked = false;
    for _ in 0..5_000 {
        world.step(1_000);
        if world.transport.requests().len() == 1
            && world.host.llm_rounds().iter().any(|round| round.archive_backpressure)
        {
            blocked = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(blocked, "the round reached the full archive and is safely pending");
    assert_eq!(world.transport.requests().len(), 1, "the round was not re-inferred");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0, "the host never claims the deferred commit succeeded");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 0, "backpressure is temporary, not an abort");
    let blocked_round = world
        .host
        .llm_rounds()
        .iter()
        .find(|round| round.archive_backpressure)
        .expect("the deferred round stays live in Committing");
    assert_eq!(blocked_round.state, hyperreactor_kernel::host::llm::ModelState::Committing);
    assert!(blocked_round.turn.is_some(), "the collected turn is still owned by the round");
    assert!(!blocked_round.can_advance(world.host.kernel()), "a backpressured commit is not immediately ready");
    assert_eq!(world.host.archive().head(Some(handle)), head_before, "the deferred round changed no mapped head");
    assert_eq!(world.host.archive().pending_points(), pending_before, "the deferred round enqueued no point");
    assert!(!world.host.archive().writer_failed(), "the blocked writer is still healthy");
    assert_ne!(
        world.host.next_wake_us(),
        Some(world.now.saturating_add(1)),
        "a blocked commit must not ask for now+1 busy-spin retries; the writer notifier wakes the host"
    );

    // Release the write lock. The writer drains the accepted fillers, notifies
    // the host, and the unchanged round retries its commit exactly once.
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let mut committed = false;
    for _ in 0..40_000 {
        world.step(1_000);
        if world.events(EventKind::RoundCommitted).len() == 1
            && world.host.llm_rounds().is_empty()
            && world.host.archive().writes_ready()
        {
            committed = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(committed, "the deferred round commits once the writer has room");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 1, "the deferred round commits exactly once");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 0, "backpressure never aborted the round");
    assert_eq!(world.transport.requests().len(), 1, "retrying commit did not re-infer or duplicate work");
    assert_ne!(world.host.archive().head(Some(handle)), head_before, "exactly one new mapped head appeared");
    let mut caught_up = false;
    for _ in 0..40_000 {
        world.step(1_000);
        if world.host.archive().writes_ready() && world.host.archive().caught_up() {
            caught_up = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(caught_up, "the released writer drained every accepted and deferred commit");
    assert_eq!(world.host.archive().pending_points(), 0, "caught-up recovery list is empty");
    assert!(!world.host.archive().writer_failed());

    let raw = rusqlite::Connection::open(&location).unwrap();
    let count: i64 = raw.query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 2 + accepted as i64, "initial prefix, accepted fillers and the deferred round are durable exactly once");
    for index in [0usize, accepted / 2, accepted - 1] {
        let found: i64 = raw
            .query_row("SELECT count(*) FROM items WHERE body LIKE ?1", [format!("%\"filler-{index}\"%")], |row| row.get(0))
            .unwrap();
        assert_eq!(found, 1, "accepted point {index} is durable exactly once");
    }
    let round_rows: i64 = raw.query_row("SELECT count(*) FROM items WHERE body LIKE ?1", ["%deferred-round%"], |row| row.get(0)).unwrap();
    assert_eq!(round_rows, 1, "the formerly backpressured round body is stored exactly once");
    drop(raw);

    // The live round released its in-flight slot without consuming the turn:
    // a later delivery starts and commits normally, with no hidden retry copy.
    let started = world.host.deliver(
        Event::ExternalChannel { channel: "m".to_owned() },
        world.now,
    );
    assert_eq!(started, 1, "the once-blocked round released its in-flight slot");
    world.settle();
    assert_eq!(world.transport.requests().len(), 2, "the next delivery reaches the model after recovery");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 2, "the next delivery commits too");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 0, "neither delivery aborted");
    let raw = rusqlite::Connection::open(&location).unwrap();
    let count: i64 = raw.query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 3 + accepted as i64, "only the two model rounds plus accepted fillers and initial prefix exist");
}

fn block_and_fill_archive(world: &mut World, capacity: usize) -> (rusqlite::Connection, usize) {
    use hyperreactor_kernel::{inference::Protocol, prompt::CachePoint};
    let location = world.host.archive().location().expect("wired ephemeral archive").to_owned();
    let lock = rusqlite::Connection::open(&location).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut accepted = 0usize;
    let mut refusal = None;
    for index in 0..capacity + 64 {
        let point = CachePoint::committed(
            vec![json!({"role":"assistant","content": format!("filler-{index}")})],
            vec![],
            Protocol::Functions,
        )
        .unwrap();
        match world.host.archive().commit(None, point) {
            Ok(()) => {
                accepted += 1;
                assert!(accepted <= capacity + 32, "channel plus in-flight batch bounds accepted points");
            }
            Err(error) => {
                refusal = Some(error.to_string());
                break;
            }
        }
    }
    let refusal = refusal.expect("bounded archive queue fills while writer is blocked");
    assert!(refusal.contains("queue is full"), "low-level ArchiveHost::commit still refuses explicitly: {refusal}");
    assert!(accepted >= capacity, "accepted reached queue capacity: {accepted}");
    assert!(!world.host.archive().writer_failed(), "blocked writer is slow, not failed");
    (lock, accepted)
}

fn wait_until_blocked_round(world: &mut World) -> hyperreactor_kernel::host::round::RoundId {
    for _ in 0..5_000 {
        world.step(1_000);
        if world.transport.requests().len() == 1
            && world.host.llm_rounds().iter().any(|round| round.archive_backpressure)
        {
            return world.host.llm_rounds()[0].id;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    panic!("round did not reach safe archive backpressure");
}

#[test]
fn cancelling_a_backpressured_round_does_not_commit_or_wait_for_the_writer() {
    use hyperreactor_kernel::archive_host::WRITE_QUEUE;
    let scripts = vec![vec![TransportEvent::TextDelta("never-committed-cancel".to_owned()), completed()]];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    let head_before = world.host.archive().head(Some(handle));
    let (lock, accepted) = block_and_fill_archive(&mut world, WRITE_QUEUE);
    let pending_before = world.host.archive().pending_points();
    world.deliver("m");
    let id = wait_until_blocked_round(&mut world);
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0);
    assert_eq!(world.events(EventKind::RoundAborted).len(), 0);
    hyperreactor_kernel::host::llm::cancel_round(&mut world.host, id, "cancel during archive backpressure", world.now);
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1, "the blocked round cancels explicitly");
    assert!(world.events(EventKind::RoundAborted)[0].data["reason"].as_str().unwrap_or_default().contains("cancel during archive backpressure"));
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0, "cancel never commits");
    assert!(world.host.llm_rounds().is_empty(), "the cancelled round released its in-flight slot");
    assert_eq!(world.host.archive().head(Some(handle)), head_before, "cancel changed no mapped head");
    assert_eq!(world.host.archive().pending_points(), pending_before, "cancel enqueued no deferred point");
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let mut drained = false;
    for _ in 0..40_000 {
        world.step(1_000);
        if world.host.archive().writes_ready() && world.host.archive().caught_up() && world.host.archive().pending_points() == 0 {
            drained = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(drained, "the filler queue drained after cancel");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0, "no late commit appears after cancel");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1, "cancel remains the only abort");
    assert_eq!(world.transport.requests().len(), 1);
    let raw = rusqlite::Connection::open(&world.host.archive().location().unwrap()).unwrap();
    let count: i64 = raw.query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1 + accepted as i64, "only initial prefix and accepted fillers were written");
    let cancelled_rows: i64 = raw.query_row("SELECT count(*) FROM items WHERE body LIKE ?1", ["%never-committed-cancel%"], |row| row.get(0)).unwrap();
    assert_eq!(cancelled_rows, 0, "cancelled blocked round body is not stored");
}

#[test]
fn estop_during_archive_backpressure_aborts_safely_without_commit() {
    use hyperreactor_kernel::archive_host::WRITE_QUEUE;
    let scripts = vec![vec![TransportEvent::TextDelta("never-committed-estop".to_owned()), completed()]];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    let head_before = world.host.archive().head(Some(handle));
    let (lock, accepted) = block_and_fill_archive(&mut world, WRITE_QUEUE);
    let pending_before = world.host.archive().pending_points();
    world.deliver("m");
    let _ = wait_until_blocked_round(&mut world);
    world.host.estop("estop during archive backpressure");
    for _ in 0..100 {
        world.step(1_000);
        if world.host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1, "estop explicitly aborts the blocked round");
    let reason = world.events(EventKind::RoundAborted)[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("estop during archive backpressure"), "estop reason is preserved: {reason}");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0);
    assert!(world.host.llm_rounds().is_empty());
    assert_eq!(world.host.archive().head(Some(handle)), head_before);
    assert_eq!(world.host.archive().pending_points(), pending_before, "estop abort enqueued no point");
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let mut drained = false;
    for _ in 0..40_000 {
        world.step(1_000);
        if world.host.archive().writes_ready() && world.host.archive().caught_up() && world.host.archive().pending_points() == 0 {
            drained = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(drained);
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0, "stopped host never late-commits the blocked round");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1);
    let raw = rusqlite::Connection::open(&world.host.archive().location().unwrap()).unwrap();
    let count: i64 = raw.query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1 + accepted as i64);
}

#[test]
fn a_stale_edit_wins_over_a_backpressured_round_before_it_can_commit() {
    use hyperreactor_kernel::{archive_host::WRITE_QUEUE, inference::Protocol, prompt::CachePoint};
    let scripts = vec![vec![TransportEvent::TextDelta("never-committed-stale".to_owned()), completed()]];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    let base1 = CachePoint::committed(vec![json!({"role":"assistant","content":"base-one"})], vec![], Protocol::Functions).unwrap();
    let base2 = CachePoint::committed(vec![json!({"role":"assistant","content":"base-two"})], vec![], Protocol::Functions).unwrap();
    let id1 = world.host.archive_mut().save(Some(handle), &base1).unwrap();
    let id2 = world.host.archive_mut().save(Some(handle), &base2).unwrap();
    assert_ne!(id1, id2);
    let head_at_block = world.host.archive().head(Some(handle));
    assert!(head_at_block.is_some());
    let (lock, accepted) = block_and_fill_archive(&mut world, WRITE_QUEUE);
    world.deliver("m");
    let _ = wait_until_blocked_round(&mut world);
    assert_eq!(world.host.archive().head(Some(handle)), head_at_block);
    // An intervening edit-barrier selection must make the waiting round stale;
    // conflict detection runs before commit/backpressure decisions on retry.
    world.host.archive_mut().set_head(Some(handle), id1).unwrap();
    let edited_head = world.host.archive().head(Some(handle));
    assert_ne!(edited_head, head_at_block, "set_head selected the winning earlier node");
    for _ in 0..100 {
        world.step(1_000);
        if !world.events(EventKind::RoundAborted).is_empty() || !world.events(EventKind::RoundCommitted).is_empty() { break; }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1, "the stale round aborts explicitly even while the queue is full: {:?}", world.events(EventKind::RoundAborted));
    let reason = world.events(EventKind::RoundAborted)[0].data["reason"].as_str().unwrap_or_default().to_owned();
    assert!(reason.contains("archive commit conflict") && reason.contains("stale archive commit"), "stale edit reason is explicit: {reason}");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0);
    assert!(world.host.llm_rounds().is_empty());
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let mut drained = false;
    for _ in 0..40_000 {
        world.step(1_000);
        if world.host.archive().writes_ready() && world.host.archive().caught_up() && world.host.archive().pending_points() == 0 {
            drained = true;
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(drained);
    assert_eq!(world.host.archive().head(Some(handle)), edited_head, "the stale round never overwrites the winning edit head");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 0);
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1);
    assert_eq!(world.transport.requests().len(), 1);
    let raw = rusqlite::Connection::open(&world.host.archive().location().unwrap()).unwrap();
    let count: i64 = raw.query_row("SELECT count(*) FROM checkpoints", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 3 + accepted as i64, "initial prefix, the two selected base nodes and accepted fillers only");
    let stale_rows: i64 = raw.query_row("SELECT count(*) FROM items WHERE body LIKE ?1", ["%never-committed-stale%"], |row| row.get(0)).unwrap();
    assert_eq!(stale_rows, 0, "the stale round was never archived");
}

#[test]
fn the_model_sql_tool_says_not_yet_visible_while_a_commit_is_pending_and_never_serves_the_old_view() {
    let scripts = vec![
        vec![TransportEvent::TextDelta("alpha".to_owned()), completed()],
        vec![call("s1", "sql", r#"{"query":"SELECT count(*) AS n FROM checkpoints"}"#), completed()],
        vec![TransportEvent::TextDelta("pending-observed".to_owned()), completed()],
        vec![call("s2", "sql", r#"{"query":"SELECT count(*) AS n FROM checkpoints"}"#), completed()],
        vec![TransportEvent::TextDelta("after".to_owned()), completed()],
    ];
    let mut world = World::new(HostConfig::default(), scripts, ProgramRegistry::new());
    let handle = world.register(0, text_trigger("m"));
    let location = world.host.archive().location().expect("wired ephemeral archive").to_owned();
    let lock = rusqlite::Connection::open(&location).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();

    // Round 1 commits alpha; the blocked writer keeps that point uncommitted.
    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 1);
    assert!(!world.host.archive().writes_ready());
    assert!(!world.host.archive().caught_up());

    // Round 2 has no sql: input block, so it is not deferred: its model-issued
    // sql tool runs on the live round while the writer still owes alpha.
    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 2, "the sql tool round reached the model");
    assert!(world.events(EventKind::RoundAborted).is_empty(), "the sql tool round did not abort");
    // The host's tool precheck answers NotYetVisible without entering the
    // archive query at all, so no successful tool watermark exists yet.
    assert!(world.host.archive().query_watermarks().iter().all(|record| record.kind != "tool"), "no old-view tool query was executed");
    assert!(world.host.archive().head(Some(handle)).is_none(), "the pending commit is not a visible node yet");

    // Round 3 carries round 2's tool result back to the model: the model sees
    // the explicit pending state, never rows or an empty result from the old view.
    world.deliver("m");
    world.settle_rounds_only(1_000);
    assert_eq!(world.transport.requests().len(), 3);
    let observe = plain_text(&world.transport.requests()[2]);
    assert!(
        observe.contains("\"state\":\"NotYetVisible\"") && observe.contains("not yet visible"),
        "the tool result is the explicit pending state, not rows or empty: {observe}"
    );
    assert!(!observe.contains("\"state\":\"Rows\""), "no old row view was reported as Rows: {observe}");
    assert!(!observe.contains("\"state\":\"Empty\""), "no old empty view was reported either: {observe}");
    assert!(!observe.contains("[sql] rows:"), "no stale rows text reached the model: {observe}");

    // Release the writer: all accepted commits become visible.
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let mut ready = false;
    for _ in 0..40_000 {
        world.step(1_000);
        if world.host.archive().writes_ready() && world.host.archive().caught_up() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(ready, "the released writer caught up");
    assert!(world.host.archive().head(Some(handle)).is_some());

    // Round 4 issues the same sql tool query once the watermark is visible.
    world.deliver("m");
    world.settle();
    let records = world.host.archive().query_watermarks();
    let success = records.iter().rev().find(|record| record.kind == "tool" && record.succeeded()).expect("successful tool watermark");
    assert!(success.reached(), "{success:?}");
    assert!(records.iter().all(|record| !record.succeeded() || record.reached()), "{records:?}");
    assert!(success.visible_tickets >= success.required, "{success:?}");

    // Round 5 carries the fresh tool result: it has rows with the count of the
    // initial prefix + the three accepted commits (4 checkpoints), not an old view.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 5, "all five rounds were sent");
    let fresh_round = plain_text(&requests[4]);
    assert!(fresh_round.contains("\"state\":\"Rows\"") && fresh_round.contains("[sql] rows:"), "the fresh tool result has rows: {fresh_round}");
    assert!(fresh_round.contains("[4]"), "the count sees the root plus all three commits: {fresh_round}");
    assert!(fresh_round.rfind("[sql] rows:").unwrap() > fresh_round.find("NotYetVisible").unwrap(), "the newest tool result is the fresh rows answer, after the earlier pending result in history: {fresh_round}");
}

#[test]
fn try_new_refuses_a_read_only_archive_file_instead_of_running_without_persistence() {
    let db = temp_db("w6-seal-readonly");
    {
        let mut archive = ArchiveHost::open(&db).unwrap();
        let root = hyperreactor_kernel::prompt::CachePoint::committed(
            vec![json!({"role":"system","content":"steady"})],
            vec![],
            hyperreactor_kernel::inference::Protocol::Functions,
        )
        .unwrap();
        archive.save(None, &root).unwrap();
        archive.close().unwrap();
    }
    let mut permissions = std::fs::metadata(&db).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&db, permissions).unwrap();
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    let result = Host::try_new(
        config,
        HostDeps {
            device: Arc::new(RecordingDevice::default()),
            output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
            model: None,
            bus: Default::default(),
            programs: ProgramRegistry::new(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let error = match result {
        Ok(_) => panic!("a read-only archive file must not open as a degraded host"),
        Err(error) => error,
    };
    assert!(error.contains("archive.path") && error.contains("cannot be opened"), "{error}");
    let mut permissions = std::fs::metadata(&db).unwrap().permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(&db, permissions).unwrap();
    cleanup(&db);
}

// ---------------------------------------------------------------------------
// W6.7 seal (full-context-archive): multi-step authorized compaction over a
// real captured image history, and the archive Edit ACL refusing an authorized
// plan without sending an over-budget request.
// ---------------------------------------------------------------------------

#[test]
fn authorized_multi_step_compaction_replaces_history_image_and_deletes_large_output_then_next_round_reads_it() {
    use hyperreactor_kernel::{
        budget::{ModelLimits, Op as BudgetOp, StepKind},
        contract::config::{FeedSpec, FeedWindow, LatestWindow},
        host::assembly::{PreparedBlock, PreparedImage, PreparedSample, capture_feed_key},
        media::frame::Annotation,
    };
    let far_expiry = 1_000_000_000_000u64;
    let mut config = HostConfig::default();
    config.budget.model = Some(ModelLimits {
        name: "tiny-image-compaction".to_owned(),
        context: 1800,
        max_output: 24,
        default_output: 24,
        ..Default::default()
    });
    let mut trigger = model_trigger(
        "m",
        vec![BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() }],
    );
    trigger.input.tools.core = false;
    trigger.input.tools.tail = Vec::new();
    trigger.capture.feeds = vec![FeedSpec {
        id: 0,
        window: FeedWindow { latest: Some(LatestWindow::default()), ..Default::default() },
        ..Default::default()
    }];
    trigger.limits.max_fires = Some(100);
    trigger.limits.expires_at_us = Some(far_expiry);
    let big = "A".repeat(8000);
    let scripts = vec![
        vec![TransportEvent::TextDelta(big.clone()), completed()],
        vec![TransportEvent::TextDelta("compacted-ok".to_owned()), completed()],
        vec![TransportEvent::TextDelta("after".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    // A capture feed needs the view right: register the same way the other W6
    // host acceptance fixtures do (Reactor ring, all rights).
    let handle = world.register(0, trigger);
    // Let the device pump deliver the default scene (DPR 1.0): a staged capture
    // block is accepted only against an observed scene of the right geometry.
    for _ in 0..2_000 {
        world.step(0);
        if world.host.scene().observed {
            break;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(world.host.scene().observed && world.host.scene().dpr() == 1.0, "default scene observed at DPR 1.0");
    let staged = |url: &str, pinned: bool, captured_us: u64| PreparedBlock {
        feed: capture_feed_key(0),
        sample: PreparedSample::Images(vec![PreparedImage {
            url: url.to_owned(),
            width: 64,
            height: 48,
            pinned,
            captured_us,
            annotations: vec![Annotation {
                kind: "overlay".to_owned(),
                bbox: None,
                label: "critical-ui-note".to_owned(),
                clickable: false,
            }],
        }]),
        prepared_us: captured_us,
        generation: 1,
    };
    world
        .host
        .staged_for_mut(handle)
        .expect("live Trigger staging scope")
        .install(staged("data:image/png;base64,FIRSTFRAME", false, NOW - 20));

    // Round 1: carries the captured image + its annotation note and fits.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 1, "round 1 was sent: aborts={:?}", world.events(EventKind::RoundAborted));
    let first = plain_text(&requests[0]);
    assert!(first.contains("critical-ui-note") && serde_json::to_string(&requests[0].input).unwrap().contains("FIRSTFRAME"), "round 1 carried the image and annotation note");
    assert!(world.events(EventKind::RoundAborted).is_empty());
    let old_head = world.host.archive().head(Some(handle)).expect("round 1 committed a visible node");
    let old_items: Vec<Value> = {
        let archive = world.host.harness_mut().archive_mut().unwrap();
        archive.load(old_head).unwrap().items().cloned().collect()
    };
    let old_json = serde_json::to_string(&old_items).unwrap();
    assert!(old_json.contains("FIRSTFRAME") && old_json.contains("critical-ui-note"), "history holds the real image item: {old_json}");
    assert!(old_items.iter().any(|item| item.to_string().contains(&big)), "history holds the large assistant output");

    // Stage a second frame for round 2 so the capture feed stays observable.
    world
        .host
        .staged_for_mut(handle)
        .expect("live Trigger staging scope")
        .install(staged("data:image/png;base64,SECONDFRAME", false, NOW));
    // Round 2 without authorization: the over-budget plan is reported only.
    world.deliver("m");
    world.settle();
    assert_eq!(world.transport.requests().len(), 1, "no over-budget request was sent without authorization");
    let aborted = world.events(EventKind::RoundAborted);
    let reason = aborted.last().and_then(|event| event.data["reason"].as_str()).unwrap_or_default();
    assert!(reason.contains("OverBudget") && reason.contains("authorization"), "the unauthorized plan is reported: {reason}");
    let plan = world.host.compaction_plan(handle).cloned().expect("fitting plan recorded");
    let kinds: Vec<StepKind> = plan.steps.iter().map(|step| step.kind).collect();
    assert!(plan.fits(), "the plan fits the window: {plan:?}");
    assert!(plan.steps.len() >= 2, "the plan needs more than one move (drop images then delete): {kinds:?}");
    assert_eq!(plan.steps[0].kind, StepKind::DropImages, "the unpinned historical image is dropped/replaced first: {kinds:?}");
    assert!(plan.steps[0].ops.iter().any(|op| matches!(op, BudgetOp::Edit(_, text) if text.contains("[images dropped: 1]"))), "the mixed image+note item is replaced by its text and marker, not silently truncated: {:?}", plan.steps[0].ops);
    assert!(kinds.contains(&StepKind::DeleteItems), "the large assistant output is removed by the second move: {kinds:?}");
    assert_eq!(world.host.archive().head(Some(handle)), Some(old_head), "the unauthorized attempt changed no mapped head");

    // Authorized: both moves run in order as new immutable edit nodes; the
    // same round is re-assembled and sent exactly once.
    world.host.authorize_compaction(handle);
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 2, "exactly one request was sent for the authorized compacting round: aborts={:?}", world.events(EventKind::RoundAborted));
    let new_head = world.host.archive().head(Some(handle)).expect("new mapped head after compaction");
    assert_ne!(new_head, old_head);
    let archive = world.host.harness_mut().archive_mut().unwrap();
    let chain = archive.chain(new_head).unwrap();
    // Edit nodes are immutable siblings filed on the branch: the commit's
    // parent is the LAST step's edit node, and each edit's `edited_from` links
    // back to the prefix it replaced, ending at the old head.
    let final_edit = archive.node(new_head).unwrap().unwrap().parent.expect("commit sits on an edit node");
    let mut edit_nodes = vec![final_edit];
    while let Some(previous) = archive.node(*edit_nodes.last().unwrap()).unwrap().unwrap().edited_from {
        edit_nodes.push(previous);
    }
    assert!(edit_nodes.len() >= 2, "both plan steps published edit nodes before the commit: chain={chain:?} edits={edit_nodes:?}");
    assert_eq!(edit_nodes.last().copied(), Some(old_head), "the first edit derives from the old head: edits={edit_nodes:?}");
    assert_eq!(archive.node(new_head).unwrap().unwrap().parent, Some(final_edit), "the round commit sits on the final edit node");
    let new_items: Vec<Value> = archive.load(new_head).unwrap().items().cloned().collect();
    let new_json = serde_json::to_string(&new_items).unwrap();
    assert!(!new_json.contains("FIRSTFRAME"), "history no longer carries the dropped image: {new_json}");
    assert!(!new_json.contains(&"A".repeat(100)), "history no longer carries the large output");
    assert!(new_json.contains("[images dropped: 1]") && new_json.contains("critical-ui-note"), "the replacement keeps the image's text note and a visible marker: {new_json}");
    let old_again = serde_json::to_string(&archive.load(old_head).unwrap().items().cloned().collect::<Vec<_>>()).unwrap();
    assert_eq!(old_again, old_json, "the old node stays immutable and loadable");
    assert_eq!(world.events(EventKind::RoundAborted).len(), 1, "only the unauthorized attempt aborted");
    assert!(world.host.archive().reaches(handle, Ring::System, new_head, Verb::Edit).unwrap(), "the Trigger still holds its own-branch Edit grant after moving through two edit nodes");

    // Round 3 reads the compacted prefix: marker/note present, old image and
    // the large output gone, and the compaction result itself is in history.
    world.deliver("m");
    world.settle();
    let requests = world.transport.requests();
    assert_eq!(requests.len(), 3, "round 3 was sent: aborts={:?}", world.events(EventKind::RoundAborted));
    let round3 = plain_text(&requests[2]);
    assert!(round3.contains("compacted-ok"), "the next round reads the compacted round's output: {round3}");
    assert!(round3.contains("[images dropped: 1]") && round3.contains("critical-ui-note"), "the next round reads the replacement text and marker: {round3}");
    assert!(!serde_json::to_string(&requests[2].input).unwrap().contains("FIRSTFRAME"), "the next request no longer carries the dropped image");
    assert!(!round3.contains(&"A".repeat(100)), "the next request no longer carries the removed large output");
}

#[test]
fn an_authorized_compaction_without_the_archive_edit_grant_is_refused_and_sends_no_over_budget_request() {
    use hyperreactor_kernel::budget::ModelLimits;
    let far_expiry = 1_000_000_000_000u64;
    let mut config = HostConfig::default();
    config.budget.model = Some(ModelLimits {
        name: "tiny-compaction-acl".to_owned(),
        context: 220,
        max_output: 24,
        default_output: 24,
        ..Default::default()
    });
    let mut trigger = model_trigger(
        "m",
        vec![BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() }],
    );
    trigger.input.tools.core = false;
    trigger.input.tools.tail = vec!["sql".to_owned()];
    trigger.limits.max_fires = Some(100);
    trigger.limits.expires_at_us = Some(far_expiry);
    config.triggers = vec![plan_trigger(trigger, 0, "system", &[])];
    let formal = serde_json::to_string(&checkable(config)).unwrap();
    let (config, resolved) = HostConfig::check(&formal, NOW).unwrap_or_else(|errors| panic!("config invalid: {errors:?}"));
    let scripts = vec![
        vec![TransportEvent::TextDelta("first".to_owned()), completed()],
        vec![TransportEvent::TextDelta("B".repeat(900)), completed()],
        vec![TransportEvent::TextDelta("must-not-be-sent".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let handle = handles["T1"];
    world.deliver("m");
    world.settle();
    world.deliver("m");
    world.settle();
    assert_eq!(world.transport.requests().len(), 2, "two ordinary rounds fit and were sent: aborts={:?}", world.events(EventKind::RoundAborted));
    assert!(world.events(EventKind::RoundAborted).is_empty());
    let old_head = world.host.archive().head(Some(handle)).expect("visible head");
    // The trusted host approves compaction, but the Trigger's archive Edit
    // grant is revoked: the edit must still be refused by the archive ACL.
    let edit_ids: Vec<i64> = {
        let archive = world.host.harness().archive().expect("shared archive");
        archive.grants_of("T1").unwrap().into_iter().filter(|grant| grant.verb == Verb::Edit).map(|grant| grant.id).collect()
    };
    assert!(!edit_ids.is_empty(), "the Trigger had own-branch Edit grants to revoke");
    let revoked = world.host.archive_mut().revoke_grant_ids(&edit_ids);
    assert!(!edit_ids.is_empty() && revoked >= 1, "at least one Edit grant row was revoked");
    assert!(!world.host.archive().reaches(handle, Ring::System, old_head, Verb::Edit).unwrap(), "the Trigger no longer reaches its head with Edit");
    world.host.authorize_compaction(handle);
    world.deliver("m");
    world.settle();
    assert_eq!(world.transport.requests().len(), 2, "no over-budget request was sent when compaction was refused");
    assert_eq!(world.events(EventKind::RoundCommitted).len(), 2, "no round committed after the refused compaction");
    let aborted = world.events(EventKind::RoundAborted);
    assert_eq!(aborted.len(), 1, "the round aborts explicitly: {aborted:?}");
    let reason = aborted[0].data["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("authorized compaction could not be applied") && reason.contains("not authorized"), "the refusal names the failed authorized compaction and authorization: {reason}");
    assert_eq!(world.host.archive().head(Some(handle)), Some(old_head), "the refused plan published no edit node and moved no head");
    let plan = world.host.compaction_plan(handle).expect("the fitting plan was still reported");
    assert!(plan.fits() && !plan.steps.is_empty());
}

// ---------------------------------------------------------------------------
// W6.6 P0: durable revocation intent, fail-closed restart and reclamation
// ---------------------------------------------------------------------------

/// A failed SQLite DELETE of a revoked archive grant must not resurrect the
/// archived body after a restart. The failed DELETE leaves the grants row and
/// commits the durable revocation intent; the restarted host loads it as a
/// fail-closed block while the legitimate reader (T3) still reads. Once the
/// obstruction is removed the next reconciliation reclaims the row and clears
/// the intent; a new root grant then gets a fresh row and reads again.
#[test]
fn failed_revoke_restart_fails_closed_preserves_other_readers_and_reclaims() {
    let db = temp_db("w6-restart-failed-revoke");
    cleanup(&db);
    let latest = "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos";
    let durable = |query: &str| -> HostConfig {
        let mut config = HostConfig::default();
        config.archive.path = Some(db.to_string_lossy().into_owned());
        config.archive.mode = Some(ArchiveMode::Durable);
        add_sql(&mut config, "source_latest", query);
        config.triggers = vec![
            plan_trigger(
                model_trigger(
                    "src",
                    vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
                ),
                0,
                "system",
                &[],
            ),
            plan_trigger(
                model_trigger(
                    "reader",
                    vec![
                        BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                        sql_block("source_latest"),
                    ],
                ),
                1,
                "system",
                &[],
            ),
            plan_trigger(
                model_trigger(
                    "other",
                    vec![
                        BlockSpec { kind: BlockKind::Text, text: "watch".to_owned(), ..Default::default() },
                        sql_block("source_latest"),
                    ],
                ),
                2,
                "system",
                &[],
            ),
        ];
        config
    };
    let (config1, resolved1) = HostConfig::check(
        &serde_json::to_string(&checkable(durable(latest))).unwrap(),
        NOW,
    )
    .expect("durable config resolves");
    let scripts1 = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("reader-before".to_owned()), completed()],
        vec![TransportEvent::TextDelta("other-before".to_owned()), completed()],
    ];
    let mut world = World::new(config1, scripts1, ProgramRegistry::new());
    let handles = world.register_planned(&resolved1.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let other = handles["T3"];
    world.host.allow_root(reader, source, "read").expect("T2 root Read");
    world.host.allow_root(other, source, "read").expect("T3 root Read");
    let initial = world.host.archive().head(Some(source)).expect("T1 initial head");
    let reader_head = head_of_own_branch(&world, reader);
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).unwrap_or(initial);
    world.deliver("reader");
    world.settle();
    let before = suffix_text(world.transport.requests().last().unwrap());
    assert!(before.contains("[sql] rows:") && before.contains("alpha"), "baseline reader reads alpha: {before}");
    world.deliver("other");
    world.settle();
    let before_other = suffix_text(world.transport.requests().last().unwrap());
    assert!(before_other.contains("alpha"), "baseline legitimate reader reads alpha: {before_other}");

    let location = world.host.archive().location().expect("durable location").to_owned();
    let admin = rusqlite::Connection::open(&location).unwrap();
    admin
        .execute_batch("CREATE TRIGGER w6_reject_acl_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;")
        .unwrap();
    let old_ids: Vec<i64> = admin
        .prepare("SELECT id FROM grants WHERE holder='T2' AND verb='read' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(old_ids.len(), 2, "T2 has the bootstrap Read and the T1 root Read: {old_ids:?}");
    let old_t1_read: i64 = admin
        .query_row(
            "SELECT id FROM grants WHERE holder='T2' AND verb='read' AND scope='branch' AND node=?1",
            [initial],
            |row| row.get(0),
        )
        .unwrap();
    world.host.withdraw_root(reader, source, "read");
    assert!(!world.host.harness().has(reader, source, "read"));
    assert!(
        !world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "same-host pending block closes T2's T1 Read"
    );
    assert!(
        world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(),
        "T2's independent own-branch Read is not part of the revoked root source"
    );
    assert!(
        world.host.archive().reaches(other, Ring::System, head, Verb::Read).unwrap(),
        "the never-revoked T3 root Read stays effective"
    );
    let who = Principal::new("T2", Ring::System, 0).unwrap();
    let peer = world.host.archive().open_connection().unwrap();
    assert!(!peer.may_read(&who, head).unwrap(), "the peer connection shares the pending block");
    let intents: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let stale: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(intents, 1, "the failed DELETE of T2's T1 Read committed a durable revocation intent");
    assert_eq!(stale, 2, "the forced failure leaves T2's own-branch and T1 read rows in SQLite");

    let raw = hyperreactor_kernel::history::Archive::open(&db).unwrap();
    assert!(
        !raw.authorized(&who, Verb::Read).unwrap().contains(&head),
        "even a raw Archive does not authorize a pending-revoked grant in cover/authorized"
    );
    let rows = raw
        .select_as(
            &who,
            "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = ?1 AND json_extract(body,'$.role')='assistant' ORDER BY pos",
            &[&head.to_string()],
        )
        .unwrap();
    assert!(!format!("{rows:?}").contains("alpha"), "a raw Archive cannot select rows through the revoked grant: {rows:?}");
    drop(raw);
    drop(peer);

    world.deliver("reader");
    world.settle();
    let during = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        (during.contains("[sql] empty") || during.contains("[sql] failed: not authorized"))
            && !during.contains("alpha")
            && !during.contains("[sql] rows:"),
        "blocked T2 sees no alpha: {during}"
    );
    world.deliver("other");
    world.settle();
    let other_during = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        other_during.contains("[sql] rows:") && other_during.contains("alpha"),
        "unrevoked T3 keeps reading while T2's revoke is pending: {other_during}"
    );
    drop(world);
    let stale_after_close: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    let intents_after_close: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(
        (stale_after_close, intents_after_close),
        (2, 1),
        "closing the host leaves the persisted rows and the one revoked intent"
    );

    let scripts2 = vec![
        vec![TransportEvent::TextDelta("reader-blocked-after-restart".to_owned()), completed()],
        vec![TransportEvent::TextDelta("other-after-restart".to_owned()), completed()],
        source_events_text(&["beta"]).remove(0),
        vec![TransportEvent::TextDelta("reader-restored".to_owned()), completed()],
    ];
    let (config2, resolved2) = HostConfig::check(
        &serde_json::to_string(&checkable(durable(latest))).unwrap(),
        NOW,
    )
    .expect("restart config resolves");
    let mut world2 = World::new(config2, scripts2, ProgramRegistry::new());
    let handles2 = world2.register_planned(&resolved2.triggers);
    let source2 = handles2["T1"];
    let reader2 = handles2["T2"];
    assert!(!world2.host.harness().has(reader2, source2, "read"), "a fresh Harness has no T2 Read");
    assert!(
        world2.host.archive().reaches(reader2, Ring::System, reader_head, Verb::Read).unwrap(),
        "T2's unrevoked old own-branch Read survives the restart; only the revoked grant stays closed"
    );
    world2.deliver("reader");
    world2.settle();
    let restarted = suffix_text(world2.transport.requests().last().unwrap());
    assert!(
        (restarted.contains("[sql] empty") || restarted.contains("[sql] failed: not authorized"))
            && !restarted.contains("alpha")
            && !restarted.contains("[sql] rows:"),
        "the restarted host must not resurrect alpha through the persisted grants row: {restarted}"
    );
    world2.deliver("other");
    world2.settle();
    let restarted_other = suffix_text(world2.transport.requests().last().unwrap());
    assert!(
        restarted_other.contains("alpha") && restarted_other.contains("[sql] rows:"),
        "an unrevoked legal reader still reads after restart: {restarted_other}"
    );
    assert!(
        !world2.host.archive().reaches(reader2, Ring::System, head, Verb::Read).unwrap(),
        "restarted host still blocks the revoked inflight row"
    );
    let still_intents: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(still_intents, 1, "the obstruction is still installed; the intent stays");

    admin.execute_batch("DROP TRIGGER w6_reject_acl_delete;").unwrap();
    world2.host.step(world2.now + 1_000_000);
    let intents_after_reclaim: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let remaining_t2_reads: Vec<i64> = admin
        .prepare("SELECT id FROM grants WHERE holder='T2' AND verb='read' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(intents_after_reclaim, 0, "successful reclaim clears the durable intents");
    assert!(
        remaining_t2_reads.iter().all(|id| *id != old_t1_read),
        "the old T2 T1 read row is reclaimed, not ignored: remaining={remaining_t2_reads:?} old_t1_read={old_t1_read}"
    );
    assert!(
        !world2.host.archive().reaches(reader2, Ring::System, head, Verb::Read).unwrap(),
        "a successful revoke is not undone by reclamation"
    );

    world2.deliver("src");
    world2.settle();
    let new_head = world2.host.archive().head(Some(source2)).expect("new T1 head");
    world2.host.allow_root(reader2, source2, "read").expect("fresh root Read after reclamation");
    assert!(
        world2.host.archive().reaches(reader2, Ring::System, new_head, Verb::Read).unwrap(),
        "a new legitimate root grant opens T1's new branch"
    );
    let new_ids: Vec<i64> = admin
        .prepare("SELECT id FROM grants WHERE holder='T2' AND verb='read' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        new_ids.iter().any(|id| !old_ids.contains(id)),
        "the fresh root grant is a new grant row, not one of the revoked ids: new={new_ids:?} old={old_ids:?}"
    );
    world2.deliver("reader");
    world2.settle();
    let restored = suffix_text(world2.transport.requests().last().unwrap());
    assert!(
        restored.contains("[sql] rows:") && restored.contains("beta") && !restored.contains("alpha"),
        "the reauthorized reader reads the new T1 body: {restored}"
    );
    assert!(world2.refusals().is_empty(), "no grant/revoke was refused: {:?}", world2.refusals());
    drop(admin);
    drop(world2);
    cleanup(&db);
}

/// Failed deletion of one dynamic use-level grant must not turn into a
/// holder-wide blackout, and the re-grant must get a fresh row identity:
/// - T2's independent own-branch Read and the manager's own root Read remain;
/// - the revoked dynamic row is durably marked and contributes nothing;
/// - a new root grant while the old row is still stuck gets a new id and
///   works as a new source; revoking it fails again and the old source does
///   not revive; after the obstruction is removed both rows are reclaimed and
///   a final legitimate grant restores T1 reads.
#[test]
fn failed_dynamic_revoke_blocks_only_its_grant_and_regrant_never_revives_it() {
    let latest = "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos";
    let mut config = HostConfig::default();
    add_sql(&mut config, "source_latest", latest);
    config.triggers = vec![
        plan_trigger(
            model_trigger(
                "src",
                vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
            ),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "mgr",
                vec![BlockSpec { kind: BlockKind::Text, text: "manage".to_owned(), ..Default::default() }],
            ),
            2,
            "system",
            &[],
        ),
    ];
    let tg = |cmd: &str| {
        vec![
            call("c", "tg", &format!(r#"{{"cmd":"{cmd}"}}"#)),
            completed(),
        ]
    };
    let scripts = vec![
        source_events_text(&["alpha"]).remove(0),
        tg("grant T2 T1 read"),
        vec![TransportEvent::TextDelta("before-revoke".to_owned()), completed()],
        tg("revoke T2 T1 read"),
        vec![TransportEvent::TextDelta("after-failed-revoke".to_owned()), completed()],
        vec![TransportEvent::TextDelta("after-new-root-grant".to_owned()), completed()],
        vec![TransportEvent::TextDelta("after-new-root-revoked".to_owned()), completed()],
        vec![TransportEvent::TextDelta("after-reclaim-and-final-grant".to_owned()), completed()],
    ];
    let (config, resolved) = HostConfig::check(
        &serde_json::to_string(&checkable(config)).unwrap(),
        NOW,
    )
    .expect("dynamic ACL config resolves");
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let mgr = handles["T3"];
    world.host.allow_root(mgr, source, "@read").expect("manage root Read for T3");
    let t1_branch_root = world.host.archive().head(Some(source)).expect("T1 initial head");
    let reader_head = head_of_own_branch(&world, reader);
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).expect("T1 head after alpha");
    world.deliver("mgr");
    world.settle();
    assert!(world.host.harness().has(reader, source, "read"), "T3's tg grant is live: {:?}", world.refusals());
    assert!(world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap());
    world.deliver("reader");
    world.settle();
    let before = suffix_text(world.transport.requests().last().unwrap());
    assert!(before.contains("[sql] rows:") && before.contains("alpha"), "baseline: {before}");
    assert!(
        world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(),
        "T2's own-branch bootstrap Read is live"
    );

    let location = world.host.archive().location().expect("archive location").to_owned();
    let admin = rusqlite::Connection::open(&location).unwrap();
    admin
        .execute_batch("CREATE TRIGGER w6_reject_acl_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;")
        .unwrap();
    let old_ids: Vec<i64> = admin
        .prepare("SELECT id FROM grants WHERE holder='T2' AND verb='read' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let dynamic_id: i64 = admin
        .query_row(
            "SELECT id FROM grants WHERE holder='T2' AND verb='read' AND scope='branch' AND node=?1",
            [t1_branch_root],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(old_ids.len(), 2, "T2 has own-branch Read + the dynamic T1 Read: {old_ids:?}");

    world.deliver("mgr");
    world.settle();
    assert!(!world.host.harness().has(reader, source, "read"), "the Harness revoked T3's use grant: {:?}", world.refusals());
    assert!(
        !world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "the pending-revoked dynamic grant no longer reaches T1"
    );
    assert!(
        world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(),
        "the failed DELETE must not silently close T2's independent own-branch Read"
    );
    assert!(
        world.host.archive().reaches(mgr, Ring::System, head, Verb::Read).unwrap(),
        "the manager's unrelated root Read stays effective"
    );
    let who = Principal::new("T2", Ring::System, 0).unwrap();
    let raw = hyperreactor_kernel::history::Archive::open(&location).unwrap();
    assert!(
        !raw.authorized(&who, Verb::Read).unwrap().contains(&head),
        "the durable intent blocks the revoked branch even on a raw connection"
    );
    let rows = raw
        .select_as(
            &who,
            "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = ?1 AND json_extract(body,'$.role')='assistant' ORDER BY pos",
            &[&head.to_string()],
        )
        .unwrap();
    assert!(!format!("{rows:?}").contains("alpha"), "a raw connection cannot select alpha through the revoked dynamic grant: {rows:?}");
    assert!(
        raw.authorized(&who, Verb::Read).unwrap().contains(&reader_head),
        "the raw connection still authorizes T2's unrevoked own branch"
    );
    drop(raw);
    let intents_now: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let rows_now: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(intents_now, 1, "only the failed dynamic grant has a durable intent");
    assert_eq!(rows_now, old_ids.len() as i64, "the failed revoke left the SQLite rows untouched (no false success)");
    world.deliver("reader");
    world.settle();
    let blocked = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        (blocked.contains("[sql] empty") || blocked.contains("[sql] failed: not authorized"))
            && !blocked.contains("alpha")
            && !blocked.contains("[sql] rows:"),
        "T2 sees no alpha after the failed revoke: {blocked}"
    );

    // A fresh root grant while the old row is still obstructed gets a new row
    // id and opens a new source without reviving the old one.
    world.host.allow_root(reader, source, "read").expect("fresh root Read while the old row is pending");
    let fresh_root_id: i64 = admin
        .query_row(
            "SELECT max(id) FROM grants WHERE holder='T2' AND verb='read' AND node=?1",
            [t1_branch_root],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        fresh_root_id != dynamic_id && !old_ids.contains(&fresh_root_id),
        "the fresh root grant is a new row, not the revoked dynamic row: dynamic={dynamic_id} fresh={fresh_root_id} old={old_ids:?}"
    );
    assert!(
        world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "the fresh root source reads T1 again"
    );
    assert!(world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap());
    world.deliver("reader");
    world.settle();
    let after_root = suffix_text(world.transport.requests().last().unwrap());
    assert!(after_root.contains("[sql] rows:") && after_root.contains("alpha"), "fresh root source reads alpha: {after_root}");

    world.host.withdraw_root(reader, source, "read");
    assert!(!world.host.harness().has(reader, source, "read"));
    assert!(
        !world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "revoking the fresh root closes T1 again; the old source does not revive"
    );
    assert!(
        world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(),
        "the own-branch bootstrap Read survives both failed DELETEs"
    );
    let intents_two: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(intents_two, 2, "both revoked rows have durable intents: {intents_two}");
    world.deliver("reader");
    world.settle();
    let after_second = suffix_text(world.transport.requests().last().unwrap());
    assert!(
        (after_second.contains("[sql] empty") || after_second.contains("[sql] failed: not authorized"))
            && !after_second.contains("alpha")
            && !after_second.contains("[sql] rows:"),
        "the second failed revoke also blocks T1 rows: {after_second}"
    );

    admin.execute_batch("DROP TRIGGER w6_reject_acl_delete;").unwrap();
    world.host.step(world.now + 1_000_000);
    let intents_zero: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(intents_zero, 0, "reclamation clears both durable intents");
    let rows_after: Vec<(i64, i64)> = admin
        .prepare("SELECT id,node FROM grants WHERE holder='T2' AND verb='read' ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows_after.len(), 1, "only the unrevoked own-branch Read remains: {rows_after:?}");
    assert!(
        rows_after.iter().all(|(id, _)| *id != dynamic_id && *id != fresh_root_id),
        "both revoked rows are reclaimed, not merely ignored: remaining={rows_after:?} dynamic={dynamic_id} fresh={fresh_root_id}"
    );
    assert_eq!(rows_after[0].0, old_ids[0], "the surviving row is the unrevoked own-branch Read");
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap());
    assert!(world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap());

    world.host.allow_root(reader, source, "read").expect("final root Read");
    assert!(
        world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "a new grant after reclamation restores archive Read"
    );
    world.deliver("reader");
    world.settle();
    let restored = suffix_text(world.transport.requests().last().unwrap());
    assert!(restored.contains("[sql] rows:") && restored.contains("alpha"), "restored reader reads alpha: {restored}");
    assert!(world.refusals().is_empty(), "the grant/revoke commands were not refused: {:?}", world.refusals());
    drop(admin);
    drop(world);
}

/// Child half of the abrupt-crash regression: reaches the forced failed
/// DELETE, verifies the durable intent is already committed, writes a
/// marker and calls process::abort() without dropping the Host.
#[test]
fn failed_revoke_abrupt_crash_child() {
    let Ok(db_text) = std::env::var("HR_W6_REVOKE_CRASH_DB") else {
        return;
    };
    let marker = std::env::var("HR_W6_REVOKE_CRASH_MARKER").expect("crash marker path");
    let db = PathBuf::from(db_text);
    let latest = "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos";
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    config.archive.mode = Some(ArchiveMode::Durable);
    add_sql(&mut config, "source_latest", latest);
    config.triggers = vec![
        plan_trigger(
            model_trigger(
                "src",
                vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
            ),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
    ];
    let (config, resolved) = HostConfig::check(
        &serde_json::to_string(&checkable(config)).unwrap(),
        NOW,
    )
    .expect("child config resolves");
    let scripts = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("before-crash".to_owned()), completed()],
    ];
    let mut world = World::new(config, scripts, ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    world.host.allow_root(reader, source, "read").expect("root Read for child T2");
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).unwrap();
    world.deliver("reader");
    world.settle();
    let before = suffix_text(world.transport.requests().last().unwrap());
    assert!(before.contains("[sql] rows:") && before.contains("alpha"), "child baseline reads alpha: {before}");
    let location = world.host.archive().location().expect("durable location").to_owned();
    let admin = rusqlite::Connection::open(&location).expect("child admin connection");
    admin
        .execute_batch("CREATE TRIGGER w6_reject_acl_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;")
        .expect("install forced-delete-failure trigger");
    let rows_before: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    world.host.withdraw_root(reader, source, "read");
    let harness_read = world.host.harness().has(reader, source, "read");
    let archive_read = world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap();
    let rows_after: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    let intents: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert!(!harness_read && !archive_read, "child observed the failed-revoke block: harness={harness_read} archive={archive_read}");
    assert_eq!(rows_before, rows_after, "child SQLite row still present after forced failure");
    assert!(intents >= 1, "child committed the durable revocation intent before aborting");
    std::fs::write(
        &marker,
        format!("head={head} rows_before={rows_before} rows_after={rows_after} intents={intents}"),
    )
    .expect("write crash marker");
    std::process::abort();
}

/// Abrupt process crash after the failed revoke: the durable intent survives
/// (no Drop ran), the independent raw Archive's read surface already denies
/// the revoked grant, and a fresh Host on the durable file fails closed.
/// Removing the obstruction lets that restarted Host reclaim the row.
#[test]
fn failed_revoke_abrupt_crash_does_not_resurrect_and_restart_reclaims() {
    let db = temp_db("w6-failed-revoke-abrupt-crash");
    let marker = db.with_extension("marker");
    cleanup(&db);
    let _ = std::fs::remove_file(&marker);
    let exe = std::env::current_exe().expect("current w6_context test executable");
    let output = std::process::Command::new(&exe)
        .arg("--exact")
        .arg("failed_revoke_abrupt_crash_child")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env("HR_W6_REVOKE_CRASH_DB", &db)
        .env("HR_W6_REVOKE_CRASH_MARKER", &marker)
        .output()
        .expect("spawn crash child");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "crash child must abort, not return normally; stdout={stdout} stderr={stderr}");
    let marker_text = std::fs::read_to_string(&marker)
        .unwrap_or_else(|error| panic!("crash child did not reach the failed revoke: {error}; stdout={stdout} stderr={stderr}"));
    let head: i64 = marker_text
        .split_whitespace()
        .find_map(|part| part.strip_prefix("head="))
        .and_then(|value| value.parse().ok())
        .expect("head id in crash marker");

    let raw = rusqlite::Connection::open(&db).expect("durable archive openable after crash");
    let stale_read_rows: i64 = raw
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    let intents_after_crash: i64 = raw.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert!(stale_read_rows >= 1, "the forced failure left the persisted read row readable: {stale_read_rows}");
    assert!(intents_after_crash >= 1, "the durable intent survived abort: {intents_after_crash}");
    let who = Principal::new("T2", Ring::System, 0).unwrap();
    let independent = hyperreactor_kernel::history::Archive::open(&db).expect("independent raw Archive");
    assert!(
        !independent.authorized(&who, Verb::Read).unwrap().contains(&head),
        "a raw Archive opened after the crash denies the revoked grant in cover/authorized"
    );
    let raw_rows = independent
        .select_as(
            &who,
            "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = ?1 AND json_extract(body,'$.role')='assistant' ORDER BY pos",
            &[&head.to_string()],
        )
        .unwrap();
    assert!(!format!("{raw_rows:?}").contains("alpha"), "no raw select after crash through the revoked grant: {raw_rows:?}");
    drop(independent);
    drop(raw);

    let latest = "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos";
    let mut config2 = HostConfig::default();
    config2.archive.path = Some(db.to_string_lossy().into_owned());
    config2.archive.mode = Some(ArchiveMode::Durable);
    add_sql(&mut config2, "source_latest", latest);
    config2.triggers = vec![
        plan_trigger(
            model_trigger(
                "src",
                vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
            ),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![
                    BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                    sql_block("source_latest"),
                ],
            ),
            1,
            "system",
            &[],
        ),
    ];
    let (config2, resolved2) = HostConfig::check(
        &serde_json::to_string(&checkable(config2)).unwrap(),
        NOW,
    )
    .expect("restart config resolves");
    let scripts2 = vec![vec![TransportEvent::TextDelta("after-crash-restart".to_owned()), completed()]];
    let mut world2 = World::new(config2, scripts2, ProgramRegistry::new());
    let handles2 = world2.register_planned(&resolved2.triggers);
    let source2 = handles2["T1"];
    let reader2 = handles2["T2"];
    assert!(!world2.host.harness().has(reader2, source2, "read"), "fresh Harness has no read grant");
    world2.deliver("reader");
    world2.settle();
    let restart_suffix = suffix_text(world2.transport.requests().last().unwrap());
    assert!(
        (restart_suffix.contains("[sql] empty") || restart_suffix.contains("[sql] failed: not authorized"))
            && !restart_suffix.contains("alpha")
            && !restart_suffix.contains("[sql] rows:"),
        "after an abrupt crash the restarted host must not resurrect alpha: {restart_suffix}"
    );

    let admin = rusqlite::Connection::open(&db).expect("admin connection after restart");
    let still_pending: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(still_pending, intents_after_crash, "the obstruction is still installed, so the intent stays");
    admin.execute_batch("DROP TRIGGER w6_reject_acl_delete;").unwrap();
    world2.host.step(world2.now + 1_000_000);
    let cleared: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(cleared, 0, "the restarted host reclaims the row and clears the durable intent");
    assert!(
        !world2.host.archive().reaches(reader2, Ring::System, head, Verb::Read).unwrap(),
        "reclaiming the revoked row does not re-authorize it"
    );
    drop(admin);
    drop(world2);
    let _ = std::fs::remove_file(&marker);
    cleanup(&db);
}

// ---------------------------------------------------------------------------
// W6.6 r2: sidecar revocation intent survives a busy main database write lock
// ---------------------------------------------------------------------------

fn w6_journal_entries(location: &str) -> Vec<Value> {
    let path = format!("{location}.revocations");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let parsed: Value = serde_json::from_str(&text).expect("revocation journal is valid JSON");
    parsed["entries"].as_array().cloned().unwrap_or_default()
}

/// R1: another connection holds BEGIN IMMEDIATE beyond SQLite's busy_timeout.
/// The revocation transaction cannot start (main grant_revocations stays 0
/// and the old rows stay), but the sidecar journal was fsync'ed BEFORE the
/// transaction attempt. Rollback + immediate drop, no Host retry; the fresh
/// Host loads the sidecar, keeps the old T1 node closed, reclaims when the
/// database is available and clears the intents. A fresh root grant then
/// reads the new T1 body.
#[test]
fn busy_write_lock_revoke_sidecar_survives_restart_and_reclaims() {
    let db = temp_db("w6-busy-lock-sidecar");
    cleanup(&db);
    let journal = format!("{}.revocations", db.display());
    let _ = std::fs::remove_file(&journal);
    let latest = "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos";
    let durable = |query: &str| -> HostConfig {
        let mut config = HostConfig::default();
        config.archive.path = Some(db.to_string_lossy().into_owned());
        config.archive.mode = Some(ArchiveMode::Durable);
        add_sql(&mut config, "source_latest", query);
        config.triggers = vec![
            plan_trigger(
                model_trigger(
                    "src",
                    vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
                ),
                0,
                "system",
                &[],
            ),
            plan_trigger(
                model_trigger(
                    "reader",
                    vec![
                        BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                        sql_block("source_latest"),
                    ],
                ),
                1,
                "system",
                &[],
            ),
        ];
        config
    };
    let (config1, resolved1) = HostConfig::check(
        &serde_json::to_string(&checkable(durable(latest))).unwrap(),
        NOW,
    )
    .expect("durable config resolves");
    let scripts1 = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("before-busy".to_owned()), completed()],
    ];
    let mut world = World::new(config1, scripts1, ProgramRegistry::new());
    let handles = world.register_planned(&resolved1.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    world.host.allow_root(reader, source, "read").expect("T2 root Read");
    let initial = world.host.archive().head(Some(source)).expect("T1 initial head");
    let reader_head = head_of_own_branch(&world, reader);
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).expect("T1 head after alpha");
    world.deliver("reader");
    world.settle();
    let before = suffix_text(world.transport.requests().last().unwrap());
    assert!(before.contains("[sql] rows:") && before.contains("alpha"), "baseline: {before}");

    let location = world.host.archive().location().expect("durable location").to_owned();
    let admin = rusqlite::Connection::open(&location).unwrap();
    let old_t1_read: i64 = admin
        .query_row(
            "SELECT id FROM grants WHERE holder='T2' AND verb='read' AND scope='branch' AND node=?1",
            [initial],
            |row| row.get(0),
        )
        .unwrap();
    admin.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let started = Instant::now();
    world.host.withdraw_root(reader, source, "read");
    let elapsed = started.elapsed();
    assert!(!world.host.harness().has(reader, source, "read"));
    assert!(
        !world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(),
        "same-host pending id closes T1 while the main transaction is busy"
    );
    assert!(
        world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(),
        "the unrevoked own-branch Read stays effective"
    );
    let main_intents: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let read_rows: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(main_intents, 0, "the busy main transaction never started, so the main table has no intent");
    assert_eq!(read_rows, 2, "the old grants rows remain in SQLite");
    let entries = w6_journal_entries(&location);
    assert_eq!(entries.len(), 1, "the sidecar journal persisted the intent before the busy transaction: {entries:?}");
    assert_eq!(entries[0]["grant_id"], json!(old_t1_read));
    assert_eq!(entries[0]["holder"], json!("T2"));
    assert_eq!(entries[0]["verb"], json!("read"));
    assert_eq!(entries[0]["root"], json!(true));
    println!("W6_BUSY_SIDECAR elapsed_ms={} main_intents={main_intents} rows={read_rows} journal={entries:?}", elapsed.as_millis());

    admin.execute_batch("ROLLBACK;").unwrap();
    drop(admin);
    // Simulate a crash: no Host entry runs after the lock is released.
    drop(world);
    let raw = rusqlite::Connection::open(&db).unwrap();
    let raw_intents: i64 = raw.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let raw_rows: i64 = raw
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    assert_eq!((raw_intents, raw_rows), (0, 2), "main DB unchanged after busy rollback");
    assert_eq!(w6_journal_entries(&location).len(), 1, "sidecar intent survives the close/crash");
    drop(raw);

    let scripts2 = vec![
        vec![TransportEvent::TextDelta("reader-after-restart".to_owned()), completed()],
        source_events_text(&["beta"]).remove(0),
        vec![TransportEvent::TextDelta("reader-restored".to_owned()), completed()],
    ];
    let (config2, resolved2) = HostConfig::check(
        &serde_json::to_string(&checkable(durable(latest))).unwrap(),
        NOW,
    )
    .expect("restart config resolves");
    let mut world2 = World::new(config2, scripts2, ProgramRegistry::new());
    let handles2 = world2.register_planned(&resolved2.triggers);
    let source2 = handles2["T1"];
    let reader2 = handles2["T2"];
    assert!(!world2.host.harness().has(reader2, source2, "read"), "fresh Harness has no old read grant");
    // The restart's startup recovery retries the recorded intent and reclaims
    // the old row now that the write lock is gone.
    let reclaimed = rusqlite::Connection::open(&db).unwrap();
    let reclaimed_intents: i64 = reclaimed.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let old_row: i64 = reclaimed
        .query_row(
            "SELECT count(*) FROM grants WHERE id=?1 AND holder='T2' AND verb='read' AND node=?2",
            [old_t1_read, initial],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reclaimed_intents, 0, "startup retry clears the main intents after reclaim");
    assert_eq!(old_row, 0, "the old T1 read row is reclaimed after the lock is gone (a new bootstrap row may reuse the integer id)");
    drop(reclaimed);
    assert!(w6_journal_entries(&location).is_empty(), "reclaim clears the sidecar entries");
    assert!(!world2.host.archive().reaches(reader2, Ring::System, head, Verb::Read).unwrap());
    world2.deliver("reader");
    world2.settle();
    let restart = suffix_text(world2.transport.requests().last().unwrap());
    assert!(
        (restart.contains("[sql] empty") || restart.contains("[sql] failed: not authorized"))
            && !restart.contains("alpha")
            && !restart.contains("[sql] rows:"),
        "after the busy-lock revoke the restarted Host sees no alpha: {restart}"
    );
    world2.deliver("src");
    world2.settle();
    let new_head = world2.host.archive().head(Some(source2)).expect("new T1 head");
    world2.host.allow_root(reader2, source2, "read").expect("fresh root Read after reclaim");
    assert!(world2.host.archive().reaches(reader2, Ring::System, new_head, Verb::Read).unwrap());
    world2.deliver("reader");
    world2.settle();
    let restored = suffix_text(world2.transport.requests().last().unwrap());
    assert!(restored.contains("[sql] rows:") && restored.contains("beta") && !restored.contains("alpha"), "reauthorized reader reads beta: {restored}");
    drop(world2);
    let _ = std::fs::remove_file(&journal);
    cleanup(&db);
}

/// R1 fail-closed proof: keep a BEFORE DELETE obstruction installed across the
/// restart so startup recovery cannot delete the rows yet. The sidecar intent
/// alone must block the fresh Host (fresh Harness has no Read): SQL must be
/// empty even though the old grants row remains and the new main transaction
/// also had to fail. Dropping the obstruction and stepping reclaims it and
/// clears both intent stores.
#[test]
fn busy_write_lock_sidecar_fails_closed_while_obstructed_then_reclaims() {
    let db = temp_db("w6-busy-lock-obstructed");
    cleanup(&db);
    let journal = format!("{}.revocations", db.display());
    let _ = std::fs::remove_file(&journal);
    let latest = "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = (SELECT max(id) FROM checkpoints WHERE trigger_id='T1') AND json_extract(body,'$.role')='assistant' ORDER BY pos";
    let durable = |query: &str| -> HostConfig {
        let mut config = HostConfig::default();
        config.archive.path = Some(db.to_string_lossy().into_owned());
        config.archive.mode = Some(ArchiveMode::Durable);
        add_sql(&mut config, "source_latest", query);
        config.triggers = vec![
            plan_trigger(
                model_trigger(
                    "src",
                    vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
                ),
                0,
                "system",
                &[],
            ),
            plan_trigger(
                model_trigger(
                    "reader",
                    vec![
                        BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() },
                        sql_block("source_latest"),
                    ],
                ),
                1,
                "system",
                &[],
            ),
        ];
        config
    };
    let (config1, resolved1) = HostConfig::check(
        &serde_json::to_string(&checkable(durable(latest))).unwrap(),
        NOW,
    )
    .expect("durable config resolves");
    let scripts1 = vec![
        source_events_text(&["alpha"]).remove(0),
        vec![TransportEvent::TextDelta("before-busy-obstructed".to_owned()), completed()],
    ];
    let mut world = World::new(config1, scripts1, ProgramRegistry::new());
    let handles = world.register_planned(&resolved1.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    world.host.allow_root(reader, source, "read").expect("T2 root Read");
    let initial = world.host.archive().head(Some(source)).expect("T1 initial head");
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).expect("T1 head after alpha");
    world.deliver("reader");
    world.settle();
    assert!(suffix_text(world.transport.requests().last().unwrap()).contains("alpha"));
    let location = world.host.archive().location().expect("durable location").to_owned();
    let admin = rusqlite::Connection::open(&location).unwrap();
    let old_t1_read: i64 = admin
        .query_row(
            "SELECT id FROM grants WHERE holder='T2' AND verb='read' AND scope='branch' AND node=?1",
            [initial],
            |row| row.get(0),
        )
        .unwrap();
    admin
        .execute_batch("CREATE TRIGGER w6_reject_acl_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;")
        .unwrap();
    admin.execute_batch("BEGIN IMMEDIATE;").unwrap();
    let started = Instant::now();
    world.host.withdraw_root(reader, source, "read");
    let elapsed = started.elapsed();
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap());
    let while_locked: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(while_locked, 0, "main intent table unavailable while the lock is held");
    assert_eq!(w6_journal_entries(&location).len(), 1, "sidecar recorded the intent under the write lock");
    admin.execute_batch("ROLLBACK;").unwrap();
    drop(admin);
    drop(world);

    let scripts2 = vec![
        vec![TransportEvent::TextDelta("blocked-after-restart".to_owned()), completed()],
        source_events_text(&["beta"]).remove(0),
        vec![TransportEvent::TextDelta("restored-after-retry".to_owned()), completed()],
    ];
    let (config2, resolved2) = HostConfig::check(
        &serde_json::to_string(&checkable(durable(latest))).unwrap(),
        NOW,
    )
    .expect("restart config resolves");
    let mut world2 = World::new(config2, scripts2, ProgramRegistry::new());
    let handles2 = world2.register_planned(&resolved2.triggers);
    let source2 = handles2["T1"];
    let reader2 = handles2["T2"];
    assert!(!world2.host.harness().has(reader2, source2, "read"), "fresh Harness has no old read grant");
    let admin2 = rusqlite::Connection::open(&db).unwrap();
    let retry_intents: i64 = admin2.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let still_rows: i64 = admin2.query_row("SELECT count(*) FROM grants WHERE id=?1", [old_t1_read], |row| row.get(0)).unwrap();
    assert_eq!(retry_intents, 1, "startup retry transaction started and persisted its main intent, but DELETE was obstructed");
    assert_eq!(still_rows, 1, "the old grants row is still physically present");
    assert_eq!(w6_journal_entries(&location).len(), 1, "the sidecar entry also stays while reclamation is obstructed");
    let raw = hyperreactor_kernel::history::Archive::open(&db).unwrap();
    let who = Principal::new("T2", Ring::System, 0).unwrap();
    assert!(!raw.authorized(&who, Verb::Read).unwrap().contains(&head), "a raw Archive's cover/authorized excludes the sidecar-blocked T1 branch");
    drop(raw);
    world2.deliver("reader");
    world2.settle();
    let blocked = suffix_text(world2.transport.requests().last().unwrap());
    assert!(
        (blocked.contains("[sql] empty") || blocked.contains("[sql] failed: not authorized"))
            && !blocked.contains("alpha")
            && !blocked.contains("[sql] rows:"),
        "the sidecar intent blocks the fresh Host even while the old row is still present: {blocked}"
    );
    println!("W6_BUSY_SIDECAR_OBSTRUCTED elapsed_ms={} main_intents={retry_intents} rows_present={still_rows}", elapsed.as_millis());

    admin2.execute_batch("DROP TRIGGER w6_reject_acl_delete;").unwrap();
    world2.host.step(world2.now + 1_000_000);
    let after_intents: i64 = admin2.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    let after_rows: i64 = admin2
        .query_row(
            "SELECT count(*) FROM grants WHERE id=?1 AND holder='T2' AND verb='read' AND node=?2",
            [old_t1_read, initial],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(after_intents, 0, "successful reclaim clears the main intent table");
    assert_eq!(after_rows, 0, "successful reclaim deletes the old grants row (a new bootstrap row may reuse the integer id)");
    assert!(w6_journal_entries(&location).is_empty(), "successful reclaim clears the sidecar journal entries");
    assert!(!world2.host.archive().reaches(reader2, Ring::System, head, Verb::Read).unwrap());
    world2.deliver("src");
    world2.settle();
    let new_head = world2.host.archive().head(Some(source2)).expect("new T1 head");
    world2.host.allow_root(reader2, source2, "read").expect("fresh root Read after reclaim");
    assert!(world2.host.archive().reaches(reader2, Ring::System, new_head, Verb::Read).unwrap());
    world2.deliver("reader");
    world2.settle();
    let restored = suffix_text(world2.transport.requests().last().unwrap());
    assert!(restored.contains("[sql] rows:") && restored.contains("beta") && !restored.contains("alpha"), "restored reader reads beta: {restored}");
    drop(admin2);
    drop(world2);
    let _ = std::fs::remove_file(&journal);
    cleanup(&db);
}

/// R2: the public ArchiveHost revoke helpers (revoke_grant_id,
/// revoke_grant_ids, revoke_reads_for) now use the durable intent path. A
/// failed DELETE is reported as an error or as zero removed rows, leaves the
/// sidecar intent, blocks the revoked grant in memory, and later retry after
/// the obstruction is gone reclaims the rows and clears both intent stores.
#[test]
fn public_archivehost_revoke_helpers_use_durable_intent() {
    let db = temp_db("w6-public-revoke-helpers");
    cleanup(&db);
    let journal = format!("{}.revocations", db.display());
    let _ = std::fs::remove_file(&journal);
    let mut config = HostConfig::default();
    config.archive.path = Some(db.to_string_lossy().into_owned());
    config.archive.mode = Some(ArchiveMode::Durable);
    config.triggers = vec![
        plan_trigger(
            model_trigger(
                "src",
                vec![BlockSpec { kind: BlockKind::Text, text: "source".to_owned(), ..Default::default() }],
            ),
            0,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "reader",
                vec![BlockSpec { kind: BlockKind::Text, text: "react".to_owned(), ..Default::default() }],
            ),
            1,
            "system",
            &[],
        ),
        plan_trigger(
            model_trigger(
                "other",
                vec![BlockSpec { kind: BlockKind::Text, text: "watch".to_owned(), ..Default::default() }],
            ),
            2,
            "system",
            &[],
        ),
    ];
    let (config, resolved) = HostConfig::check(
        &serde_json::to_string(&checkable(config)).unwrap(),
        NOW,
    )
    .expect("durable helper config resolves");
    let mut world = World::new(config, vec![source_events_text(&["alpha"]).remove(0)], ProgramRegistry::new());
    let handles = world.register_planned(&resolved.triggers);
    let source = handles["T1"];
    let reader = handles["T2"];
    let other = handles["T3"];
    world.host.allow_root(reader, source, "read").expect("T2 root Read");
    world.host.allow_root(other, source, "read").expect("T3 root Read");
    let initial = world.host.archive().head(Some(source)).expect("T1 initial head");
    let reader_head = head_of_own_branch(&world, reader);
    world.deliver("src");
    world.settle();
    let head = world.host.archive().head(Some(source)).expect("T1 head after alpha");
    let location = world.host.archive().location().expect("durable location").to_owned();
    let admin = rusqlite::Connection::open(&location).unwrap();
    let root_read = |holder: &str| -> i64 {
        admin
            .query_row(
                "SELECT id FROM grants WHERE holder=?1 AND verb='read' AND scope='branch' AND node=?2",
                rusqlite::params![holder, initial],
                |row| row.get(0),
            )
            .unwrap()
    };
    let install = || {
        admin
            .execute_batch("CREATE TRIGGER w6_reject_acl_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;")
            .unwrap();
    };
    let drop_trigger = || {
        admin.execute_batch("DROP TRIGGER w6_reject_acl_delete;").unwrap();
    };

    // 1. revoke_grant_id: Err on the obstructed DELETE, sidecar + main intent kept.
    let t2_root = root_read("T2");
    install();
    let result = world.host.archive_mut().revoke_grant_id(t2_root);
    assert!(result.is_err(), "revoke_grant_id must not report success on a failed DELETE: {result:?}");
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "failed helper call blocks the revoked T1 grant in memory");
    assert!(world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(), "the unrevoked own-branch Read remains");
    assert!(world.host.archive().reaches(other, Ring::System, head, Verb::Read).unwrap(), "the other reader is unaffected");
    let entries = w6_journal_entries(&location);
    assert_eq!(entries.len(), 1, "revoke_grant_id wrote the sidecar intent: {entries:?}");
    assert_eq!(entries[0]["grant_id"], json!(t2_root));
    let main_count: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(main_count, 1, "the started transaction also persisted the main intent");
    drop_trigger();
    let retried = world.host.archive_mut().revoke_grant_id(t2_root).expect("retry after obstruction is gone");
    assert!(retried, "retry deletes the row and reports true");
    assert!(w6_journal_entries(&location).is_empty(), "retry clears the sidecar");
    let main_count: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(main_count, 0, "retry clears the main intent table");
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "the reclaimed grant stays closed");

    // 2. revoke_grant_ids: mixed batch counts only the rows actually removed.
    world.host.allow_root(reader, source, "read").expect("fresh T2 root Read");
    let t2_fresh = root_read("T2");
    assert_ne!(t2_fresh, t2_root, "a fresh root grant gets a new row id");
    let t3_root = root_read("T3");
    install();
    let removed = world.host.archive_mut().revoke_grant_ids(&[t2_fresh, t3_root]);
    assert_eq!(removed, 1, "only T3's deletable row counts as removed; the failed T2 delete is not success");
    assert!(!world.host.archive().reaches(other, Ring::System, head, Verb::Read).unwrap(), "T3's Read is closed");
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap(), "T2's fresh Read is blocked after its failed delete");
    let entries = w6_journal_entries(&location);
    assert_eq!(entries.len(), 1, "only the failed T2 id remains in the sidecar: {entries:?}");
    assert_eq!(entries[0]["grant_id"], json!(t2_fresh));
    drop_trigger();
    let removed_retry = world.host.archive_mut().revoke_grant_ids(&[t2_fresh]);
    assert_eq!(removed_retry, 1, "retry removes the failed T2 row");
    assert!(w6_journal_entries(&location).is_empty(), "retry clears the sidecar after the batch failure");

    // 3. revoke_reads_for: every T2 Read (own-branch + fresh root) fails while
    //    obstructed, so zero rows are reported removed; retry reclaims both.
    world.host.allow_root(reader, source, "read").expect("second fresh T2 root Read");
    let before_count: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(before_count, 2, "T2 has own-branch Read plus the fresh root Read");
    install();
    let removed_none = world.host.archive_mut().revoke_reads_for(reader);
    assert_eq!(removed_none, 0, "no failed T2 Read DELETE may be counted as removed");
    let entries = w6_journal_entries(&location);
    assert_eq!(entries.len(), 2, "both failed T2 Read revocations have sidecar intents: {entries:?}");
    assert!(!world.host.archive().reaches(reader, Ring::System, head, Verb::Read).unwrap());
    assert!(!world.host.archive().reaches(reader, Ring::System, reader_head, Verb::Read).unwrap(), "both pending T2 Read ids are blocked");
    drop_trigger();
    let removed_retry = world.host.archive_mut().revoke_reads_for(reader);
    assert_eq!(removed_retry as i64, before_count, "retry reclaims both T2 Read rows");
    let after_count: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE holder='T2' AND verb='read'", [], |row| row.get(0))
        .unwrap();
    assert_eq!(after_count, 0, "no T2 Read rows remain after retry");
    assert!(w6_journal_entries(&location).is_empty(), "retry clears all sidecar entries");
    let main_count: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(main_count, 0, "retry clears all main intents");
    drop(admin);
    drop(world);
    let _ = std::fs::remove_file(&journal);
    cleanup(&db);
}

#[test]
fn model_round_bus_cursor_starts_at_round_begin_not_before_retained_history() {
    // Delayed response lets the test inspect the fresh model round before its stream event arrives.
    let transport = DelayedTransport::new(vec![(150, vec![
        TransportEvent::TextDelta("fresh-after-history".to_owned()),
        call("real", "click", r#"{"x":12,"y":8}"#),
        completed(),
    ])]);
    let mut config = HostConfig::default();
    config.security.policy = open_policy();
    let mut trigger = text_trigger("history");
    trigger.input.tools.tail = vec!["click".into()];
    let device = Arc::new(RecordingDevice::default());
    let model_transport: Arc<dyn ModelTransport + Send + Sync> = Arc::new(transport.clone());
    let mut host = Host::new(
        config,
        HostDeps {
            device: device.clone(),
            output: Arc::new(hyperreactor_kernel::host::testing::RecordingOutput::new()),
            model: Some(model_transport),
            bus: Default::default(),
            programs: ProgramRegistry::new(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    for _ in 0..2_000 {
        host.step(NOW);
        if host.scene().observed { break; }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert!(host.scene().observed);
    let handle = host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW).unwrap();
    // Old retained history from another round, including effect events that must not leak.
    const OLD_ROUND: u64 = 9_000_001;
    for index in 0..6000u64 {
        host.bus().emit(NOW, EventKind::Other("old.history".to_owned()), None, Some(OLD_ROUND), json!({"index": index, "pad": "history"}));
    }
    host.bus().emit(NOW, EventKind::EffectDispatched, Some(handle), Some(OLD_ROUND), json!({"effect_id": 77}));
    host.bus().emit(NOW, EventKind::EffectApplied, Some(handle), Some(OLD_ROUND), json!({"effect_id": 77}));
    let history_seq = host.bus().latest_seq();
    assert!(history_seq >= 6002, "a large old history really exists");
    host.deliver(Event::ExternalChannel { channel: "history".to_owned() }, NOW);
    let mut now = NOW;
    for _ in 0..100 {
        now += 1_000;
        host.step(now);
        if !host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(100));
    }
    let (round_id, cursor, start_seq) = {
        let round = host.llm_rounds().iter().next().expect("the model round was created");
        let round_id = round.id;
        let cursor = round.bus_cursor;
        let state = host.round(round_id).expect("host round state");
        (round_id, cursor, state.bus_start_seq)
    };
    assert!(start_seq >= history_seq, "cursor start was captured after the old history existed");
    let after_cursor = host.bus().snapshot(start_seq);
    assert!(after_cursor.iter().all(|event| event.round != Some(OLD_ROUND)), "snapshot after start does not include old-round events");
    let started = after_cursor.iter().find(|event| event.round == Some(round_id.get()) && event.kind == EventKind::RoundStarted).expect("RoundStarted is after the starting cursor");
    let assembled = after_cursor.iter().find(|event| event.round == Some(round_id.get()) && event.kind == EventKind::RoundAssembled).expect("RoundAssembled is after the starting cursor");
    assert!(start_seq < started.seq && started.seq < assembled.seq, "cursor begins before RoundStarted and RoundAssembled");
    assert!(cursor >= assembled.seq, "first pump has consumed this round's own events");
    let timeline_before = host.round(round_id).unwrap().timeline.clone();
    assert!(timeline_before.first_action_us.is_none() && timeline_before.receipt_us.is_none(), "old-round fake dispatch/apply were not applied to this round");
    // Events emitted for this round after the first pump are still observed.
    let dispatched_seq = host.bus().emit(now, EventKind::EffectDispatched, Some(handle), Some(round_id.get()), json!({"effect_id": 9101, "op": "click"}));
    let applied_seq = host.bus().emit(now + 1, EventKind::EffectApplied, Some(handle), Some(round_id.get()), json!({"effect_id": 9101, "op": "click"}));
    now += 1_000;
    host.step(now);
    let after_late = host.llm_rounds().iter().find(|round| round.id == round_id).expect("round is still live before the delayed response");
    assert!(after_late.bus_cursor >= applied_seq, "a later pump observes events emitted after the first pump");
    assert!(after_late.dispatched_effects.contains(&9101), "late post-creation dispatch enters the model round tracker");
    assert!(after_late.settled_effects.contains(&9101), "late post-creation receipt enters the model round tracker");
    assert_eq!(after_late.timeline.first_action_us, Some(now - 1_000), "post-creation dispatch reaches the model timeline");
    // The bus tracks these events, but no device ticket was sent or settled.
    assert_eq!(after_late.timeline.commit_start_us, None);
    assert_eq!(after_late.timeline.commit_end_us, None);
    assert_eq!(after_late.timeline.receipt_us, None);
    assert!(dispatched_seq > start_seq && applied_seq > dispatched_seq);
    for _ in 0..20_000 {
        now += 1_000;
        host.step(now);
        if transport.requests().len() >= 1 && host.rounds().is_empty() && host.llm_rounds().is_empty() { break; }
        std::thread::sleep(Duration::from_micros(100));
    }
    assert_eq!(transport.requests().len(), 1, "the round ran after the delayed response");
    let own: Vec<_> = host.bus().snapshot(history_seq).into_iter().filter(|event| event.round == Some(round_id.get())).collect();
    assert!(own.iter().any(|event| event.kind == EventKind::RoundStarted));
    assert!(own.iter().any(|event| event.kind == EventKind::RoundAssembled));
    assert!(own.iter().any(|event| event.kind == EventKind::EffectDispatched), "post-creation dispatch is observed");
    assert!(own.iter().any(|event| event.kind == EventKind::EffectApplied), "post-creation receipt is observed");
    assert!(own.iter().any(|event| event.kind == EventKind::RoundCommitted), "the round commits normally");
    let sent = own.iter().find(|e| e.kind == EventKind::EffectDispatched && e.data["ticket"].is_u64()).unwrap();
    let ticket = sent.data["ticket"].as_u64().unwrap();
    assert!(device.requests().iter().any(|(id, _, at)| id.get() == ticket && *at == sent.at_us));
    let applied = own.iter().find(|e| e.kind == EventKind::EffectApplied && e.data["ticket"] == ticket).unwrap();
    let timeline = &own.iter().find(|e| e.kind.as_str() == "round.timeline").unwrap().data;
    assert_eq!(timeline["first_action_us"], own.iter().find(|e| e.seq == dispatched_seq).unwrap().at_us);
    assert_eq!(timeline["commit_start_us"], sent.at_us);
    assert_eq!(timeline["commit_end_us"], applied.at_us);
    assert_eq!(timeline["receipt_us"], applied.at_us);
    assert!(!host.bus().snapshot(history_seq).iter().any(|event| event.round == Some(round_id.get()) && event.kind == EventKind::Other("old.history".to_owned())), "old history never enters the round's events");
}
