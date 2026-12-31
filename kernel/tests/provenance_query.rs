//! P06/G-16 provenance: formal Host, scripted model transport, real tool
//! results committed to the archive, and the bounded redacted audit index.
//!
//! Every trace query below is a Functions tool call from a model round. The
//! receipt is read from the committed function_call_output in the archive, not
//! from a private helper. Only trace_trusted checks in the no-side-effect test
//! call the trusted-host API directly.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    archive_host::{EditOp, RoundRef},
    contract::{
        TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind},
    },
    history::{Principal as ArchivePrincipal, Scope as ArchiveScope, Verb as ArchiveVerb},
    host::{
        Host, HostDeps, ManualClock,
        config::{AuditQueryConfig, HostConfig},
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventBus, EventKind},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::Duration,
};

const NOW: u64 = 1_000_000;
const CANARY_CONFIG_1: &str = "CANARY_CONFIG_SECRET_VISIBLE_7f31";
const CANARY_CONFIG_2: &str = "CANARY_CONFIG_SECRET_VISIBLE_a92c";
const CANARY_REPLACE: &str = "CANARY_REPLACE_TEXT_NEVER_ECHO_c41d";
const CANARY_MODEL: &str = "CANARY_MODEL_OUTPUT_TEXT_885b";
const CANARY_PAGE: &str = "CANARY_PAGE_TEXT_0b6e";
const CANARY_KEY: &str = "sk-CANARY-PROVIDER-SECRET-51f2";

type Step = TransportEvent;

fn call(call_id: &str, name: &str, arguments: &str) -> Step {
    TransportEvent::FunctionArgsDone {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn completed() -> Step {
    TransportEvent::Completed { usage: None }
}

fn text(delta: &str) -> Step {
    TransportEvent::TextDelta(delta.to_owned())
}

fn trace_call(call_id: &str, args: Value) -> Vec<Step> {
    vec![call(call_id, "trace", &args.to_string()), completed()]
}

/// A scripted transport with a queue the test can append to after it knows
/// archive node ids. It never sleeps in the host and every round is explicit.
#[derive(Clone, Default)]
struct QueueTransport {
    scripts: Arc<Mutex<VecDeque<Vec<Step>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl QueueTransport {
    fn push(&self, steps: Vec<Step>) {
        self.scripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(steps);
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ModelTransport for QueueTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(req);
        let script = self
            .scripts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        thread::spawn(move || {
            match script {
                Some(steps) => {
                    for event in steps {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let terminal = event.is_terminal();
                        if !sink.send(event) {
                            break;
                        }
                        if terminal {
                            break;
                        }
                    }
                }
                None => {
                    let _ = sink.send(TransportEvent::Failed {
                        error: "the test transport has no script left".to_owned(),
                    });
                }
            }
            cancel.acknowledge();
        });
    }
}

struct Rig {
    host: Host,
    device: Arc<RecordingDevice>,
    transport: QueueTransport,
    now: u64,
}

impl Rig {
    fn new(audit_enabled: bool, capacity: usize) -> Self {
        let mut config = HostConfig::default();
        config.audit.query_enabled = audit_enabled;
        config.audit.capacity = capacity;
        let device = Arc::new(RecordingDevice::default());
        let output = Arc::new(RecordingOutput::new());
        let transport = QueueTransport::default();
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
            now: NOW,
        };
        assert!(
            rig.until(|rig| rig.host.scene().observed),
            "the host observes the scene"
        );
        rig
    }

    fn register(&mut self, slot: usize, ring: Ring, channel: &str) -> Handle {
        self.register_with(slot, ring, channel, Protocol::Functions, true)
    }

    fn register_with(
        &mut self,
        slot: usize,
        ring: Ring,
        channel: &str,
        protocol: Protocol,
        core: bool,
    ) -> Handle {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::External;
        config.source.external = Some(ExternalSpec {
            channel: channel.to_owned(),
        });
        config.target.kind = TargetKind::Llm;
        config.inference.protocol = protocol;
        config.input.tools.core = core;
        config.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: "provenance test trigger".to_owned(),
            ..Default::default()
        }];
        config.limits.max_fires = Some(100);
        config.limits.expires_at_us = Some(1_000_000_000);
        // Auto renews after a normal/read-only silent round without inserting a
        // separate Grace confirmation between our explicit external fires.
        config.lifecycle.renew_mode = RenewMode::Auto;
        self.host
            .register(slot, ring, Rights::ALL, Arc::new(config), self.now)
            .expect("the test Trigger registers")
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
            thread::sleep(Duration::from_micros(200));
        }
        false
    }

    fn settle(&mut self) {
        assert!(
            self.until(|rig| rig.host.rounds().is_empty() && rig.host.llm_rounds().is_empty()),
            "the model round settles"
        );
    }

    fn fire(&mut self, channel: &str) {
        let started = self.host.deliver(
            Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            self.now,
        );
        assert_eq!(
            started,
            1,
            "exactly one Trigger starts for channel {channel}; now={} estopped={:?} kinds={:?}",
            self.now,
            self.host.is_estopped(),
            self.host
                .bus()
                .snapshot(0)
                .into_iter()
                .map(|event| event.kind.as_str().to_owned())
                .collect::<Vec<_>>()
        );
        self.settle();
    }

    fn await_archive(&self) {
        assert!(
            self.host.archive().await_writes(Duration::from_secs(10)),
            "archive writes become visible"
        );
    }

    fn head(&self, handle: Handle) -> i64 {
        self.host
            .archive()
            .head(Some(handle))
            .expect("the Trigger has a visible head")
    }

    fn last_request(&self) -> ModelRequest {
        self.transport
            .requests()
            .last()
            .cloned()
            .expect("a model request was sent")
    }

    fn tool_result(&self, handle: Handle, call_id: &str) -> Value {
        self.await_archive();
        let head = self.head(handle);
        let archive = self
            .host
            .archive()
            .open_connection()
            .expect("read connection");
        let point = archive.load(head).expect("the committed point loads");
        let items: Vec<&Value> = point.items().collect();
        for item in items.into_iter().rev() {
            if item["type"] == "function_call_output" && item["call_id"] == call_id {
                let output = item["output"].as_str().expect("tool output is a string");
                return serde_json::from_str(output).expect("trace output is JSON");
            }
        }
        panic!("no committed function_call_output for {call_id}");
    }

    fn fire_trace(&mut self, handle: Handle, channel: &str, call_id: &str, args: Value) -> Value {
        self.transport.push(trace_call(call_id, args));
        self.fire(channel);
        self.tool_result(handle, call_id)
    }

    fn events(&self) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.host.bus().snapshot(0)
    }
}

fn label(handle: Handle) -> String {
    format!("T{}", handle.slot() + 1)
}

fn tool_names(req: &ModelRequest) -> Vec<String> {
    req.tools
        .as_ref()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn trace_is_opt_in_functions_only_and_ring2_never_sees_schema() {
    // Default: audit off, no index, no schema, a forged call is refused before
    // any query runs and produces no audit state.
    let mut off = Rig::new(false, 4096);
    let off_handle = off.register(0, Ring::System, "off");
    off.transport
        .push(trace_call("off1", json!({"op": "failures"})));
    off.fire("off");
    assert!(off.host.audit_stats().is_none());
    assert!(
        !tool_names(&off.last_request())
            .iter()
            .any(|name| name == "trace")
    );
    let receipt = off.tool_result(off_handle, "off1");
    assert!(receipt.get("state").is_none(), "{receipt}");
    assert!(
        receipt["error"]
            .as_str()
            .is_some_and(|message| message.contains("audit.query_enabled=false")),
        "{receipt}"
    );

    // Enabled: Ring 2 still gets no schema and a hand-constructed call is
    // refused without a query result or state change.
    let mut on = Rig::new(true, 4096);
    let reactor = on.register(1, Ring::Reactor, "reactor");
    on.transport
        .push(trace_call("r2call", json!({"op": "failures"})));
    on.fire("reactor");
    assert!(
        !tool_names(&on.last_request())
            .iter()
            .any(|name| name == "trace")
    );
    let receipt = on.tool_result(reactor, "r2call");
    assert!(receipt.get("state").is_none(), "{receipt}");
    assert!(
        receipt["error"]
            .as_str()
            .is_some_and(|message| message.contains("Ring 2")),
        "{receipt}"
    );

    // Ring 1 with the explicit host opt-in and Functions menu sees trace and
    // can execute a read-only query.
    let supervisor = on.register(0, Ring::Supervisor, "supervisor");
    let receipt = on.fire_trace(
        supervisor,
        "supervisor",
        "r1ok",
        json!({"op": "config_changes"}),
    );
    assert_eq!(receipt["state"], "Ok", "{receipt}");
    assert!(
        tool_names(&on.last_request())
            .iter()
            .any(|name| name == "trace")
    );
}

#[test]
fn node_edits_who_can_are_acl_checked_and_redacted() {
    let mut rig = Rig::new(true, 4096);
    let controller = rig.register(0, Ring::System, "probe");
    let target = rig.register(1, Ring::Reactor, "target");
    let reader = rig.register(2, Ring::Supervisor, "reader");

    // A target round commits model output containing a canary and a real node.
    rig.transport.push(vec![text(CANARY_MODEL), completed()]);
    rig.fire("target");
    rig.await_archive();
    let target_node = rig.head(target);
    assert!(
        !tool_names(&rig.last_request())
            .iter()
            .any(|name| name == "trace")
    );
    let raw_archive_body = {
        let archive = rig.host.archive().open_connection().unwrap();
        let point = archive.load(target_node).unwrap();
        point
            .items()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(
        raw_archive_body.contains(CANARY_MODEL),
        "the raw archive really holds the canary"
    );

    // First give the controller a real committed prefix, then the model edit
    // tool on its own branch creates edit_index metadata.
    rig.transport
        .push(vec![text("controller prefix"), completed()]);
    rig.fire("probe");
    rig.await_archive();
    let controller_source = rig.head(controller);
    let controller_items = {
        let archive = rig.host.archive().open_connection().unwrap();
        archive.load(controller_source).unwrap().items().count()
    };
    let edit_arguments = json!([{"Keep": controller_items}]).to_string();
    rig.transport
        .push(vec![call("edit1", "edit", &edit_arguments), completed()]);
    rig.fire("probe");
    let edit_receipt = rig.tool_result(controller, "edit1");
    assert!(
        edit_receipt.get("error").is_none(),
        "controller edit failed: {edit_receipt}"
    );
    rig.await_archive();
    let controller_node = rig.head(controller);

    // A host edit using Edit(1, canary) records the replacement in raw archive
    // and edit_index. The trace ops must return only its shape and byte length.
    let outcome = rig
        .host
        .archive_mut()
        .edit(
            &RoundRef::host(target_node).into_branch(target_node),
            &[EditOp::Edit(1, CANARY_REPLACE.to_owned())],
        )
        .expect("host edit for the canary row");
    rig.await_archive();
    let target_edit_node = outcome.node;
    assert_ne!(target_edit_node, target_node);

    // The controller reads its own metadata and edit row.
    let own_node = rig.fire_trace(
        controller,
        "probe",
        "own_node",
        json!({"op": "node", "node": controller_node}),
    );
    assert_eq!(own_node["state"], "Ok", "{own_node}");
    assert_eq!(own_node["data"]["id"], json!(controller_node));
    assert!(
        own_node["data"]["parent"].is_i64() || own_node["data"]["edited_from"].is_i64(),
        "{own_node}"
    );
    assert!(
        own_node["data"]["lineage"]
            .as_array()
            .is_some_and(|ids| ids.len() >= 2),
        "{own_node}"
    );
    // The edit source is the node before the edit round; its edit_index row is
    // visible to the controller on its own branch.
    let own_edits = rig.fire_trace(
        controller,
        "probe",
        "own_edits",
        json!({"op": "edits", "node": controller_source}),
    );
    assert_eq!(own_edits["state"], "Ok", "{own_edits}");
    assert!(
        !own_edits["data"]["edits"].as_array().unwrap().is_empty(),
        "{own_edits}"
    );
    assert!(
        own_edits["data"]["edits"][0]["actor"]
            .as_str()
            .is_some_and(|actor| !actor.is_empty()),
        "{own_edits}"
    );
    assert!(
        !serde_json::to_string(&own_edits)
            .unwrap()
            .contains(CANARY_MODEL)
    );
    let own_grants = rig.fire_trace(
        controller,
        "probe",
        "own_grants",
        json!({"op": "who_can", "node": controller_node, "verb": "read"}),
    );
    assert_eq!(own_grants["state"], "Ok", "{own_grants}");
    assert_eq!(own_grants["data"]["scope"], "self");
    let own_holder = label(controller);
    assert!(
        own_grants["data"]["grants"]
            .as_array()
            .unwrap()
            .iter()
            .all(|grant| grant["holder"] == json!(own_holder)),
        "{own_grants}"
    );

    // A Ring 1 reader without a grant gets the same answer for an existing
    // protected node and a nonexistent one. Collection ops return no rows.
    let denied = rig.fire_trace(
        reader,
        "reader",
        "denied",
        json!({"op": "node", "node": target_node}),
    );
    let missing = rig.fire_trace(
        reader,
        "reader",
        "missing",
        json!({"op": "node", "node": 999_999_999}),
    );
    assert_eq!(
        denied, missing,
        "unauthorized and unknown nodes are indistinguishable"
    );
    assert_eq!(denied["state"], "NotAuthorized");
    assert_eq!(denied["error"], "not authorized");
    let denied_edits = rig.fire_trace(
        reader,
        "reader",
        "denied_edits",
        json!({"op": "edits", "node": target_node}),
    );
    assert_eq!(denied_edits, missing, "edits has the same uniform denial");

    let before_grant = rig.fire_trace(
        reader,
        "reader",
        "before_grant",
        json!({"op": "who_can", "node": target_node}),
    );
    assert_eq!(
        before_grant, missing,
        "who_can also needs readable node metadata"
    );

    // Explicit root read grant: contract read and the mirrored archive branch
    // read both open node/edits/who_can(only self) and later event ops.
    rig.host
        .allow_root(reader, target, "read")
        .expect("root read grant");
    let node = rig.fire_trace(
        reader,
        "reader",
        "node_ok",
        json!({"op": "node", "node": target_node}),
    );
    assert_eq!(node["state"], "Ok", "{node}");
    assert_eq!(node["data"]["id"], json!(target_node));
    assert_eq!(node["data"]["trigger"], json!(label(target)));
    assert!(node["data"]["created"].is_i64(), "{node}");
    assert!(!serde_json::to_string(&node).unwrap().contains(CANARY_MODEL));

    let edits = rig.fire_trace(
        reader,
        "reader",
        "edits_ok",
        json!({"op": "edits", "node": target_node}),
    );
    assert_eq!(edits["state"], "Ok", "{edits}");
    let rows = edits["data"]["edits"].as_array().expect("edit rows");
    assert!(
        rows.iter()
            .any(|row| row["node"] == json!(target_edit_node) && row["actor"] == "host"),
        "{edits}"
    );
    let edit_ops = rows
        .iter()
        .find(|row| row["node"] == json!(target_edit_node))
        .and_then(|row| row["ops"].as_array())
        .expect("summarized ops");
    assert!(
        edit_ops.iter().any(|op| op["op"] == "Edit"
            && op["replacement_bytes"].as_u64().unwrap_or(0) == CANARY_REPLACE.len() as u64),
        "{edits}"
    );
    let edit_text = serde_json::to_string(&edits).unwrap();
    assert!(
        !edit_text.contains(CANARY_REPLACE),
        "replacement text leaked: {edit_text}"
    );
    assert!(!edit_text.contains(CANARY_MODEL));

    let self_grants = rig.fire_trace(
        reader,
        "reader",
        "reader_self",
        json!({"op": "who_can", "node": target_node}),
    );
    assert_eq!(self_grants["state"], "Ok", "{self_grants}");
    let reader_label = label(reader);
    assert_eq!(self_grants["data"]["scope"], "self");
    let grants = self_grants["data"]["grants"].as_array().expect("grants");
    assert!(!grants.is_empty(), "{self_grants}");
    assert!(
        grants
            .iter()
            .all(|grant| grant["holder"] == json!(reader_label)),
        "{self_grants}"
    );

    // Ring1 with only use-read cannot request all holders; Ring alone is not a
    // management-read credential.
    let all_denied = rig.fire_trace(
        reader,
        "reader",
        "all_denied",
        json!({"op": "who_can", "node": target_node, "scope": "all"}),
    );
    assert_eq!(all_denied["state"], "NotAuthorized", "{all_denied}");
    assert!(all_denied.get("data").is_none());

    // Existing archive clearance still applies: a higher-clearance node is
    // uniformly denied to a zero-clearance principal.
    rig.host
        .harness_mut()
        .archive_mut()
        .unwrap()
        .label(target_node, Some("owner"), Some(1))
        .unwrap();
    let clearance_denied = rig.fire_trace(
        reader,
        "reader",
        "clear_denied",
        json!({"op": "node", "node": target_node}),
    );
    assert_eq!(
        clearance_denied, missing,
        "existing ACL clearance still gates trace metadata"
    );
    rig.host.set_clearance(reader, 1);
    let clearance_ok = rig.fire_trace(
        reader,
        "reader",
        "clear_ok",
        json!({"op": "node", "node": target_node}),
    );
    assert_eq!(clearance_ok["state"], "Ok", "{clearance_ok}");
    assert_eq!(clearance_ok["data"]["clearance"], 1);

    // Explicit manage-read plus archive read exposes other holders to Ring 1.
    rig.host
        .allow_root(reader, target, "@read")
        .expect("root manage read grant");
    let all = rig.fire_trace(
        reader,
        "reader",
        "all_ok",
        json!({"op": "who_can", "node": target_node, "scope": "all"}),
    );
    assert_eq!(all["state"], "Ok", "{all}");
    assert_eq!(all["data"]["scope"], "all");
    let holders: Vec<&str> = all["data"]["grants"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|grant| grant["holder"].as_str())
        .collect();
    assert!(
        holders.iter().any(|holder| *holder != reader_label),
        "all-holder view must include others: {all}"
    );
    assert!(holders.contains(&label(target).as_str()), "{all}");

    // The trusted host API sees all holders without a model round or grant.
    let trusted = rig
        .host
        .trace_trusted(&json!({"op": "who_can", "node": target_node}));
    assert_eq!(trusted["state"], "Ok", "{trusted}");
    assert_eq!(trusted["data"]["scope"], "all");
    assert_eq!(
        trusted["data"]["grants"].as_array().unwrap().len(),
        all["data"]["grants"].as_array().unwrap().len()
    );

    // A field-restricted read grant is still insufficient for whole-node
    // metadata: the existing may_read ACL rejects it uniformly.
    let field_reader = rig.register(4, Ring::Supervisor, "field_reader");
    rig.host
        .harness_mut()
        .archive_mut()
        .unwrap()
        .grant(
            &ArchivePrincipal::host(),
            &label(field_reader),
            ArchiveVerb::Read,
            ArchiveScope::Node,
            target_node,
            Some(&["kind"]),
        )
        .expect("field-restricted grant");
    let field_denied = rig.fire_trace(
        field_reader,
        "field_reader",
        "field_denied",
        json!({"op": "node", "node": target_node}),
    );
    assert_eq!(
        field_denied, missing,
        "field-restricted readers do not get whole-node metadata"
    );

    // Revocation is immediate for later queries and indistinguishable from a
    // missing node; no pending revocation revives an archive grant.
    rig.host.withdraw_root(reader, target, "read");
    rig.host.withdraw_root(reader, target, "@read");
    let revoked = rig.fire_trace(
        reader,
        "reader",
        "revoked",
        json!({"op": "node", "node": target_node}),
    );
    assert_eq!(
        revoked, missing,
        "withdrawn read grant must immediately deny trace metadata"
    );
    let revoked_edits = rig.fire_trace(
        reader,
        "reader",
        "revoked_edits",
        json!({"op": "edits", "node": target_node}),
    );
    assert_eq!(revoked_edits, missing);
}

#[test]
fn round_failures_config_changes_are_redacted_and_bounded() {
    let mut rig = Rig::new(true, 4096);
    let controller = rig.register(0, Ring::System, "probe");
    let target = rig.register(1, Ring::Reactor, "target");
    let reader = rig.register(2, Ring::Supervisor, "reader");
    let victim = rig.register(3, Ring::Reactor, "victim");

    // Target commits a real node (and a model-output canary in raw history).
    rig.transport.push(vec![text(CANARY_MODEL), completed()]);
    rig.fire("target");
    rig.await_archive();
    let _target_node = rig.head(target);

    // The controller may write the target input block. Each tg set is a real
    // trigger.config_changed event whose raw before/after values carry canaries.
    rig.host
        .allow_root(controller, target, "write:input")
        .expect("write root grant");
    for (index, canary) in [CANARY_CONFIG_1, CANARY_CONFIG_2].into_iter().enumerate() {
        let command = format!(
            "set {} {}",
            label(target),
            json!({"input": {"blocks": [{"kind": "text", "text": canary}]}})
        );
        let id = format!("cfg{index}");
        rig.transport.push(vec![
            call(&id, "tg", &json!({"cmd": command}).to_string()),
            completed(),
        ]);
        rig.fire("probe");
        let receipt = rig.tool_result(controller, &id);
        assert!(
            receipt.get("error").is_none(),
            "config set failed: {receipt}"
        );
    }
    rig.await_archive();

    // A real failed transport round: the raw aborted reason contains both the
    // page-like and provider-key canaries. Only the audit index category may
    // be returned by trace.
    rig.transport.push(vec![TransportEvent::Failed {
        error: format!("transport failed page={CANARY_PAGE} key={CANARY_KEY}"),
    }]);
    rig.fire("victim");

    let raw_events = rig.events();
    let raw_config_text: Vec<String> = raw_events
        .iter()
        .filter(|event| {
            event.kind == EventKind::TriggerConfigChanged && event.trigger == Some(target)
        })
        .map(|event| event.data.to_string())
        .collect();
    assert!(
        raw_config_text.len() >= 2,
        "two raw config_changed events exist: {raw_config_text:?}"
    );
    assert!(
        raw_config_text
            .iter()
            .any(|text| text.contains(CANARY_CONFIG_1)),
        "raw config event carries the first before/after canary"
    );
    assert!(
        raw_config_text
            .iter()
            .any(|text| text.contains(CANARY_CONFIG_2)),
        "raw config event carries the second before/after canary"
    );
    let raw_abort = raw_events
        .iter()
        .rev()
        .find(|event| event.kind == EventKind::RoundAborted && event.trigger == Some(victim))
        .expect("raw aborted event for victim");
    let raw_abort_text = raw_abort.data.to_string();
    assert!(
        raw_abort_text.contains(CANARY_PAGE) && raw_abort_text.contains(CANARY_KEY),
        "{raw_abort_text}"
    );
    let abort_seq = raw_abort.seq;
    let abort_round = raw_abort.round.expect("aborted round id");
    let target_round = raw_events
        .iter()
        .find(|event| event.kind == EventKind::RoundStarted && event.trigger == Some(target))
        .and_then(|event| event.round)
        .expect("target round id");

    // Without a read grant the reader sees no target/victim events, the same as
    // an unknown round/trigger: collection ops return empty data, not existence.
    let round_denied = rig.fire_trace(
        reader,
        "reader",
        "round_denied",
        json!({"op": "round", "round": target_round}),
    );
    assert_eq!(round_denied["state"], "Ok", "{round_denied}");
    assert_eq!(round_denied["data"]["events"], json!([]), "{round_denied}");
    let failures_denied =
        rig.fire_trace(reader, "reader", "fail_denied", json!({"op": "failures"}));
    assert_eq!(failures_denied["state"], "Ok", "{failures_denied}");
    assert_eq!(
        failures_denied["data"]["failures"],
        json!([]),
        "{failures_denied}"
    );
    let config_denied = rig.fire_trace(
        reader,
        "reader",
        "cfg_denied",
        json!({"op": "config_changes"}),
    );
    assert_eq!(config_denied["state"], "Ok", "{config_denied}");
    assert_eq!(
        config_denied["data"]["changes"],
        json!([]),
        "{config_denied}"
    );
    let unknown_trigger = rig.fire_trace(
        reader,
        "reader",
        "unknown_trigger",
        json!({"op": "failures", "trigger": "T99"}),
    );
    let unread_trigger = rig.fire_trace(
        reader,
        "reader",
        "unread_trigger",
        json!({"op": "failures", "trigger": label(target)}),
    );
    assert_eq!(unknown_trigger["state"], "Ok", "{unknown_trigger}");
    assert_eq!(unread_trigger["state"], "Ok", "{unread_trigger}");
    assert_eq!(
        unknown_trigger["data"], unread_trigger["data"],
        "unknown and unreadable trigger filters return the same empty data"
    );
    assert_eq!(unknown_trigger["data"]["failures"], json!([]));

    // Explicit read grants on the target and victim open round/failure/config.
    rig.host
        .allow_root(reader, target, "read")
        .expect("target read root grant");
    rig.host
        .allow_root(reader, victim, "read")
        .expect("victim read root grant");

    let round = rig.fire_trace(
        reader,
        "reader",
        "round_ok",
        json!({"op": "round", "round": target_round}),
    );
    assert_eq!(round["state"], "Ok", "{round}");
    let round_events = round["data"]["events"].as_array().expect("round events");
    assert!(
        round_events
            .iter()
            .any(|event| event["kind"] == "round.started"),
        "{round}"
    );
    assert!(
        round_events
            .iter()
            .any(|event| event["kind"] == "round.committed"),
        "{round}"
    );
    assert!(
        round_events
            .iter()
            .all(|event| event["trigger"]["label"] == json!(label(target))),
        "{round}"
    );
    let round_text = serde_json::to_string(&round).unwrap();
    assert!(
        !round_text.contains(CANARY_PAGE)
            && !round_text.contains(CANARY_KEY)
            && !round_text.contains(CANARY_MODEL)
    );

    let victim_round = rig.fire_trace(
        reader,
        "reader",
        "victim_round",
        json!({"op": "round", "round": abort_round}),
    );
    assert_eq!(victim_round["state"], "Ok", "{victim_round}");
    assert!(
        victim_round["data"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["kind"] == "round.aborted"),
        "{victim_round}"
    );
    let victim_round_text = serde_json::to_string(&victim_round).unwrap();
    assert!(
        !victim_round_text.contains(CANARY_PAGE) && !victim_round_text.contains(CANARY_KEY),
        "{victim_round_text}"
    );

    let failures = rig.fire_trace(reader, "reader", "fail_ok", json!({"op": "failures"}));
    assert_eq!(failures["state"], "Ok", "{failures}");
    let items = failures["data"]["failures"].as_array().expect("failures");
    assert!(
        items.iter().any(|item| item["kind"] == "round.aborted"
            && item["trigger"]["label"] == json!(label(victim))
            && item["seq"] == json!(abort_seq)),
        "{failures}"
    );
    let failure_text = serde_json::to_string(&failures).unwrap();
    for canary in [
        CANARY_PAGE,
        CANARY_KEY,
        CANARY_CONFIG_1,
        CANARY_CONFIG_2,
        CANARY_MODEL,
    ] {
        assert!(
            !failure_text.contains(canary),
            "canary {canary} leaked into failures: {failure_text}"
        );
    }
    let aborted = items
        .iter()
        .find(|item| item["seq"] == json!(abort_seq))
        .unwrap();
    assert_eq!(
        aborted["data"]["reason"], "transport",
        "free-form error is mapped to a closed category: {aborted}"
    );

    let filtered = rig.fire_trace(
        reader,
        "reader",
        "fail_filter",
        json!({"op": "failures", "trigger": label(victim)}),
    );
    assert_eq!(filtered["state"], "Ok", "{filtered}");
    assert!(
        filtered["data"]["failures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["trigger"]["label"] == json!(label(victim)))
    );
    let after_seq = rig.fire_trace(
        reader,
        "reader",
        "fail_since",
        json!({"op": "failures", "since": abort_seq}),
    );
    assert_eq!(after_seq["state"], "Ok", "{after_seq}");
    assert_eq!(after_seq["data"]["failures"], json!([]), "{after_seq}");

    let configs = rig.fire_trace(
        reader,
        "reader",
        "cfg_ok",
        json!({"op": "config_changes", "trigger": label(target)}),
    );
    assert_eq!(configs["state"], "Ok", "{configs}");
    let changes = configs["data"]["changes"].as_array().expect("changes");
    assert!(changes.len() >= 2, "{configs}");
    assert!(
        changes
            .iter()
            .all(|item| item["kind"] == "trigger.config_changed"),
        "{configs}"
    );
    let first = &changes[0];
    assert_eq!(first["data"]["actor"], json!(label(controller)));
    assert!(first["data"]["version"].is_u64(), "{first}");
    assert!(
        first["data"]["paths"]
            .as_array()
            .is_some_and(|paths| paths.iter().any(|path| path
                .as_str()
                .is_some_and(|path| path.starts_with("input.blocks")))),
        "{first}"
    );
    assert!(
        first["data"].get("changes").is_none(),
        "raw before/after array must not be stored: {first}"
    );
    assert!(
        !serde_json::to_string(&first).unwrap().contains("before")
            && !serde_json::to_string(&first).unwrap().contains("after")
    );
    let config_text = serde_json::to_string(&configs).unwrap();
    for canary in [
        CANARY_CONFIG_1,
        CANARY_CONFIG_2,
        CANARY_PAGE,
        CANARY_KEY,
        CANARY_MODEL,
    ] {
        assert!(
            !config_text.contains(canary),
            "canary {canary} leaked into config_changes: {config_text}"
        );
    }
    let limited = rig.fire_trace(
        reader,
        "reader",
        "cfg_limit",
        json!({"op": "config_changes", "limit": 1}),
    );
    assert_eq!(limited["state"], "Ok", "{limited}");
    assert_eq!(limited["data"]["changes"].as_array().unwrap().len(), 1);
    assert_eq!(limited["truncated"], true);
    let failures_limited = rig.fire_trace(
        reader,
        "reader",
        "fail_limit",
        json!({"op": "failures", "limit": 1}),
    );
    assert_eq!(failures_limited["state"], "Ok", "{failures_limited}");
    assert!(
        failures_limited["data"]["failures"]
            .as_array()
            .unwrap()
            .len()
            <= 1
    );

    // Request-shape rejections are bounded structured receipts, never echoes.
    for (id, request) in [
        (
            "raw_flag",
            json!({"op": "node", "node": target_round, "raw": true}),
        ),
        ("limit51", json!({"op": "failures", "limit": 51})),
        ("limit0", json!({"op": "config_changes", "limit": 0})),
        ("unknown_op", json!({"op": "sql", "query": CANARY_PAGE})),
        (
            "unknown_arg",
            json!({"op": "config_changes", "extra": CANARY_KEY}),
        ),
        ("wrong_type", json!({"op": "round", "round": "1"})),
        (
            "scope_bad",
            json!({"op": "who_can", "node": 1, "scope": "bogus"}),
        ),
    ] {
        let rejected = rig.fire_trace(reader, "reader", id, request);
        assert_eq!(rejected["state"], "Rejected", "{id}: {rejected}");
        let text = rejected.to_string();
        assert!(
            !text.contains(CANARY_PAGE)
                && !text.contains(CANARY_KEY)
                && !text.contains(CANARY_CONFIG_1),
            "{id}: {text}"
        );
    }

    // Withdrawal: both config changes and failure events immediately disappear.
    rig.host.withdraw_root(reader, target, "read");
    rig.host.withdraw_root(reader, victim, "read");
    let configs_revoked = rig.fire_trace(
        reader,
        "reader",
        "cfg_revoked",
        json!({"op": "config_changes"}),
    );
    assert_eq!(
        configs_revoked["data"]["changes"],
        json!([]),
        "{configs_revoked}"
    );
    let failures_revoked =
        rig.fire_trace(reader, "reader", "fail_revoked", json!({"op": "failures"}));
    assert_eq!(
        failures_revoked["data"]["failures"],
        json!([]),
        "{failures_revoked}"
    );
}

#[test]
fn trace_queries_have_no_side_effects_and_trusted_host_can_inspect() {
    let mut rig = Rig::new(true, 128);
    let target = rig.register(0, Ring::Reactor, "target");
    rig.transport.push(vec![text(CANARY_MODEL), completed()]);
    rig.fire("target");
    rig.await_archive();
    let node = rig.head(target);
    let round = rig
        .events()
        .iter()
        .find(|event| event.kind == EventKind::RoundStarted && event.trigger == Some(target))
        .and_then(|event| event.round)
        .unwrap();

    // Establish a quiescent baseline after all normal round/bookkeeping events.
    let head_before = rig.host.archive().head(Some(target));
    let visible_before = rig.host.archive().visible_version();
    let pending_before = rig.host.archive().pending_points();
    let seq_before = rig.host.bus().latest_seq();
    let requests_before = rig.transport.requests().len();
    let acts_before = rig.device.acts().len();
    let audit_before = rig.host.audit_stats().unwrap();
    let events_before = rig.events().len();
    let rounds_before = rig.host.rounds().len();

    let requests = [
        json!({"op": "node", "node": node}),
        json!({"op": "edits", "node": node}),
        json!({"op": "who_can", "node": node}),
        json!({"op": "round", "round": round}),
        json!({"op": "failures"}),
        json!({"op": "config_changes"}),
    ];
    for request in &requests {
        let out = rig.host.trace_trusted(request);
        assert!(
            matches!(out["state"].as_str(), Some("Ok")),
            "trusted query failed: {request} -> {out}"
        );
    }
    let denied = rig
        .host
        .trace_trusted(&json!({"op": "node", "node": 424_242_424}));
    assert_eq!(denied["state"], "NotAuthorized");

    assert_eq!(rig.host.archive().head(Some(target)), head_before);
    assert_eq!(rig.host.archive().visible_version(), visible_before);
    assert_eq!(rig.host.archive().pending_points(), pending_before);
    assert_eq!(
        rig.host.bus().latest_seq(),
        seq_before,
        "trace emitted no obs event"
    );
    assert_eq!(
        rig.transport.requests().len(),
        requests_before,
        "trace issued no model request"
    );
    assert_eq!(
        rig.device.acts().len(),
        acts_before,
        "trace issued no device action"
    );
    assert_eq!(rig.events().len(), events_before);
    assert_eq!(rig.host.rounds().len(), rounds_before);
    let audit_after = rig.host.audit_stats().unwrap();
    assert_eq!(
        audit_after.recorded, audit_before.recorded,
        "trace emitted no audit event"
    );
    assert_eq!(audit_after.dropped, audit_before.dropped);
    assert_eq!(audit_after.retained, audit_before.retained);

    // Trusted host sees the redacted model-output metadata only, never the raw
    // text held by the archive.
    let trusted_node = rig.host.trace_trusted(&json!({"op": "node", "node": node}));
    assert!(!trusted_node.to_string().contains(CANARY_MODEL));
}

#[test]
fn audit_capacity_is_configurable_bounded_and_reports_evictions() {
    let mut rig = Rig::new(true, 4);
    let handle = rig.register(0, Ring::Supervisor, "probe");
    rig.transport.push(vec![text("hello"), completed()]);
    rig.fire("probe");
    rig.await_archive();
    let stats = rig.host.audit_stats().expect("audit is enabled");
    assert_eq!(stats.capacity, 4);
    assert_eq!(stats.retained, 4, "the ring is at its configured bound");
    assert!(stats.recorded > 4, "{stats:?}");
    assert!(stats.dropped > 0, "{stats:?}");
    assert!(stats.oldest_seq.is_some() && stats.latest_seq.is_some());
    assert!(stats.oldest_seq <= stats.latest_seq);

    let receipt = rig.fire_trace(handle, "probe", "overflow", json!({"op": "failures"}));
    assert_eq!(receipt["state"], "Ok", "{receipt}");
    assert_eq!(receipt["audit"]["capacity"], 4);
    assert!(
        receipt["audit"]["dropped"].as_u64().unwrap() > 0,
        "{receipt}"
    );
    assert!(receipt["audit"]["recorded"].as_u64().unwrap() >= stats.recorded);
    assert!(receipt["audit"]["retained"].as_u64().unwrap() <= 4);
    let after = rig.host.audit_stats().unwrap();
    assert!(after.retained <= 4 && after.dropped > 0);

    // Config validation rejects an unbounded/zero ring before startup.
    let bad = HostConfig {
        audit: AuditQueryConfig {
            query_enabled: true,
            capacity: 0,
            journal: Default::default(),
        },
        ..HostConfig::default()
    };
    let errors = bad.resolve(NOW).expect_err("capacity zero is rejected");
    assert!(
        errors.iter().any(|error| error.path == "audit.capacity"),
        "{errors:?}"
    );
    let huge = HostConfig {
        audit: AuditQueryConfig {
            query_enabled: true,
            capacity: 65_537,
            journal: Default::default(),
        },
        ..HostConfig::default()
    };
    let errors = huge
        .resolve(NOW)
        .expect_err("capacity above 65536 is rejected");
    assert!(
        errors.iter().any(|error| error.path == "audit.capacity"),
        "{errors:?}"
    );
}

#[test]
fn trace_is_not_a_compact_shortcut_and_requires_its_core_offer() {
    let mut rig = Rig::new(true, 4096);
    // Compact is a text protocol: no function schema and no trace shortcut.
    let compact = rig.register_with(0, Ring::System, "compact", Protocol::Compact, true);
    let before_head = rig.host.archive().head(Some(compact));
    let commits_before = rig
        .events()
        .iter()
        .filter(|event| event.kind == EventKind::RoundCommitted && event.trigger == Some(compact))
        .count();
    rig.transport.push(vec![text("trace node 1;"), completed()]);
    rig.fire("compact");
    assert!(
        tool_names(&rig.last_request()).is_empty(),
        "Compact receives no function schema"
    );
    let commits_after = rig
        .events()
        .iter()
        .filter(|event| event.kind == EventKind::RoundCommitted && event.trigger == Some(compact))
        .count();
    assert_eq!(
        commits_after, commits_before,
        "a text trace attempt commits no trace result"
    );
    assert_eq!(
        rig.host.archive().head(Some(compact)),
        before_head,
        "Compact text does not execute a query"
    );

    // Even a Functions call constructed by name is refused when this round's
    // core menu is disabled; no code path grants a shortcut.
    let no_core = rig.register_with(1, Ring::System, "nocore", Protocol::Functions, false);
    rig.transport
        .push(trace_call("no_core_call", json!({"op": "failures"})));
    rig.fire("nocore");
    assert!(
        !tool_names(&rig.last_request())
            .iter()
            .any(|name| name == "trace")
    );
    let receipt = rig.tool_result(no_core, "no_core_call");
    assert!(receipt.get("state").is_none(), "{receipt}");
    assert!(
        receipt["error"]
            .as_str()
            .is_some_and(|message| message.contains("not offered")),
        "{receipt}"
    );
}

#[test]
fn audit_config_parses_from_the_documented_json_section() {
    let config = HostConfig::from_json_str(r#"{"audit":{"query_enabled":true,"capacity":17}}"#)
        .expect("the documented audit section parses");
    assert!(config.audit.query_enabled);
    assert_eq!(config.audit.capacity, 17);
    let default = HostConfig::from_json_str("{}").expect("empty config");
    assert!(!default.audit.query_enabled);
    assert_eq!(default.audit.capacity, 4096);
    let unknown = HostConfig::from_json_str(r#"{"audit":{"query_enabled":true,"raw":true}}"#)
        .expect_err("unknown audit fields are rejected");
    assert!(
        unknown.iter().any(|error| error.path.contains("raw")),
        "{unknown:?}"
    );
}

#[test]
fn trace_node_lineage_is_truncated_to_the_oldest_sixty_four_entries() {
    const ROUNDS: usize = 66;
    let mut rig = Rig::new(true, 4096);
    let controller = rig.register(0, Ring::System, "probe");
    let target = rig.register(1, Ring::Reactor, "target");
    let mut heads = Vec::with_capacity(ROUNDS);
    for round in 0..ROUNDS {
        rig.transport
            .push(vec![text(&format!("lineage round {round}")), completed()]);
        rig.fire("target");
        rig.await_archive();
        heads.push(rig.head(target));
    }
    assert!(heads.windows(2).all(|pair| pair[0] < pair[1]));
    let newest = *heads.last().expect("the last committed head");
    let denied = rig.fire_trace(
        controller,
        "probe",
        "lineage_denied",
        json!({"op": "node", "node": newest}),
    );
    assert_eq!(denied["state"], "NotAuthorized", "{denied}");
    rig.host
        .allow_root(controller, target, "read")
        .expect("the target lineage becomes readable");
    let first = rig.fire_trace(
        controller,
        "probe",
        "lineage_first",
        json!({"op": "node", "node": heads[0]}),
    );
    assert_eq!(first["state"], "Ok", "{first}");
    assert_eq!(first["truncated"], false, "{first}");
    let mut expected = first["data"]["lineage"]
        .as_array()
        .expect("first lineage array")
        .iter()
        .filter_map(Value::as_i64)
        .collect::<Vec<_>>();
    assert_eq!(expected.last(), Some(&heads[0]), "{first}");
    expected.extend_from_slice(&heads[1..]);
    assert!(
        expected.len() > 64,
        "the committed chain exceeds the documented cap: {expected:?}"
    );
    let node = rig.fire_trace(
        controller,
        "probe",
        "lineage_capped",
        json!({"op": "node", "node": newest}),
    );
    assert_eq!(node["state"], "Ok", "{node}");
    assert_eq!(node["truncated"], true, "{node}");
    let lineage = node["data"]["lineage"].as_array().expect("lineage array");
    assert_eq!(lineage.len(), 64, "{node}");
    assert_eq!(
        lineage.iter().filter_map(Value::as_i64).collect::<Vec<_>>(),
        expected[..64].to_vec(),
        "root-first lineage keeps the oldest 64 nodes and drops only the tail"
    );
    assert!(!lineage.iter().any(|id| id == &json!(newest)));
}
