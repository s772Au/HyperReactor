//! T-Trigger-Wiring: behaviour of Trigger fields that used to be parsed only.
//!
//! Every case goes through the formal configuration entry (`HostConfig` JSON ->
//! `resolve` -> `Host::register`, or the kernel's own `register_config` /
//! `replace_config` for the layers below it). No field is set by test-only
//! setters; the only test seam is the scripted model transport and the
//! synthetic recording device.
use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring,
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, ProgramRef, Protocol, RenewMode, RpmClass,
            SourceKind, TargetKind, ToolSearch,
        },
        state::Status,
    },
    entries::{Access, Builtin, Entry},
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::EventKind,
    programs::{Limits as ProgramLimits, Policy as ProgramPolicy},
    prompt::CachePoint,
    transport::{
        CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

#[path = "test_helpers/probe_fixtures.rs"]
mod probe_fixtures;

use probe_fixtures::{grant_all_management, parse_doc, run_tg_probe};

const NOW: u64 = 10_000_000;
const FAR: u64 = 9_000_000_000_000_000;

/// The formal JSON document entry: parse, resolve, construct and register
/// every planned Trigger.
fn boot(doc: Value, transport: Arc<dyn ModelTransport + Send + Sync>) -> (Host, Vec<Handle>) {
    boot_with_device(doc, transport, Arc::new(RecordingDevice::default()))
}

fn boot_with_device(
    doc: Value,
    transport: Arc<dyn ModelTransport + Send + Sync>,
    device: Arc<RecordingDevice>,
) -> (Host, Vec<Handle>) {
    let mut config = parse_doc(doc);
    config.security.policy = open_policy();
    let planned = config
        .resolve(NOW)
        .expect("the configuration resolves")
        .triggers;
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device);
    deps.model = Some(transport);
    deps.clock = clock;
    deps.output = Arc::new(RecordingOutput::new());
    let mut host = Host::new(config, deps);
    let mut handles = Vec::new();
    for trigger in &planned {
        let handle = host
            .register(
                trigger.slot,
                trigger.ring,
                trigger.rights,
                trigger.config.clone(),
                NOW,
            )
            .unwrap_or_else(|error| panic!("trigger {}: {error}", trigger.id));
        handles.push(handle);
    }
    host.step(NOW);
    (host, handles)
}

fn model_section() -> Value {
    json!({"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"})
}

/// One external, model-target, shared-class Trigger with the given channel.
fn external_trigger(channel: &str, budget: Value) -> Value {
    let mut budget = budget;
    if budget.is_null() {
        budget = json!({"rpm_class": "shared"});
    }
    json!({
        "source": {"kind": "external", "external": {"channel": channel}},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "none"},
        "input": {
            "blocks": [{"kind": "text", "text": format!("look at the screen {channel}")}],
            "tools": {"core": true, "tail": []}
        },
        "schedule": {"max_inflight": 4},
        "limits": {"max_fires": 10000, "expires_at_us": FAR, "budget": budget},
        "lifecycle": {"renew_mode": "auto"}
    })
}

fn channel_event(channel: &str) -> Event {
    Event::ExternalChannel {
        channel: channel.to_owned(),
    }
}

/// One model round of a scripted host: deliver the event and let it commit.
fn run_round(host: &mut Host, channel: &str, now: &mut u64) {
    run_round_paced(host, channel, now, Duration::from_micros(200));
}

/// A round whose commit uses durable staged publication. Its one-second
/// logical archive-visibility window must span enough wall time for the
/// archive writer under CPU contention; without a checkpoint the same edit is
/// derived asynchronously and is allowed to fail closed after its 50 ms wait.
fn run_round_durable(host: &mut Host, channel: &str, now: &mut u64) {
    run_round_paced(host, channel, now, Duration::from_millis(5));
}

fn run_round_paced(host: &mut Host, channel: &str, now: &mut u64, pause: Duration) {
    let started = host.deliver(channel_event(channel), *now);
    assert_eq!(started, 1, "the event round started on {channel}");
    for _ in 0..4000 {
        host.step(*now);
        if host.rounds().is_empty() && host.llm_rounds().is_empty() {
            // A round can be gone while its archive writer still owns the
            // committed point. Let the writer settle before the next round.
            assert!(
                host.archive().await_writes(Duration::from_secs(10)),
                "the archive writer did not settle after the round on {channel}"
            );
            return;
        }
        *now += 1_000;
        thread::sleep(pause);
    }
    panic!("the round did not settle");
}

#[cfg(feature = "sqlite")]
struct TriggerCheckpointDir(std::path::PathBuf);

#[cfg(feature = "sqlite")]
impl Drop for TriggerCheckpointDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Enable durable checkpoint publication for a test document and return the
/// temporary directory guard. The round then finishes only after its archive
/// point is stored, so a following context edit derives from a visible point.
#[cfg(feature = "sqlite")]
fn durable_trigger_checkpoint(doc: &mut Value, name: &str) -> TriggerCheckpointDir {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("hr-trigger-{name}-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create checkpoint test directory");
    doc["archive"] = json!({"path": dir.join("history.sqlite"), "mode": "durable"});
    doc["checkpoint"] = json!({"path": dir.join("state.json"), "mode": "durable"});
    TriggerCheckpointDir(dir)
}

/// A transport whose streams stay open until the test completes them.
#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(request);
        self.sinks.lock().unwrap().push(sink);
    }
}

impl ManualTransport {
    fn streams(&self) -> usize {
        self.sinks.lock().unwrap().len()
    }
    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
    fn complete(&self, index: usize) {
        let sink = self
            .sinks
            .lock()
            .unwrap()
            .get(index)
            .cloned()
            .expect("a started stream");
        let _ = sink.send(TransportEvent::Completed { usage: None });
    }
}

fn pump(host: &mut Host, now: &mut u64, done: impl Fn(&Host) -> bool) {
    for _ in 0..4000 {
        host.step(*now);
        if done(host) {
            return;
        }
        *now += 1_000;
        thread::sleep(Duration::from_micros(200));
    }
    panic!("the host did not reach the state");
}

// ---------------------------------------------------------------------------
// 6. limits.budget: voice reserved lane and temporary raise from config
// ---------------------------------------------------------------------------

#[test]
fn budget_fields_without_the_admission_they_need_are_refused_by_the_config() {
    let base = json!({
        "model": model_section(),
        "triggers": [external_trigger("go", json!({"rpm_class": "voice"}))]
    });
    let config = parse_doc(base.clone());
    let errors = config
        .resolve(NOW)
        .expect_err("voice without admission is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.path == "triggers[0].limits.budget"
                && error.message.contains("kernel.admission")),
        "{errors:?}"
    );

    // Admission exists but reserves no voice lane: still an explicit refusal.
    let mut doc = base.clone();
    doc["kernel"] = json!({"admission": {"base_rpm": 3, "hard_rpm": 5, "concurrency": 2}});
    let config = parse_doc(doc.clone());
    let errors = config
        .resolve(NOW)
        .expect_err("voice without voice slots is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.path == "triggers[0].limits.budget.rpm_class"
                && error.message.contains("voice_slots")),
        "{errors:?}"
    );

    // A raise above hard - base cannot ever apply.
    let mut doc = json!({
        "model": model_section(),
        "kernel": {"admission": {"base_rpm": 2, "hard_rpm": 4, "concurrency": 2}},
        "triggers": [external_trigger("go", json!({"rpm_class": "shared", "burst": 5, "burst_ttl_ms": 1000}))]
    });
    let config = parse_doc(doc.clone());
    let errors = config
        .resolve(NOW)
        .expect_err("an over-ceiling burst is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.path == "triggers[0].limits.budget.burst"),
        "{errors:?}"
    );
    // The same document with a raise inside the ceiling resolves and registers.
    doc["triggers"][0]["limits"]["budget"]["burst"] = json!(2);
    let transport = Arc::new(ManualTransport::default());
    let (host, handles) = boot(doc, transport);
    assert_eq!(handles.len(), 1);
    assert_eq!(
        host.kernel()
            .active_burst()
            .map(|(owner, extra, _)| (owner, extra)),
        Some((handles[0], 2)),
        "the formal configuration bound its temporary raise"
    );
}

#[test]
fn ordered_program_receipts_progress_while_a_supervisor_holds_the_only_model_slot() {
    use hyperreactor_kernel::{
        contract::config::Policy,
        host::{
            program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
            testing::ActScript,
        },
        tools::{Action, Status as ActionStatus},
    };

    let participant = |channel, ring: &str| {
        let mut trigger = external_trigger(channel, Value::Null);
        trigger["ring"] = json!(ring);
        trigger["rights"] = json!(["fire", "inference", "commit", "renew"]);
        trigger
    };
    let config = parse_doc(json!({
        "model": model_section(),
        "kernel": {"admission": {"concurrency": 1}},
        "triggers": [participant("slow", "supervisor"), participant("waiting", "reactor")]
    }));
    let planned = config.resolve(NOW).unwrap().triggers;
    assert_eq!(planned[0].ring, Ring::Supervisor);
    assert_eq!(planned[1].ring, Ring::Reactor);
    let transport = Arc::new(ManualTransport::default());
    let device = Arc::new(RecordingDevice::default());
    device.hold_acts(true);
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(ManualClock::new(NOW));
    deps.model = Some(transport.clone());
    let rights = Rights::FIRE | Rights::RUN | Rights::HID;
    assert!(
        deps.programs
            .install(ProgramSpec::new(17, program_limits()).entry(EntrySpec {
                name: "point".into(),
                access: Access::Exclusive,
                default: ProgramPolicy::Ordered,
                rights,
                body: Body::Thread(Arc::new(|ctx: &mut ProgramCtx| {
                    match ctx.act(Action::Move {
                        x: 12,
                        y: 7,
                        restore: false,
                    }) {
                        Ok(ActionStatus::Success) => Ok(()),
                        other => Err(format!("unexpected receipt: {other:?}")),
                    }
                })),
            }))
    );
    let mut host = Host::new(config, deps);
    let slow = host.register_planned(&planned[0], NOW).unwrap();
    let waiting = host.register_planned(&planned[1], NOW).unwrap();
    let mut local = program_config(17, None, "point", "local");
    local.target.policy = Policy::Ordered;
    local.schedule.max_inflight = Some(2);
    let worker = host
        .register(2, Ring::Reactor, rights, Arc::new(local), NOW)
        .unwrap();
    let mut now = NOW;
    pump(&mut host, &mut now, |h| h.scene().observed);
    assert_eq!(host.deliver(channel_event("slow"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    assert!(transport.sinks.lock().unwrap()[0].send(TransportEvent::TextDelta("draft".into())));
    pump(&mut host, &mut now, |h| {
        h.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.trigger == Some(slow) && e.kind == EventKind::RoundFirstToken)
    });
    assert_eq!(host.deliver(channel_event("waiting"), now), 0);
    assert_eq!(host.kernel().event_ledger(waiting).unwrap().pending, 1);
    for _ in 0..2 {
        assert_eq!(host.deliver(channel_event("local"), now), 1);
    }

    // Hold each device reply separately. Neither the waiting model nor
    // the next ordered invocation may borrow its predecessor's receipt.
    let mut tickets = Vec::new();
    for _ in 0..2 {
        pump(&mut host, &mut now, |_| device.held() == 1);
        let ticket = device.held_tickets()[0];
        assert!(device.answer_held(ticket, ActScript::applied()));
        tickets.push(ticket.get());
    }
    pump(&mut host, &mut now, |h| !h.programs_busy());
    let events = host.bus().snapshot(0);
    let local_events = |kind| {
        events
            .iter()
            .filter(|e| e.trigger == Some(worker) && e.kind == kind)
            .collect::<Vec<_>>()
    };
    let started = local_events(EventKind::ProgramStarted);
    let applied = local_events(EventKind::EffectApplied);
    let finished = local_events(EventKind::ProgramFinished);
    assert_eq!((started.len(), applied.len(), finished.len()), (2, 2, 2));
    assert_ne!(started[0].round, started[1].round);
    assert!(finished[0].seq < started[1].seq);
    for i in 0..2 {
        assert_eq!(applied[i].data["ticket"], tickets[i]);
        assert_eq!(applied[i].round, started[i].round);
        assert_eq!(finished[i].round, started[i].round);
        assert!(applied[i].seq < finished[i].seq);
        assert_eq!(finished[i].data["status"], "finished");
    }
    assert_eq!(device.acts().len(), 2);
    assert_eq!(transport.streams(), 1);
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    assert_eq!(host.kernel().event_ledger(waiting).unwrap().pending, 1);
    assert_eq!(host.llm_rounds().len(), 1);
    assert_eq!(host.llm_rounds()[0].source, slow);

    transport.complete(0);
    pump(&mut host, &mut now, |_| transport.streams() == 2);
    assert_eq!(host.llm_rounds()[0].source, waiting);
    transport.complete(1);
    pump(&mut host, &mut now, |h| {
        h.rounds().is_empty() && h.llm_rounds().is_empty()
    });
    let committed: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::RoundCommitted)
        .map(|e| e.trigger)
        .collect();
    assert_eq!(committed, [Some(slow), Some(waiting)]);
    assert_eq!(host.kernel().admission_charges(), (2, 1));
    assert_eq!(host.kernel().event_ledger(waiting).unwrap().pending, 0);
    host.shutdown();
}

#[test]
fn a_voice_trigger_from_config_uses_the_reserved_lane_when_normal_concurrency_is_full() {
    let transport = Arc::new(ManualTransport::default());
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 7, "voice_rpm": 1, "concurrency": 2, "voice_slots": 1}},
        "triggers": [
            external_trigger("go", json!({"rpm_class": "shared"})),
            external_trigger("voice", json!({"rpm_class": "voice"}))
        ]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let normal = handles[0];
    let voice = handles[1];
    let mut now = NOW;
    assert_eq!(
        host.kernel().voice_binding(),
        Some(voice),
        "voice class is bound as the reserved lane owner"
    );
    // Fill the one normal slot (concurrency 2 minus the reserved voice slot).
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_host| transport.streams() == 1);
    // The second normal event is refused for concurrency and retained as the
    // one latest-wins pending offer. It is not a permanent denial and it is
    // not re-offered before a real lane release or quota refund wakes it.
    assert_eq!(
        host.deliver(channel_event("go"), now),
        0,
        "the normal lane is full; the event is pending"
    );
    let denied = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::AdmissionDenied)
        .collect::<Vec<_>>();
    assert!(denied.is_empty(), "retained broadcast events are not denied: {denied:?}");
    let waits: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::AdmissionWait)
        .collect();
    assert_eq!(waits.len(), 1, "one truthful wait: {waits:?}");
    assert_eq!(waits[0].trigger, Some(normal));
    assert_eq!(waits[0].data["reason"], json!("concurrency limit reached"));
    assert_eq!(waits[0].data["wait"], json!(true));
    let ledger = host.kernel().event_ledger(normal).expect("event ledger");
    assert_eq!(
        (ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending),
        (2, 1, 0, 0, 1)
    );
    host.step(now);
    assert_eq!(
        transport.streams(),
        1,
        "only the normal round holds the ordinary slot; no retry while it stays held"
    );
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    // The voice Trigger is admitted through the reserved lane right away.
    assert_eq!(
        host.deliver(channel_event("voice"), now),
        1,
        "voice enters its reserved slot while normal concurrency is full"
    );
    pump(&mut host, &mut now, |_host| transport.streams() == 2);
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        serde_json::to_string(&requests[1].input)
            .unwrap()
            .contains("look at the screen voice")
    );
    // Finish both rounds. The normal completion releases the ordinary lane;
    // the pending normal offer is then started exactly once (a third stream),
    // and finishing that round leaves nothing queued or replayed.
    transport.complete(0);
    transport.complete(1);
    pump(&mut host, &mut now, |_host| transport.streams() == 3);
    let requests = transport.requests();
    assert_eq!(requests.len(), 3, "one coalesced retry, not a queue");
    assert!(
        serde_json::to_string(&requests[2].input)
            .unwrap()
            .contains("look at the screen go"),
        "the released normal round carries the retained normal event"
    );
    assert_eq!(
        host.kernel().state(normal).expect("normal state").fires(),
        2,
        "the pending normal offer fires once on release"
    );
    assert_eq!(host.kernel().admission_charges(), (3, 1));
    let ledger = host.kernel().event_ledger(normal).expect("event ledger");
    assert_eq!(
        (ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending),
        (2, 2, 0, 0, 0)
    );
    transport.complete(2);
    pump(&mut host, &mut now, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    host.shutdown();
}

#[test]
fn a_config_refresh_moves_the_voice_binding_and_removes_a_temporary_raise() {
    let transport = Arc::new(ManualTransport::default());
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 3, "hard_rpm": 5, "voice_rpm": 1, "concurrency": 3, "voice_slots": 1}},
        "triggers": [external_trigger("voice", json!({"rpm_class": "voice"}))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let voice = handles[0];
    let now = NOW;
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    // A replacement that leaves the voice class keeps the binding.
    let mut edited: TriggerConfig = host.kernel().config(voice).unwrap().as_ref().clone();
    edited.limits.max_fires = Some(99);
    host.kernel_mut()
        .replace_config(
            voice,
            Arc::new(edited.clone()),
            ConfigVersion::new(2).unwrap(),
            now,
        )
        .expect("a hot edit replaces the configuration");
    host.step(now);
    assert_eq!(
        host.kernel().voice_binding(),
        Some(voice),
        "an unrelated edit keeps the lane"
    );
    // Turning the voice class off drops the binding on the event the kernel
    // emits when the replacement is effective.
    edited.inference.effort = hyperreactor_kernel::contract::config::Effort::Low;
    edited.limits.budget.rpm_class = RpmClass::Shared;
    edited.limits.budget.burst = Some(2);
    edited.limits.budget.burst_ttl_ms = Some(60_000);
    host.kernel_mut()
        .replace_config(
            voice,
            Arc::new(edited.clone()),
            ConfigVersion::new(3).unwrap(),
            now,
        )
        .expect("shared + burst replaces the voice class");
    host.step(now);
    assert_eq!(
        host.kernel().voice_binding(),
        None,
        "the voice binding was dropped with the class"
    );
    assert!(
        host.kernel()
            .active_burst()
            .is_some_and(|(owner, extra, until)| owner == voice
                && extra == 2
                && until == now + 60_000_000),
        "the replacement bound its raise with the configured lifetime"
    );
    // Removing the raise withdraws exactly this owner's grant.
    let mut removed = edited.clone();
    removed.limits.budget.burst = None;
    removed.limits.budget.burst_ttl_ms = None;
    host.kernel_mut()
        .replace_config(
            voice,
            Arc::new(removed),
            ConfigVersion::new(4).unwrap(),
            now,
        )
        .expect("a hot edit without burst");
    host.step(now);
    assert_eq!(
        host.kernel().active_burst(),
        None,
        "the removed raise is withdrawn"
    );
    // A voice-class value that the admission cannot honour is refused before
    // it is committed: editing `voice_slots` away is not possible, so ask for
    // voice on a Trigger the admission cannot serve: burst on a voice-bound
    // handle is rejected by the kernel's replacement check.
    let mut bad = edited.clone();
    bad.limits.budget.rpm_class = RpmClass::Shared;
    bad.limits.budget.burst = Some(9);
    let refused =
        host.kernel_mut()
            .replace_config(voice, Arc::new(bad), ConfigVersion::new(5).unwrap(), now);
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("hard_rpm")),
        "an over-ceiling burst replacement is refused: {refused:?}"
    );
    host.shutdown();
    let _ = now;
}

// ---------------------------------------------------------------------------
// 6b. one live voice / burst owner: duplicate formal declarations are refused;
// releases (revoke, expiry, TTL) allow a new owner to bind.
// ---------------------------------------------------------------------------
#[test]
fn two_voice_or_burst_owners_are_refused_by_config_while_normal_plus_voice_resolves() {
    let two_voice = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 8, "voice_rpm": 1, "concurrency": 3, "voice_slots": 1}},
        "triggers": [
            external_trigger("go", json!({"rpm_class": "shared"})),
            external_trigger("voiceA", json!({"rpm_class": "voice"})),
            external_trigger("voiceB", json!({"rpm_class": "voice"}))
        ]
    });
    let errors = parse_doc(two_voice)
        .resolve(NOW)
        .expect_err("two triggers cannot both own the reserved voice lane");
    assert!(
        errors.iter().any(|error| {
            error.path == "triggers[2].limits.budget.rpm_class"
                && error.message.contains("reserved voice lane")
                && error.message.contains("triggers[1]")
        }),
        "the second voice declaration is named against the first: {errors:?}"
    );
    let normal_voice = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 8, "voice_rpm": 1, "concurrency": 3, "voice_slots": 1}},
        "triggers": [
            external_trigger("go", json!({"rpm_class": "shared"})),
            external_trigger("voiceA", json!({"rpm_class": "voice"}))
        ]
    });
    assert_eq!(
        parse_doc(normal_voice).resolve(NOW).expect("normal + voice is allowed").triggers.len(),
        2
    );
    let two_burst = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 2, "hard_rpm": 4, "concurrency": 2}},
        "triggers": [
            external_trigger("a", json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": 60000})),
            external_trigger("b", json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": 60000}))
        ]
    });
    let errors = parse_doc(two_burst)
        .resolve(NOW)
        .expect_err("two triggers cannot both hold the single temporary raise");
    assert!(
        errors.iter().any(|error| {
            error.path == "triggers[1].limits.budget.burst"
                && error.message.contains("temporary raise")
                && error.message.contains("triggers[0]")
        }),
        "the second burst declaration is named against the first: {errors:?}"
    );
    let one_burst = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 2, "hard_rpm": 4, "concurrency": 2}},
        "triggers": [
            external_trigger("a", json!({"rpm_class": "shared", "burst": 2, "burst_ttl_ms": 1000})),
            external_trigger("b", json!({"rpm_class": "shared"}))
        ]
    });
    assert_eq!(parse_doc(one_burst).resolve(NOW).expect("one burst is allowed").triggers.len(), 2);
}

#[cfg(feature = "sqlite")]
#[test]
fn a_failed_live_mount_cannot_receive_input_or_take_the_reserved_lane() {
    use hyperreactor_kernel::triggers::RegisterError;

    let transport = Arc::new(ManualTransport::default());
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 7, "voice_rpm": 1, "concurrency": 2, "voice_slots": 1}},
        "triggers": [system_manager(external_trigger("task", Value::Null))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let task = handles[0];
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("task"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    assert!(transport.sinks.lock().unwrap()[0].send(TransportEvent::TextDelta("working".into())));
    pump(&mut host, &mut now, |host| {
        host.bus().snapshot(0).iter().any(|event| {
            event.trigger == Some(task) && event.kind == EventKind::RoundFirstToken
        })
    });

    // Mount a second listener while the first task is still streaming.
    let mut listener = host.kernel().config(task).unwrap().as_ref().clone();
    listener.source.external = Some(ExternalSpec { channel: "input".into() });
    listener.limits.budget.rpm_class = RpmClass::Voice;
    let listener = Arc::new(listener);
    let slot = (task.slot() + 1) % 8;
    let task_head = host.archive().head(Some(task)).unwrap();
    let db = rusqlite::Connection::open(host.archive().location().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_mount BEFORE INSERT ON checkpoints BEGIN
         SELECT RAISE(ABORT, 'injected prefix failure'); END;",
    )
    .unwrap();
    host.kernel_mut().drain_events();
    assert_eq!(
        host.register(task.slot(), Ring::Reactor, Rights::FIRE, listener.clone(), now),
        Err(RegisterError::Occupied),
    );
    assert!(matches!(
        host.register(slot, Ring::Reactor, Rights::FIRE, listener.clone(), now),
        Err(RegisterError::Archive(_))
    ));
    db.execute_batch("DROP TRIGGER reject_mount").unwrap();
    drop(db);
    assert_eq!(host.archive().head(Some(task)), Some(task_head));
    let created = host.kernel_mut().drain_events().len();
    let started = host.deliver(channel_event("input"), now);
    assert_eq!(
        (created, started, host.kernel().voice_binding()),
        (0, 0, None)
    );
    assert_eq!(host.kernel().admission_charges(), (1, 0));

    let owner = host
        .register(slot, Ring::Reactor, Rights::FIRE, listener, now)
        .unwrap();
    assert_eq!(host.kernel().voice_binding(), Some(owner));
    let owner_head = host.archive().head(Some(owner)).unwrap();
    assert_ne!(owner_head, task_head);
    assert_eq!(host.deliver(channel_event("input"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 2);
    transport.complete(1);
    let finished = |host: &Host| {
        host.bus()
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == EventKind::RoundFinished)
            .map(|event| event.trigger.unwrap())
            .collect::<Vec<_>>()
    };
    pump(&mut host, &mut now, |host| !finished(host).is_empty());
    assert_eq!(finished(&host), [owner]);
    assert_eq!(host.llm_rounds().len(), 1);
    transport.complete(0);
    pump(&mut host, &mut now, |host| {
        host.rounds().is_empty() && host.llm_rounds().is_empty()
    });
    assert_eq!(finished(&host), [owner, task]);
    assert!(host.archive().await_writes(Duration::from_secs(2)));
    for (handle, root) in [(owner, owner_head), (task, task_head)] {
        let head = host.archive().head(Some(handle)).unwrap();
        assert_eq!(host.archive().branch_root(head).unwrap(), root);
    }
    host.shutdown();
}

#[test]
fn runtime_register_and_replace_refuse_a_second_owner_and_revocation_allows_rebinding() {
    // Voice: normal + voice boots; a second voice register or an edit of the
    // normal trigger to voice is refused; revoking the owner releases it.
    let transport = Arc::new(ManualTransport::default());
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 8, "voice_rpm": 1, "concurrency": 3, "voice_slots": 1}},
        "triggers": [
            external_trigger("go", json!({"rpm_class": "shared"})),
            external_trigger("voice", json!({"rpm_class": "voice"}))
        ]
    });
    let (mut host, handles) = boot(doc, transport);
    let (normal, voice) = (handles[0], handles[1]);
    let mut second_voice: TriggerConfig = host.kernel().config(voice).unwrap().as_ref().clone();
    second_voice.source.external = Some(ExternalSpec { channel: "voice2".to_owned() });
    let refused = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(second_voice.clone()), NOW)
        .expect_err("a second voice owner cannot register while the first is live");
    assert!(refused.to_string().contains("reserved voice lane"), "{refused}");
    assert_eq!(host.kernel().voice_binding(), Some(voice), "the first owner keeps its lane");
    let mut edit: TriggerConfig = host.kernel().config(normal).unwrap().as_ref().clone();
    edit.limits.budget.rpm_class = RpmClass::Voice;
    let refused = host
        .kernel_mut()
        .replace_config(normal, Arc::new(edit), ConfigVersion::new(2).unwrap(), NOW + 1_000)
        .expect_err("editing another trigger to voice cannot steal the lane");
    assert!(refused.to_string().contains("reserved voice lane"), "{refused}");
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    assert!(host.kernel_mut().revoke(None, voice, Rights::FIRE, |_, _, _| true));
    host.step(NOW + 2_000);
    assert_eq!(host.kernel().voice_binding(), None, "revoking FIRE releases the voice lane");
    let rebound = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(second_voice), NOW + 2_000)
        .expect("a new voice trigger binds after the old owner was released");
    assert_eq!(host.kernel().voice_binding(), Some(rebound));
    host.shutdown();

    // Burst: the second register is refused while the first raise is live;
    // after its TTL the expired raise is no longer reported and a new one binds.
    let transport = Arc::new(ManualTransport::default());
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 2, "hard_rpm": 3, "concurrency": 2}},
        "triggers": [external_trigger("go", json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": 1000}))]
    });
    let (mut host, handles) = boot(doc, transport);
    let owner = handles[0];
    let until = NOW + 1_000_000;
    assert!(host.kernel().active_burst().is_some_and(|(h, extra, at)| h == owner && extra == 1 && at == until));
    let mut second_burst: TriggerConfig = host.kernel().config(owner).unwrap().as_ref().clone();
    second_burst.source.external = Some(ExternalSpec { channel: "go2".to_owned() });
    let refused = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(second_burst.clone()), NOW + 1_000)
        .expect_err("a second burst cannot bind while the first raise is live");
    assert!(refused.to_string().contains("temporary raise"), "{refused}");
    assert!(host.kernel().active_burst().is_some_and(|(h, _, _)| h == owner));
    host.step(until + 1);
    assert_eq!(
        host.kernel().active_burst(),
        None,
        "an expired raise is withdrawn, not reported as an active owner",
    );
    let rebound = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(second_burst), until + 2_000)
        .expect("a new burst binds after the first raise expired");
    assert!(
        host.kernel().active_burst().is_some_and(|(h, extra, at)| {
            h == rebound && extra == 1 && at == until + 2_000 + 1_000_000
        }),
        "the new owner holds its own raise: {:?}",
        host.kernel().active_burst()
    );
    host.shutdown();
}

#[test]
fn refused_plan_releases_only_its_own_admission_before_a_retry() {
    use hyperreactor_kernel::{host::config::ExecutionMode, triggers::RegisterError};

    for failed in 0..2 {
        let config = parse_doc(json!({
            "model": model_section(),
            "kernel": {"slots": 8, "admission": {
                "base_rpm": 6, "hard_rpm": 8, "voice_rpm": 1,
                "concurrency": 3, "voice_slots": 1
            }},
            "triggers": [
                external_trigger("voice", json!({"rpm_class": "voice"})),
                external_trigger("burst", json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": 1000}))
            ]
        }));
        let plans = config.resolve(NOW).unwrap().triggers;
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(NOW));
        let mut host = Host::new(config, deps);
        let peer = host.register_planned(&plans[1 - failed], NOW).unwrap();
        let live_before = host.live_handles();
        // These hand-built plans pass ordinary registration, then fail
        // management, the macro tier or selector setup respectively.
        for (ring, management, execution, protocol) in [
            (Ring::Reactor, true, ExecutionMode::Normal, Protocol::Functions),
            (Ring::Supervisor, false, ExecutionMode::MacroOnly, Protocol::Functions),
            (Ring::Reactor, false, ExecutionMode::MacroSelector, Protocol::Compact),
        ] {
            let mut invalid = plans[failed].clone();
            invalid.ring = ring;
            invalid.management = management;
            invalid.execution = execution;
            Arc::make_mut(&mut invalid.config).inference.protocol = protocol;
            assert_eq!(host.register_planned(&invalid, NOW), Err(RegisterError::Prompt));
            assert_eq!(host.live_handles(), live_before);
        }
        let next = host.register_planned(&plans[failed], NOW).expect("retry without a Host step");
        let (voice, burst) = if failed == 0 { (next, peer) } else { (peer, next) };
        let check = |host: &Host| {
            assert_eq!(host.kernel().voice_binding(), Some(voice));
            assert_eq!(host.kernel().active_burst(), Some((burst, 1, NOW + 1_000_000)));
        };
        check(&host);
        host.step(NOW);
        check(&host);
        let events = host.bus().snapshot(0);
        assert!(!events.iter().any(|e| e.kind == EventKind::Other("budget.refused".into())));
        let retired: Vec<_> = events.iter()
            .filter(|e| e.kind == EventKind::TriggerCreated)
            .filter_map(|e| e.trigger)
            .filter(|h| h.slot() == next.slot() && *h != next)
            .collect();
        assert_eq!(retired.len(), 3);
        for h in retired {
            assert!(events.iter().any(|e| e.trigger == Some(h) && e.kind == EventKind::TriggerFinished));
        }
        host.shutdown();
    }
}

#[test]
fn voice_expiry_releases_the_lane_for_a_new_voice_owner() {
    let transport = Arc::new(ManualTransport::default());
    let mut trigger = external_trigger("voice", json!({"rpm_class": "voice"}));
    trigger["limits"]["expires_at_us"] = json!(NOW + 5_000_000);
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 8, "voice_rpm": 1, "concurrency": 3, "voice_slots": 1}},
        "triggers": [trigger]
    });
    let (mut host, handles) = boot(doc, transport);
    let voice = handles[0];
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    let mut next: TriggerConfig = host.kernel().config(voice).unwrap().as_ref().clone();
    host.step(NOW + 5_000_001);
    assert_eq!(host.kernel().voice_binding(), None, "expiry releases the voice lane");
    next.source.external = Some(ExternalSpec { channel: "voice2".to_owned() });
    next.limits.expires_at_us = Some(FAR);
    let rebound = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(next), NOW + 5_000_002)
        .expect("a new voice trigger binds after the old one expired");
    assert_eq!(host.kernel().voice_binding(), Some(rebound));
    host.shutdown();
}

// ---------------------------------------------------------------------------
// 2. context.rewind_after
// ---------------------------------------------------------------------------

fn scripted() -> ScriptedTransport {
    ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed { usage: None })])
}

fn history_prefix(request: &ModelRequest) -> Vec<Value> {
    // The assembled request ends with the round's own user suffix.
    request.input.clone()
}

#[test]
fn rewind_after_returns_the_following_branch_to_its_anchor_after_n_commits() {
    let transport = scripted();
    let mut trigger = external_trigger("go", json!({"rpm_class": "shared"}));
    trigger["context"] = json!({"follow": true, "rewind_after": 2});
    let doc = json!({"model": model_section(), "triggers": [trigger]});
    let (mut host, _handles) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    for _ in 0..5 {
        run_round(&mut host, "go", &mut now);
        now += 10_000;
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 5, "five rounds committed");
    let lengths: Vec<usize> = requests
        .iter()
        .map(|request| history_prefix(request).len())
        .collect();
    // Round 1 runs from the anchor (empty). After commit 1 the branch follows.
    // Commit 2 reaches the count and the following branch returns to the anchor:
    // round 3 runs from the empty prefix again. Round 4 follows round 3.
    assert_eq!(
        lengths,
        vec![1, 2, 1, 2, 1],
        "rewind every two commits: {lengths:?}"
    );
    // The rewind is a control run: without the field the prefix only grows.
    let control_transport = scripted();
    let doc = json!({"model": model_section(), "triggers": [external_trigger("go", json!({"rpm_class": "shared"}))]});
    let (mut control, _) = boot(doc, Arc::new(control_transport.clone()));
    let mut now = NOW;
    for _ in 0..3 {
        run_round(&mut control, "go", &mut now);
        now += 10_000;
    }
    let growth: Vec<usize> = control_transport
        .requests()
        .iter()
        .map(|request| history_prefix(request).len())
        .collect();
    assert_eq!(
        growth,
        vec![1, 2, 3],
        "without rewind_after the branch grows by one commit each round: {growth:?}"
    );
    host.shutdown();
    control.shutdown();
}

#[cfg(feature = "sqlite")]
fn rewind_root(host: &mut Host, text: &str) -> i64 {
    let point = CachePoint::committed(
        vec![json!({"role": "user", "content": text})],
        vec![hyperreactor_kernel::harness::schema()],
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    host.archive_mut().save(None, &point).unwrap()
}

#[cfg(feature = "sqlite")]
#[test]
fn rewind_after_a_live_anchor_edit_rechecks_only_the_selected_prefix() {
    for (supersede, invalid_edit) in [(true, false), (false, false), (false, true)] {
        let transport = Arc::new(ManualTransport::default());
        let mut task = external_trigger("go", Value::Null);
        task["identity"] = json!({"scope": "shared"});
        let doc = json!({
            "model": model_section(),
            "triggers": [task, system_manager(external_trigger("admin", Value::Null))]
        });
        let (mut host, handles) = boot(doc, transport.clone());
        let (worker, manager) = (handles[0], handles[1]);
        grant_all_management(&mut host, manager, worker);
        let a = rewind_root(&mut host, "first selection");
        let b = rewind_root(&mut host, "second selection");
        for node in [a, b] {
            host.archive_mut().grant_read_branch_for(manager, node).unwrap();
        }
        let grant = host.archive_mut().grant_read_branch_for(worker, a).unwrap();
        host.archive_mut().grant_read_branch_for(worker, b).unwrap();
        let mut now = NOW;
        assert_eq!(host.deliver(channel_event("go"), now), 1);
        pump(&mut host, &mut now, |_| transport.streams() == 1);
        let before = transport.requests()[0].input.clone();
        let label = host.trigger_label(worker);
        let edit = if invalid_edit { json!([{"Delete": 999}]) } else { json!([]) };
        for node in [Some(a), supersede.then_some(b)].into_iter().flatten() {
            let patch = json!({"context": {
                "anchor": format!("node:{node}"), "rewind_after": 2, "edit": edit
            }});
            run_tg_probe(&mut host, manager, "admin", &format!("set {label} {patch}"), now).unwrap();
            assert_eq!(host.kernel().state(worker).unwrap().status(), Status::Draining);
        }
        let selected = if supersede { "second selection" } else { "first selection" };
        transport.complete(0);
        pump(&mut host, &mut now, |h| h.rounds().is_empty());
        assert!(host.archive().await_writes(Duration::from_secs(2)));
        let old = host.archive().head(Some(worker)).unwrap();
        for i in 1..=2 {
            assert_eq!(host.deliver(channel_event("go"), now), 1);
            pump(&mut host, &mut now, |_| transport.streams() == i + 1);
            assert_eq!(transport.requests()[i].input[0]["content"], selected);
            transport.complete(i);
            pump(&mut host, &mut now, |h| h.rounds().is_empty());
            assert!(host.archive().await_writes(Duration::from_secs(2)));
        }
        let requests = transport.requests();
        assert_eq!(requests[0].input, before);
        // The original commit excludes the volatile clock notice on the wire.
        let prior = host.archive().prefix(old).unwrap();
        assert_eq!(
            prior.items().cloned().collect::<Vec<_>>(),
            [json!({"role":"user","content":[{"type":"input_text","text":"look at the screen go"}]})]
        );
        assert_eq!(requests[2].input.len(), requests[1].input.len() + 1);
        assert_eq!(
            host.bus().snapshot(0).iter().any(|e| e.kind.as_str() == "context.edit.refused"),
            invalid_edit
        );
        assert!(host.archive_mut().revoke_grant_id(grant).unwrap());
        let who = host.archive().principal_for(worker, Ring::Reactor).unwrap();
        assert!(host.archive().prefix_for(&who, a).is_err());
        assert!(host.archive().prefix_for(&who, b).is_ok());
        assert_eq!(host.deliver(channel_event("go"), now), 1);
        if !supersede {
            assert_eq!(transport.streams(), 3, "the rewound prefix must still require Read");
            assert!(host.bus().snapshot(0).iter().any(|event| {
                event.kind == EventKind::RoundAborted && event.trigger == Some(worker)
                    && event.data["reason"].as_str().is_some_and(|s| s.contains("history prefix"))
            }));
            host.archive_mut().grant_read_branch_for(worker, a).unwrap();
            assert_eq!(host.deliver(channel_event("go"), now), 1);
        }
        pump(&mut host, &mut now, |_| transport.streams() == 4);
        assert_eq!(transport.requests()[3].input[0]["content"], selected);
        assert_eq!(transport.requests()[3].input.len(), requests[1].input.len());
        transport.complete(3);
        pump(&mut host, &mut now, |h| h.rounds().is_empty());
        host.shutdown();
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn rewind_after_a_successful_context_edit_records_the_new_origin() {
    let transport = scripted();
    let mut task = external_trigger("go", Value::Null);
    task["context"] = json!({
        "follow": true, "rewind_after": 1, "edit": [{"Edit": [1, "replacement"]}]
    });
    let mut doc = json!({"model": model_section(), "triggers": [task]});
    #[cfg(feature = "sqlite")]
    let _checkpoint = durable_trigger_checkpoint(&mut doc, "rewind-edit");
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let worker = handles[0];
    let node = rewind_root(&mut host, "original");
    let root = host.archive().prefix(node).unwrap();
    host.archive_mut().grant_read_branch_for(worker, node).unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(worker, root, Some(node)));
    let mut now = NOW;
    run_round_durable(&mut host, "go", &mut now);
    let edited = host.archive().head(Some(worker)).unwrap();
    assert_ne!(edited, node);
    let checkpoint = hyperreactor_kernel::checkpoint::export_kernel(host.kernel()).unwrap();
    let slot = checkpoint.slots.iter().find(|s| s.slot == worker.slot()).unwrap();
    assert_eq!(slot.recipe.as_ref().unwrap().anchor_node, Some(edited));
    run_round_durable(&mut host, "go", &mut now);
    assert_eq!(transport.requests()[0].input[0]["content"], "original");
    assert_eq!(transport.requests()[1].input[0]["content"], "replacement");
    host.shutdown();
}

// ---------------------------------------------------------------------------
// 3. context.edit
// ---------------------------------------------------------------------------

#[test]
fn context_edit_applies_to_the_next_request_and_leaves_the_committed_branch_unchanged() {
    // With Edit(1, text) every committed prefix's first item becomes one user
    // message; without it the same prefix keeps the original first item.
    let transport = scripted();
    let mut trigger = external_trigger("go", json!({"rpm_class": "shared"}));
    trigger["context"] = json!({"follow": true, "edit": [{"Edit": [1, "summarised context"]}]});
    let mut doc = json!({"model": model_section(), "triggers": [trigger]});
    #[cfg(feature = "sqlite")]
    let _checkpoint = durable_trigger_checkpoint(&mut doc, "edit-applies");
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round_durable(&mut host, "go", &mut now);
    now += 10_000;
    run_round_durable(&mut host, "go", &mut now);
    now += 10_000;
    run_round_durable(&mut host, "go", &mut now);
    let requests = transport.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        history_prefix(&requests[0]).len(),
        1,
        "round 1 runs from the empty anchor"
    );
    let second = history_prefix(&requests[1]);
    assert_eq!(
        second.len(),
        2,
        "round 2 carries the edited prefix and its suffix: {second:?}"
    );
    assert_eq!(
        second[0],
        json!({"role": "user", "content": "summarised context"}),
        "the edit replaced the first unit with its message"
    );
    let third = history_prefix(&requests[2]);
    assert_eq!(
        third.len(),
        3,
        "round 3 follows the prefix derived from round 2"
    );
    // The committed branch of round 1 was NOT rewritten: the edit lived in a
    // new node. Without the field the very same round carries the original
    // first unit.
    let control_transport = scripted();
    let mut control_trigger = external_trigger("go", json!({"shared": true}));
    control_trigger["limits"]["budget"] = json!({"rpm_class": "shared"});
    let doc = json!({"model": model_section(), "triggers": [control_trigger]});
    let (mut control, _) = boot(doc, Arc::new(control_transport.clone()));
    let mut now2 = NOW;
    run_round(&mut control, "go", &mut now2);
    now2 += 10_000;
    run_round(&mut control, "go", &mut now2);
    assert!(
        !serde_json::to_string(&control_transport.requests()[1].input)
            .unwrap()
            .contains("summarised context"),
        "without context.edit the original committed unit stays in the prefix"
    );
    // Explicit archive edit node: the archive recorded a new immutable node.
    #[cfg(feature = "sqlite")]
    {
        let head = host.archive().head(Some(handles[0]));
        assert!(head.is_some(), "the edited prefix is filed in the archive");
    }
    host.shutdown();
    control.shutdown();
}

#[test]
fn edit_and_append_context_policies_diverge_on_the_next_request_while_the_earlier_branch_stays_readable() {
    let done = Step::Event(TransportEvent::Completed { usage: None });
    let three_rounds = || {
        ScriptedTransport::new(vec![
            vec![
                Step::Event(TransportEvent::TextDelta("first-output".to_owned())),
                done.clone(),
            ],
            vec![
                Step::Event(TransportEvent::TextDelta("second-output".to_owned())),
                done.clone(),
            ],
            vec![
                Step::Event(TransportEvent::TextDelta("third-output".to_owned())),
                done.clone(),
            ],
        ])
    };
    let edit_transport = three_rounds();
    let mut edit_trigger = external_trigger("go", json!({"rpm_class": "shared"}));
    edit_trigger["context"] = json!({
        "follow": true,
        "edit": [{"Edit": [1, "summary of earlier context"]}]
    });
    let mut edit_doc = json!({"model": model_section(), "triggers": [edit_trigger]});
    #[cfg(feature = "sqlite")]
    let _edit_checkpoint = durable_trigger_checkpoint(&mut edit_doc, "edit-append");
    let (mut edit_host, edit_handles) = boot(edit_doc, Arc::new(edit_transport.clone()));
    let append_transport = three_rounds();
    let mut append_trigger = external_trigger("go", json!({"rpm_class": "shared"}));
    append_trigger["context"] = json!({"follow": true});
    let (mut append_host, _append_handles) = boot(
        json!({"model": model_section(), "triggers": [append_trigger]}),
        Arc::new(append_transport.clone()),
    );

    let mut edit_now = NOW;
    let mut append_now = NOW;
    run_round_durable(&mut edit_host, "go", &mut edit_now);
    edit_now += 10_000;
    #[cfg(feature = "sqlite")]
    let archived_first = {
        assert!(
            edit_host.archive().await_writes(Duration::from_millis(1_000)),
            "the first commit is visible before the edit derives from it"
        );
        let edited_head = edit_host
            .archive()
            .head(Some(edit_handles[0]))
            .expect("the first commit and its derived edit node");
        let archive = edit_host.harness_mut().archive_mut().expect("the harness reads the same archive");
        let first_node = archive
            .node(edited_head)
            .unwrap()
            .expect("edit node record")
            .edited_from
            .expect("the context edit derives from the round-1 commit node");
        let items: Vec<String> = archive
            .load(first_node)
            .unwrap()
            .items()
            .map(|item| item.to_string())
            .collect();
        assert!(
            items.iter().any(|item| item.contains("look at the screen go")),
            "the first committed node holds the original prompt: {items:?}"
        );
        assert!(
            items.iter().any(|item| item.contains("first-output")),
            "the first committed node holds the round-1 output: {items:?}"
        );
        assert!(
            !items.iter().any(|item| item.contains("summary of earlier context")),
            "the original node was not edited in place: {items:?}"
        );
        let parent = archive.node(first_node).unwrap().expect("node record").parent;
        (first_node, items, parent)
    };
    run_round(&mut append_host, "go", &mut append_now);
    append_now += 10_000;
    for _ in 0..2 {
        run_round_durable(&mut edit_host, "go", &mut edit_now);
        edit_now += 10_000;
        run_round(&mut append_host, "go", &mut append_now);
        append_now += 10_000;
    }

    let edit_requests = edit_transport.requests();
    let append_requests = append_transport.requests();
    assert_eq!(
        (edit_requests.len(), append_requests.len()),
        (3, 3),
        "three scripted rounds per policy"
    );
    assert_eq!(
        edit_requests[0].input, append_requests[0].input,
        "both policies start from the same prefix"
    );
    let summary = json!({"role": "user", "content": "summary of earlier context"});
    // The outbound timing suffix is recomputed each round, so compare the
    // committed history item from round 2 onward rather than round 1's suffix.
    let append_first = append_requests[1].input[0].clone();
    assert_ne!(append_first, summary);
    assert!(
        append_first.to_string().contains("look at the screen go"),
        "the append policy keeps the original prompt: {append_first}"
    );
    for round in 0..3 {
        assert_eq!(
            edit_requests[round].input.len(),
            append_requests[round].input.len(),
            "the edit replaces one item with one message, round {round}"
        );
    }
    for round in 1..3 {
        assert_eq!(
            edit_requests[round].input[0], summary,
            "the edit policy starts round {round} from the summary"
        );
        assert_eq!(
            append_requests[round].input[0], append_first,
            "the append policy keeps the original first item in round {round}"
        );
        let edit_text = serde_json::to_string(&edit_requests[round].input).unwrap();
        let append_text = serde_json::to_string(&append_requests[round].input).unwrap();
        let previous = if round == 1 { "first-output" } else { "second-output" };
        assert!(
            edit_text.contains(previous),
            "the edit policy keeps the previous commit's output in round {round}: {edit_text}"
        );
        assert!(
            append_text.contains(previous),
            "the append policy keeps the previous commit's output in round {round}: {append_text}"
        );
        assert!(
            !append_text.contains("summary of earlier context"),
            "the append policy never introduces the edit summary"
        );
    }
    assert!(
        edit_host
            .bus()
            .snapshot(0)
            .iter()
            .all(|event| event.kind != EventKind::Other("context.edit.refused".to_owned())),
        "the edit was accepted in each round"
    );

    #[cfg(feature = "sqlite")]
    {
        let (first_node, first_items, first_parent) = archived_first;
        assert!(
            edit_host.archive().await_writes(Duration::from_millis(1_000)),
            "the later commits and edits are visible"
        );
        let latest = edit_host
            .archive()
            .head(Some(edit_handles[0]))
            .expect("the latest node");
        assert_ne!(latest, first_node, "the edit policy descended into later nodes");
        let latest_branch = edit_host.archive().branch_root(latest).unwrap();
        let first_branch = edit_host.archive().branch_root(first_node).unwrap();
        let archive = edit_host.harness_mut().archive_mut().expect("the harness reads the same archive");
        let after: Vec<String> = archive
            .load(first_node)
            .unwrap()
            .items()
            .map(|item| item.to_string())
            .collect();
        assert_eq!(after, first_items, "the earlier committed node is unchanged after the edits");
        assert_eq!(
            archive.node(first_node).unwrap().expect("node record").parent,
            first_parent,
            "the earlier node's parent is unchanged"
        );
        assert!(
            !archive.chain(latest).unwrap().contains(&first_node),
            "the edited branch does not descend from or rewrite the earlier archive branch"
        );
        assert_ne!(
            latest_branch, first_branch,
            "the edit policy and the earlier committed node live on different branches"
        );
    }
    edit_host.shutdown();
    append_host.shutdown();
}

#[test]
fn a_context_edit_that_runs_past_the_prefix_is_reported_and_does_not_change_it() {
    let transport = scripted();
    let mut trigger = external_trigger("go", json!({"rpm_class": "shared"}));
    trigger["context"] = json!({"follow": true, "edit": [{"Delete": 9}]});
    let doc = json!({"model": model_section(), "triggers": [trigger]});
    let (mut host, _) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    now += 10_000;
    run_round(&mut host, "go", &mut now);
    let refused: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("context.edit.refused".to_owned()))
        .collect();
    assert!(
        !refused.is_empty(),
        "an edit that does not fit is reported, not silent"
    );
    assert_eq!(
        history_prefix(&transport.requests()[1]).len(),
        2,
        "the unedited committed prefix is kept when the edit cannot apply"
    );
    host.shutdown();
}

// ---------------------------------------------------------------------------
// 1. target.program.version
// ---------------------------------------------------------------------------

fn program_limits() -> ProgramLimits {
    ProgramLimits {
        concurrency: NonZeroUsize::new(4).unwrap(),
        pending_per_trigger: NonZeroUsize::new(8).unwrap(),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    }
}

fn program_config(id: u64, version: Option<u64>, function: &str, channel: &str) -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id,
        version,
        function: function.to_owned(),
    });
    config.limits.max_fires = Some(1000);
    config.limits.expires_at_us = Some(FAR);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config
}

fn entry(_program: u64, _name: &str) -> Entry {
    Entry {
        access: Access::Concurrent(NonZeroUsize::new(4).unwrap()),
        default: ProgramPolicy::Ordered,
        rights: Rights::ALL,
    }
}

fn kernel_with_two_versions() -> (Kernel, u64, u64) {
    let mut k = Kernel::new(8);
    assert!(k.install_program_versioned(17, 1, program_limits()));
    assert!(k.export(17, "go", entry(17, "go")).is_some());
    assert!(k.install_program_versioned(18, 2, program_limits()));
    assert!(k.export(18, "go", entry(18, "go")).is_some());
    (k, 17, 18)
}

#[test]
fn a_pinned_program_version_must_match_before_registration_and_before_every_round() {
    let (mut k, _, _) = kernel_with_two_versions();
    let now = 100;
    // Wrong version: refused at registration with the concrete versions.
    let wrong = program_config(17, Some(2), "go", "go");
    let error = k
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(wrong), now)
        .expect_err("a wrong version does not register");
    assert!(
        error
            .to_string()
            .contains("program 17 is version 1, the trigger pins version 2"),
        "{error}"
    );
    // Matching pin: registers and runs.
    let pinned = program_config(17, Some(1), "go", "go");
    let h = k
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(pinned.clone()), now)
        .expect("the matching pin registers");
    let t = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            1,
            || true,
        )
        .expect("fires on the pinned version");
    assert_eq!(
        t.target().program_id(),
        Some(17),
        "the round runs on the pinned program revision"
    );
    k.fail(t);
    // The host bumps the revision in place: the pinned Trigger is refused
    // before its next round starts and the reason is recorded.
    assert!(k.set_program_version(17, 2));
    assert!(
        k.trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into()
            },
            2,
            || true
        )
        .is_none(),
        "a stale pin does not start a round"
    );
    let state = k.state(h).expect("the instance is still observable");
    assert!(
        state.last_error().is_some_and(|reason| reason.contains("version 2") && reason.contains("pins version 1")),
        "{:?}",
        state.last_error()
    );
    // The same edit that moves the pin to the new version is accepted at
    // replacement time only when the installed revision matches it.
    let mut moved = pinned.clone();
    moved.target.program.as_mut().unwrap().version = Some(3);
    assert!(
        k.replace_config(h, Arc::new(moved), ConfigVersion::new(2).unwrap(), 3)
            .is_err(),
        "an unknown version cannot be installed by replacement"
    );
    let mut fixed = pinned;
    fixed.target.program.as_mut().unwrap().version = Some(2);
    k.replace_config(h, Arc::new(fixed), ConfigVersion::new(2).unwrap(), 3)
        .expect("the matching version replaces");
    let t = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            4,
            || true,
        )
        .expect("the new pin fires");
    assert_eq!(k.program_version(17), Some(2));
    k.fail(t);
}

// This route switch uses the Windows managed-program API. The surrounding
// trigger wiring remains cross-platform and continues to compile and run on
// Unix.
#[cfg(windows)]
#[test]
fn a_program_version_switch_keeps_in_flight_rounds_on_the_old_revision_and_refuses_pinned_triggers()
{
    let (mut k, from, to) = kernel_with_two_versions();
    let now = 100;
    let h = k
        .register_config(
            0,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(program_config(from, None, "go", "go")),
            now,
        )
        .expect("an unpinned trigger follows the host's current revision");
    let old = k.resolve(from, "go").unwrap();
    let in_flight = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            1,
            || true,
        )
        .expect("the first round fires");
    assert_eq!(
        in_flight.target(),
        old,
        "the in-flight round holds the old target"
    );
    assert_eq!(
        k.retarget_program(from, to),
        Some(1),
        "the host switches the program revision"
    );
    // The switch is parked behind the in-flight round: the slot still reports
    // the old target, the in-flight turn keeps it.
    assert_eq!(k.target(h), Some(old));
    assert_eq!(in_flight.target(), old);
    k.fail(in_flight);
    let new = k.resolve(to, "go").unwrap();
    assert_eq!(
        k.target(h),
        Some(new),
        "after the old round drained the new revision is the target"
    );
    let next = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            3,
            || true,
        )
        .expect("the new round fires");
    assert_eq!(next.target(), new, "new rounds go to the new revision");
    k.fail(next);
    // A pinned trigger is not moved by a host switch: the switch is refused
    // as a whole rather than silently moving a fixed version to another one.
    let pinned = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(program_config(from, Some(1), "go", "go2")),
            now,
        )
        .expect("a trigger pinned to the old revision registers");
    assert_eq!(
        k.retarget_program(from, to),
        None,
        "a pinned trigger blocks the switch"
    );
    assert_eq!(
        k.target(pinned),
        Some(k.resolve(from, "go").unwrap()),
        "the pinned trigger stays on its fixed version"
    );
    // Repoint the pinned Trigger explicitly through a configuration edit with
    // the matching version: the drain waits for its in-flight round.
    let mut moved: TriggerConfig = k.config(pinned).unwrap().as_ref().clone();
    moved.target.program.as_mut().unwrap().id = to;
    moved.target.program.as_mut().unwrap().version = Some(2);
    let active = k
        .trigger(
            pinned,
            Event::ExternalChannel {
                channel: "go2".into(),
            },
            4,
            || true,
        )
        .expect("the pinned round fires");
    k.replace_config(pinned, Arc::new(moved), ConfigVersion::new(2).unwrap(), 5)
        .expect("the matching repoint is accepted");
    assert_eq!(
        k.target(pinned),
        Some(k.resolve(from, "go").unwrap()),
        "the repoint waits for the old round"
    );
    k.fail(active);
    assert_eq!(
        k.target(pinned),
        Some(new),
        "then it runs on the new revision"
    );
}

#[test]
fn the_formal_config_pins_the_kernel_program_version_and_refuses_an_unknown_one() {
    let good = json!({
        "model": model_section(),
        "programs": {"trusted": ["kernel"]},
        "triggers": [{
            "source": {"kind": "external", "external": {"channel": "go"}},
            "target": {"kind": "program", "program": {"id": 18446744073709551615u64, "version": 1, "function": "display"}},
            "rights": ["fire", "renew", "commit", "run", "tts", "hud", "view", "inference", "signal", "message", "condition", "frequency", "capture"],
            "limits": {"max_fires": 10, "expires_at_us": FAR, "budget": {"rpm_class": "shared"}},
            "lifecycle": {"renew_mode": "auto"}
        }]
    });
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(good.clone(), transport);
    assert_eq!(
        host.kernel().program_version(18446744073709551615u64),
        Some(1)
    );
    assert_eq!(handles.len(), 1);
    host.shutdown();
    let mut bad = good.clone();
    bad["triggers"][0]["target"]["program"]["version"] = json!(7);
    let config = parse_doc(bad.clone());
    let planned = config
        .resolve(NOW)
        .expect("the plan resolves; the refusal is at binding")
        .triggers;
    let device = Arc::new(RecordingDevice::default());
    let mut host = Host::new(config, HostDeps::new(device));
    let error = host
        .register(
            planned[0].slot,
            planned[0].ring,
            planned[0].rights,
            planned[0].config.clone(),
            NOW,
        )
        .expect_err("an unknown pinned version is refused before any round");
    let text = error.to_string();
    assert!(
        text.contains("program") && text.contains("version 7"),
        "{text}"
    );
    host.shutdown();
}

// ---------------------------------------------------------------------------
// 5. inference.tool_search
// ---------------------------------------------------------------------------

#[test]
fn functions_menu_tracks_builtin_revocation_regrant_and_rights_on_the_next_request() {
    use hyperreactor_kernel::{entries::Builtin, triggers::Target};
    let mut trigger = external_trigger("go", json!(null));
    trigger["input"]["tools"]["tail"] = json!(["speak", "hold_key", "click", "scroll_at"]);
    trigger["rights"] = json!(["fire", "renew", "commit", "run", "tts", "hid", "inference"]);
    let done = Step::Event(TransportEvent::Completed {usage: None});
    let transport = ScriptedTransport::new(vec![vec![done]; 3]);
    let doc = json!({"model": model_section(), "triggers": [trigger]});
    let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
    let caller = handles[0];
    let mut now = NOW;
    let key = Target::Kernel(Builtin::HoldKey);
    let point = Target::Kernel(Builtin::ScrollAt);
    run_round(&mut host, "go", &mut now);
    assert!(host.kernel_mut().set_call_grant(caller, key, false));
    // The unrelated Scroll entry cannot stand in for the only offered form.
    assert!(host.kernel_mut().set_call_grant(caller, point, false));
    run_round(&mut host, "go", &mut now);
    assert!(host.kernel_mut().set_call_grant(caller, key, true));
    assert!(host.kernel_mut().set_call_grant(caller, point, true));
    assert!(host.kernel_mut().set_call_grant(caller, Target::Kernel(Builtin::Scroll), false));
    assert!(host.kernel_mut().revoke(None, caller, Rights::TTS, |_, _, _| true));
    run_round(&mut host, "go", &mut now);
    let actual: Vec<_> = transport.requests().iter().map(|request| {
        let tools = request.tools.as_deref().unwrap();
        ["key_down", "hold_key", "speak", "click", "tg", "scroll"]
            .map(|name| tools.iter().any(|t| t["name"] == name))
    }).collect();
    assert_eq!(actual, [
        [true, true, true, true, true, true],
        [false, false, true, true, true, false],
        [true, true, false, true, true, true],
    ]);
    host.shutdown();
}

#[test]
fn target_output_search_intersects_the_fired_allowlist_and_live_grants() {
    use hyperreactor_kernel::{entries::Builtin, triggers::Target};
    let mut trigger = external_trigger("go", json!(null));
    trigger["inference"]["tool_search"] = json!("on");
    trigger["input"]["tools"]["tail"] = json!(["type", "fill_at", "scroll", "scroll_at", "click"]);
    trigger["output"]["actions"] = json!(["fill_at", "scroll_at"]);
    trigger["rights"] = json!(["fire", "renew", "commit", "run", "hid", "inference"]);
    trigger["context"] = json!({"follow":true});
    let done = Step::Event(TransportEvent::Completed {usage: None});
    let transport = ScriptedTransport::new(vec![
        vec![search_step("point", "fill scroll click"), done.clone()],
        vec![done],
    ]);
    let (mut host, handles) = boot(
        json!({"model": model_section(), "triggers": [trigger]}), Arc::new(transport.clone()),
    );
    assert!(host.kernel_mut().set_call_grant(handles[0], Target::Kernel(Builtin::ScrollAt), false));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    run_round(&mut host, "go", &mut now);
    let requests = transport.requests();
    let history = &requests[1].input;
    let i = history.iter().position(|item| item["call_id"] == "point").unwrap();
    let tools = history[i + 1]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0]["name"], "fill");
    let fields = &tools[0]["parameters"]["properties"];
    assert!(fields.get("id").is_none() && fields.get("x").is_some() && fields.get("y").is_some());
    host.shutdown();
}

#[test]
fn tool_search_observes_entry_revocation_without_rewriting_paired_history() {
    use hyperreactor_kernel::{entries::Builtin, triggers::Target};
    let mut trigger = external_trigger("go", json!(null));
    trigger["inference"]["tool_search"] = json!("on");
    trigger["input"]["tools"]["tail"] = json!(["speak", "click", "scroll_at", "fill_at"]);
    trigger["rights"] = json!(["fire", "renew", "commit", "run", "tts", "hid", "inference"]);
    trigger["context"] = json!({"follow":true});
    let done = Step::Event(TransportEvent::Completed {usage: None});
    let transport = ScriptedTransport::new(vec![
        vec![search_step("blocked", "speak click scroll_at fill_at"), done.clone()],
        vec![search_step("restored", "speak click scroll fill"), done.clone()],
        vec![done],
    ]);
    let (mut host, handles) = boot(json!({"model": model_section(), "triggers": [trigger]}), Arc::new(transport.clone()));
    let mut now = NOW;
    let speak = Target::Kernel(Builtin::Speak);
    assert!(host.kernel_mut().set_call_grant(handles[0], Target::Kernel(Builtin::Type), false));
    for allowed in [false, true] {
        assert!(host.kernel_mut().set_call_grant(handles[0], speak, allowed));
        run_round(&mut host, "go", &mut now);
    }
    run_round(&mut host, "go", &mut now);
    let requests = transport.requests();
    for request in &requests {
        assert!(!request.tools.as_ref().unwrap().iter().any(|t| t["name"] == "scroll" || t["name"] == "fill"));
    }
    for (n, id, spoken) in [(1, "blocked", false), (2, "blocked", false), (2, "restored", true)] {
        let history = &requests[n].input;
        let i = history.iter().position(|item| item["call_id"] == id).unwrap();
        let answer = &history[i+1];
        assert_eq!(answer["type"], "tool_search_output");
        assert_eq!(answer["call_id"], id);
        let tools = answer["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["name"] == "click"));
        for name in ["scroll", "fill"] {
            let targets: Vec<_> = tools.iter().filter(|t| t["name"] == name).collect();
            assert_eq!(targets.len(), 1);
            let params = &targets[0]["parameters"];
            assert!(params["properties"].get("id").is_none());
            for key in ["x", "y", "text"] {
                assert!(params["properties"].get(key).is_some());
                assert!(params["required"].as_array().unwrap().iter().any(|n| n == key));
            }
        }
        assert_eq!(tools.iter().any(|t| t["name"] == "speak"), spoken);
    }
    host.shutdown();
}

fn search_step(id: &str, query: &str) -> Step {
    use hyperreactor_kernel::transport::{ResponseMapper, SseFrame};
    let frame = SseFrame {
        event: "response.output_item.done".into(),
        id: None,
        data: json!({"type":"response.output_item.done","item":{
            "type":"tool_search_call","call_id":id,"execution":"client","arguments":{"query":query},
            "tools":[{"type":"function","name":"injected"}]
        }}).to_string(),
    };
    let mut events = Vec::new();
    let _ = ResponseMapper::new().map(&frame, &mut events);
    assert_eq!(events.len(), 1);
    Step::Event(events.pop().unwrap())
}

#[test]
fn context_edit_preserves_tool_pairs_or_keeps_the_unedited_prefix() {
    let next_input = |follow: bool, edit: Value, refused: bool| {
        let mut trigger = external_trigger("go", json!(null));
        trigger["inference"]["tool_search"] = json!("on");
        trigger["input"]["tools"]["tail"] = json!(["speak"]);
        trigger["rights"] = json!(["fire", "renew", "commit", "run", "tts", "inference"]);
        trigger["context"] = json!({"follow": follow, "edit": edit});
        let done = Step::Event(TransportEvent::Completed { usage: None });
        let transport = ScriptedTransport::new(vec![
            vec![
                search_step("lookup", "speak"),
                Step::Event(TransportEvent::TextDelta("work log".to_owned())),
                done.clone(),
            ],
            vec![done],
        ]);
        let mut doc = json!({"model": model_section(), "triggers": [trigger]});
        #[cfg(feature = "sqlite")]
        let _checkpoint = durable_trigger_checkpoint(&mut doc, "edit-preserves");
        let (mut host, handles) = boot(doc, Arc::new(transport.clone()));
        let mut now = NOW;
        run_round_durable(&mut host, "go", &mut now);
        let events = host.bus().snapshot(0);
        assert_eq!(
            events
                .iter()
                .filter(|e| {
                    e.kind.as_str() == "context.edit.refused" && e.trigger == Some(handles[0])
                })
                .count(),
            usize::from(refused),
            "follow={follow}, edit={edit}"
        );
        let commit = events
            .iter()
            .find(|e| e.kind == EventKind::RoundCommitted)
            .unwrap();
        assert_eq!(commit.data["cache_receipt"], false);
        assert!(commit.data["cache_hit_tokens"].is_null());
        // Pin the suffix clock across policies regardless of worker timing.
        now = NOW + 5_000_000;
        run_round_durable(&mut host, "go", &mut now);
        host.shutdown();
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].input.len(), 1);
        requests[1].input.clone()
    };

    let append = next_input(true, json!([]), false);
    assert_eq!(append.len(), 5);
    assert_eq!(append[1]["type"], "tool_search_call");
    assert_eq!(append[2]["type"], "tool_search_output");
    assert_eq!(append[1]["call_id"], "lookup");
    assert_eq!(append[2]["call_id"], "lookup");
    assert_eq!(append[3]["role"], "assistant");
    let local = next_input(true, json!([{"Keep":3},{"Edit":[1,"brief"]}]), false);
    assert_eq!(local[..3], append[..3]);
    assert_eq!(local[3], json!({"role":"user","content":"brief"}));
    assert_eq!(local[4..], append[4..]);
    let folded = next_input(true, json!([{"Keep":1},{"Edit":[2,"searched"]}]), false);
    assert_eq!(folded[0], append[0]);
    assert_eq!(folded[1], json!({"role":"user","content":"searched"}));
    assert_eq!(folded[2..], append[3..]);
    for keep in [1, 2] {
        let split = json!([{"Keep":keep},{"Delete":1}]);
        assert_eq!(next_input(true, split.clone(), true), append);
        assert_eq!(next_input(false, split, false), append[4..]);
    }
}

#[test]
fn tool_search_pairs_a_client_call_with_only_the_live_tail_and_replays_on_next_fire() {
    let mut on = external_trigger("go", json!(null));
    on["inference"]["tool_search"] = json!("on");
    on["input"]["tools"]["tail"] = json!(["speak", "click"]);
    on["rights"] = json!(["fire", "renew", "commit", "run", "tts", "inference"]);
    on["context"] = json!({"follow":true});
    let doc = json!({"model": model_section(), "triggers": [on]});
    let done = Step::Event(TransportEvent::Completed {usage: None});
    let transport = ScriptedTransport::new(vec![
        vec![search_step("one", "speak click"), search_step("two", "click"), done.clone()],
        vec![done],
    ]);
    let (mut host, _) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let tools = requests[0].tools.as_deref().unwrap();
    assert!(tools.iter().any(|t| t["type"] == "tool_search" && t["execution"] == "client"));
    assert!(!tools.iter().any(|t| t["name"] == "speak" || t["name"] == "click"));
    run_round(&mut host, "go", &mut now);
    let requests = transport.requests();
    let history = &requests[1].input;
    for (id, count) in [("one", 1), ("two", 0)] {
        let i = history.iter().position(|item| item["call_id"] == id).unwrap();
        assert_eq!(history[i]["type"], "tool_search_call");
        assert!(history[i].get("tools").is_none());
        let result = &history[i+1];
        assert_eq!(result["call_id"], id);
        assert_eq!(result["type"], "tool_search_output");
        assert_eq!(result["tools"].as_array().unwrap().len(), count);
        if count != 0 {
            assert_eq!(result["tools"][0]["name"], "speak");
        }
    }
    host.shutdown();
}

#[test]
fn tool_search_unsolicited_or_duplicate_calls_leave_no_search_history() {
    for mode in ["off", "on"] {
        let mut trigger = external_trigger("go", json!(null));
        trigger["inference"]["tool_search"] = json!(mode);
        trigger["context"] = json!({"follow":true});
        let doc = json!({"model":model_section(), "triggers":[trigger]});
        let call = Step::Event(TransportEvent::ItemDone(json!({
            "type":"tool_search_call","call_id":"dup","execution":"client","arguments":{"query":"click"}
        })));
        let mut first = vec![call.clone()];
        if mode == "on" {
            first.push(call);
        }
        let done = Step::Event(TransportEvent::Completed {usage:None});
        first.push(done.clone());
        let transport = ScriptedTransport::new(vec![first, vec![done]]);
        let (mut host, _) = boot(doc, Arc::new(transport.clone()));
        let mut now = NOW;
        run_round(&mut host, "go", &mut now);
        run_round(&mut host, "go", &mut now);
        assert_eq!(transport.requests()[1].input.len(), 1, "failed turn committed in {mode}");
        host.shutdown();
    }
}

#[test]
fn tool_search_off_keeps_the_default_menu() {
    // off is the accepted default and sends no tool_search declaration.
    let transport = scripted();
    let doc = json!({"model": model_section(), "triggers": [external_trigger("go", json!({"rpm_class": "shared"}))]});
    let (mut host, _) = boot(doc, Arc::new(transport.clone()));
    let mut now = NOW;
    run_round(&mut host, "go", &mut now);
    let tools = transport.requests()[0].tools.clone().unwrap_or_default();
    assert!(
        tools
            .iter()
            .all(|tool| tool["type"] != "tool_search" && tool["name"] != "tool_search")
    );
    host.shutdown();
}

#[test]
fn tool_search_toggle_refreshes_an_existing_recipe_both_ways() {
    // Below the formal host (which refuses `on` until the client round trip is
    // wired), the kernel recipe must follow a hot edit of the field: the
    // initial binding is honoured and both directions of the switch refresh
    // the existing recipe.
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "go".to_owned(),
    });
    config.target.kind = TargetKind::Llm;
    config.inference.protocol = Protocol::Functions;
    config.inference.tool_search = ToolSearch::On;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "go".into(),
        ..Default::default()
    }];
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(FAR);
    config.lifecycle.renew_mode = RenewMode::Auto;
    let now = NOW;
    let mut k = Kernel::new(4);
    let h = k
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config.clone()), now)
        .expect("the model trigger registers");
    let prefix = CachePoint::committed(
        vec![],
        vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    assert!(k.bind_config_prompt(h, prefix));
    let turn = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            1,
            || true,
        )
        .unwrap();
    assert!(
        k.can_search_tools(&turn),
        "the initial binding enabled tool search"
    );
    k.fail(turn);
    let off = {
        let mut next: TriggerConfig = k.config(h).unwrap().as_ref().clone();
        next.inference.tool_search = ToolSearch::Off;
        next
    };
    k.replace_config(h, Arc::new(off.clone()), ConfigVersion::new(2).unwrap(), 2)
        .expect("hot edit off");
    let turn = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            3,
            || true,
        )
        .unwrap();
    assert!(
        !k.can_search_tools(&turn),
        "the existing recipe follows the edit to off"
    );
    k.fail(turn);
    let on = {
        let mut next = off;
        next.inference.tool_search = ToolSearch::On;
        next
    };
    k.replace_config(h, Arc::new(on), ConfigVersion::new(3).unwrap(), 4)
        .expect("hot edit on");
    let turn = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            5,
            || true,
        )
        .unwrap();
    assert!(
        k.can_search_tools(&turn),
        "the existing recipe follows the edit back to on"
    );
    k.fail(turn);
}

// ---------------------------------------------------------------------------
// 4. input.blocks[*].sample_at: configuration-time refusals
// ---------------------------------------------------------------------------

fn sampled_trigger(sample_at: &str, window: Value) -> Value {
    json!({
        "source": {"kind": "external", "external": {"channel": "go"}},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "none"},
        "input": {
            "blocks": [
                {"kind": "text", "text": "look"},
                {"kind": "image", "source": "feed:1", "sample_at": sample_at}
            ],
            "tools": {"core": true, "tail": []}
        },
        "capture": {"feeds": [{"id": 1, "window": window}]},
        "limits": {"max_fires": 10000, "expires_at_us": FAR, "budget": {"rpm_class": "shared"}},
        "lifecycle": {"renew_mode": "auto"}
    })
}

#[test]
fn sample_at_history_needs_a_historical_feed_window_and_conflicts_are_refused() {
    let latest = json!({"latest": {"count": 1, "max_age_ms": 1000}});
    let range = json!({"range_ms": [-500, 0], "fps": 10.0});
    // history on a latest window has no range to sample: refused explicitly.
    let doc =
        json!({"model": model_section(), "triggers": [sampled_trigger("history", latest.clone())]});
    let config = parse_doc(doc.clone());
    let errors = config
        .resolve(NOW)
        .expect_err("history over a latest window is refused");
    assert!(
        errors.iter().any(
            |error| error.path == "triggers[0].input.blocks[1].sample_at"
                && error.message.contains("history_window")
        ),
        "{errors:?}"
    );
    // history over a range window resolves.
    let good =
        json!({"model": model_section(), "triggers": [sampled_trigger("history", range.clone())]});
    let config = parse_doc(good.clone());
    assert!(
        config.resolve(NOW).is_ok(),
        "history over a historical window resolves"
    );
    // Two enabled image blocks on the same feed with different sample_at:
    // refused at configuration time instead of silently ignoring the second.
    let mut conflict = sampled_trigger("event", range.clone());
    conflict["input"]["blocks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "image", "source": "feed:1", "sample_at": "history"}));
    let doc = json!({"model": model_section(), "triggers": [conflict]});
    let config = parse_doc(doc.clone());
    let errors = config
        .resolve(NOW)
        .expect_err("conflicting sample_at on one feed is refused");
    assert!(
        errors.iter().any(
            |error| error.path == "triggers[0].input.blocks[1].sample_at"
                && error.message.contains("different sample_at")
        ),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(
            |error| error.path == "triggers[0].input.blocks[2].sample_at"
                && error.message.contains("different sample_at")
        ),
        "both conflicting blocks are named: {errors:?}"
    );
    // A sourced block whose payload is produced at request time keeps the
    // contract's acceptance of sample_at (an existing regression asserts it);
    // the host honours event/history/reference for image/video feed blocks
    // only. That remaining gap is recorded in the delivery note.
}

#[test]
fn sample_at_conflict_is_numeric_for_equivalent_feed_spellings() {
    let range = json!({"range_ms": [-500, 0], "fps": 10.0});
    // `feed:01` and `feed:1` name the same numeric feed: different modes on
    // them are one ambiguous feed and both blocks are refused.
    let mut conflict = sampled_trigger("history", range.clone());
    conflict["input"]["blocks"][1]["source"] = json!("feed:01");
    conflict["input"]["blocks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "video", "source": "feed:1", "sample_at": "event"}));
    let errors = parse_doc(json!({"model": model_section(), "triggers": [conflict]}))
        .resolve(NOW)
        .expect_err("equivalent feed spellings with different modes conflict");
    assert!(
        errors.iter().any(|error| error.path == "triggers[0].input.blocks[1].sample_at"
            && error.message.contains("different sample_at")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.path == "triggers[0].input.blocks[2].sample_at"
            && error.message.contains("different sample_at")),
        "{errors:?}"
    );
    // The same numeric spelling with the same mode resolves.
    let mut agreeing = sampled_trigger("event", range);
    agreeing["input"]["blocks"][1]["source"] = json!("feed:001");
    agreeing["input"]["blocks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"kind": "image", "source": "feed:1", "sample_at": "event"}));
    parse_doc(json!({"model": model_section(), "triggers": [agreeing]}))
        .resolve(NOW)
        .expect("equivalent numeric feed spellings agreeing on sample_at resolve");
}

// ---------------------------------------------------------------------------
// 6c. tg reincarnate of the unique voice / burst owner: the new generation
// takes over the binding; tg new/copy and fresh registers still refuse a
// second live owner.
// ---------------------------------------------------------------------------

fn system_manager(mut admin: Value) -> Value {
    admin["ring"] = json!("system");
    admin["identity"] = json!({"scope": "shared"});
    admin
}

#[test]
fn first_model_after_program_uses_the_effective_target_and_keeps_later_history() {
    use hyperreactor_kernel::host::program::{Body, EntrySpec, ProgramCtx, ProgramSpec};

    for parked in [false, true] {
        let mut worker = external_trigger("go", Value::Null);
        worker["identity"] = json!({"scope": "shared"});
        worker["rights"] = json!(["fire", "renew", "commit", "run", "inference", "view"]);
        let doc = parse_doc(json!({
            "model": model_section(),
            "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
        }));
        let mut planned = doc.resolve(NOW).unwrap().triggers;
        // This in-process entry is supplied by the embedding app via HostDeps.
        Arc::make_mut(&mut planned[0].config).target = program_config(17, None, "go", "go").target;
        let transport = ScriptedTransport::repeating(vec![
            Step::Event(TransportEvent::TextDelta("previous answer".into())),
            Step::Event(TransportEvent::Completed { usage: None }),
        ]);
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(NOW));
        deps.model = Some(Arc::new(transport.clone()));
        let (finish, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(gate);
        assert!(
            deps.programs
                .install(ProgramSpec::new(17, program_limits()).entry(EntrySpec {
                    name: "go".into(),
                    access: Access::Exclusive,
                    default: ProgramPolicy::Ordered,
                    rights: Rights::ALL,
                    body: Body::Thread(Arc::new(move |_: &mut ProgramCtx| {
                        gate.lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(5))
                            .unwrap();
                        Ok(())
                    })),
                }))
        );
        let mut host = Host::new(doc, deps);
        let worker = host.register_planned(&planned[0], NOW).unwrap();
        let manager = host.register_planned(&planned[1], NOW).unwrap();
        let label = host.trigger_label(worker);
        let model = format!(r#"set {label} {{"target":{{"kind":"llm","program":null}}}}"#);
        let mut now = NOW;
        host.step(now);
        host.allow_root(manager, worker, "read").unwrap();
        assert!(run_tg_probe(&mut host, manager, "admin", &model, now).is_err());
        assert_eq!(host.kernel().config_version(worker), Some(1));
        host.allow_root(manager, worker, "write").unwrap();
        assert!(
            host.kernel_mut()
                .revoke(None, worker, Rights::VIEW, |_, _, _| true)
        );
        if !parked {
            finish.send(()).unwrap();
            run_round(&mut host, "go", &mut now);
        } else {
            assert_eq!(host.deliver(channel_event("go"), now), 1);
            pump(&mut host, &mut now, |host| {
                host.bus()
                    .snapshot(0)
                    .iter()
                    .any(|e| e.kind == EventKind::ProgramStarted)
            });
        }
        assert!(transport.requests().is_empty());
        #[cfg(feature = "sqlite")]
        assert_eq!(host.archive().head(Some(worker)), None);
        run_tg_probe(&mut host, manager, "admin", &model, now).unwrap();
        if parked {
            assert_eq!(host.kernel().config_version(worker), Some(1));
            assert_eq!(host.deliver(channel_event("go"), now), 0);
            finish.send(()).unwrap();
            pump(&mut host, &mut now, |host| {
                host.kernel().config_version(worker) == Some(2)
            });
        }
        // An immediate edit must affect deliver even without an intervening step.
        run_round(&mut host, "go", &mut now);
        let requests = transport.requests();
        assert_eq!(requests.len(), 1, "first model request, parked={parked}");
        assert!(
            requests[0].input[0]
                .to_string()
                .contains("look at the screen go")
        );
        assert!(!host.kernel().permits(worker, Rights::VIEW));
        assert!(!host.kernel().permits(worker, Rights::RUN));
        #[cfg(feature = "sqlite")]
        {
            use hyperreactor_kernel::history::Verb;
            assert!(host.archive().await_writes(Duration::from_secs(1)));
            host.step(now);
            let archive = host.archive();
            let node = archive.head(Some(worker)).unwrap();
            let who = archive.principal_for(worker, planned[0].ring).unwrap();
            assert!(
                !archive
                    .authorized(&who, Verb::Edit)
                    .unwrap()
                    .contains(&node)
            );
        }

        let program = format!(
            "set {label} {}",
            json!({"target": planned[0].config.target})
        );
        run_tg_probe(&mut host, manager, "admin", &program, now).unwrap();
        finish.send(()).unwrap();
        run_round(&mut host, "go", &mut now);
        assert_eq!(transport.requests().len(), 1);
        run_tg_probe(&mut host, manager, "admin", &model, now).unwrap();
        run_round(&mut host, "go", &mut now);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .input
                .iter()
                .any(|item| item.to_string().contains("previous answer"))
        );
        assert_eq!(host.kernel().config_version(worker), Some(4));
        assert_eq!(
            host.bus()
                .snapshot(0)
                .iter()
                .filter(|event| {
                    event.trigger == Some(worker)
                        && event.kind == EventKind::ProgramFinished
                        && event.data["status"] == "finished"
                })
                .count(),
            2
        );
        host.shutdown();
    }
}

#[test]
fn first_model_after_program_never_substitutes_a_base_for_an_unresolved_anchor() {
    for anchor in ["base", "node:42", "self"] {
        let transport = scripted();
        let doc = json!({"model": model_section(), "triggers": []});
        let (mut host, _) = boot(doc, Arc::new(transport.clone()));
        assert!(host.kernel_mut().install_program(17, program_limits()));
        host.kernel_mut().export(17, "go", entry(17, "go")).unwrap();
        let program = program_config(17, None, "go", "go");
        let worker = host
            .register(0, Ring::Reactor, Rights::ALL, Arc::new(program), NOW)
            .unwrap();
        let mut config = (**host.kernel().config(worker).unwrap()).clone();
        config.target = Default::default();
        config.target.kind = TargetKind::Llm;
        config.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: "first model input".into(),
            ..BlockSpec::default()
        }];
        // Both edits are queued before the Host sees the first one.
        for version in [2, 3] {
            if version == 3 {
                config.limits.max_fires = Some(900);
                config.context.anchor = anchor.into();
            }
            host.kernel_mut()
                .replace_config(
                    worker,
                    Arc::new(config.clone()),
                    ConfigVersion::new(version).unwrap(),
                    NOW,
                )
                .unwrap();
        }
        let mut now = NOW;
        run_round(&mut host, "go", &mut now);
        let events = host.bus().snapshot(0);
        let aborted = events
            .iter()
            .find(|event| event.trigger == Some(worker) && event.kind == EventKind::RoundAborted);
        assert_eq!(
            transport.requests().len(),
            usize::from(anchor == "base"),
            "{aborted:?}"
        );
        assert_eq!(
            aborted.map(|event| &event.data["reason"]),
            (anchor != "base").then_some(&json!("input assembly failed: NoRecipe"))
        );
        if anchor != "base" {
            // Repair the same generation, or reuse the slot for a deliberately
            // unbound model owned by the embedding application.
            let (target, version) = if anchor == "self" {
                let kernel = host.kernel_mut();
                assert!(kernel.revoke(None, worker, Rights::ALL, |_, _, _| true));
                let fresh = kernel
                    .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config.clone()), now)
                    .unwrap();
                assert_ne!(fresh, worker);
                (fresh, 2)
            } else {
                (worker, 4)
            };
            config.context.anchor = "base".into();
            host.kernel_mut()
                .replace_config(
                    target,
                    Arc::new(config),
                    ConfigVersion::new(version).unwrap(),
                    now,
                )
                .unwrap();
            run_round(&mut host, "go", &mut now);
            assert_eq!(transport.requests().len(), usize::from(target == worker));
        }
        host.shutdown();
    }
}

#[test]
fn unloading_a_fire_only_stream_requires_explicit_full_revocation_even_after_expiry() {
    for stop_all in [false, true] {
        let transport = Arc::new(ManualTransport::default());
        let mut worker = external_trigger("go", Value::Null);
        worker["rights"] = json!(["fire"]);
        let expiry = NOW + 10_000_000;
        worker["limits"]["expires_at_us"] = json!(expiry);
        let doc = json!({"model": model_section(), "triggers": [worker]});
        let (mut host, handles) = boot(doc, transport.clone());
        let worker = handles[0];
        let mut now = NOW;
        assert_eq!(host.deliver(channel_event("go"), now), 1);
        pump(&mut host, &mut now, |_| transport.streams() == 1);
        let token = host.llm_rounds()[0].cancel.clone();
        let revoke = |host: &mut Host, bits| {
            assert!(host.kernel_mut().revoke(None, worker, bits, |_, _, _| true));
        };
        revoke(&mut host, Rights::RUN);
        revoke(&mut host, Rights::RUN);
        now = expiry + 1;
        host.step(now);
        host.step(now + 1);
        assert!(!token.is_cancelled(), "expiry alone must let the round finish");
        assert_eq!(host.kernel().rights(worker), Some(Rights::default()));
        if stop_all {
            revoke(&mut host, Rights::ALL);
            revoke(&mut host, Rights::RUN);
        } else {
            transport.complete(0);
        }
        now += 2;
        pump(&mut host, &mut now, |h| h.rounds().is_empty());
        assert_eq!(token.is_cancelled(), stop_all);
        assert_eq!(host.kernel().state(worker).unwrap().status(), Status::Expired);
        host.shutdown();
    }
}

#[test]
fn unloading_a_stream_releases_its_inputs_without_waiting_for_the_model() {
    for command in ["stop {} all", "delete {}"] {
        check_stream_unload(command, HoldState::Applied);
    }
}

#[test]
fn unloading_a_stream_withdraws_an_unstarted_device_action() {
    check_stream_unload("stop {} all", HoldState::Queued);
}

#[test]
fn unloading_a_stream_still_settles_a_started_device_action() {
    check_stream_unload("delete {}", HoldState::Started);
}

#[derive(PartialEq)]
enum HoldState {
    Queued,
    Started,
    Applied,
}

fn check_stream_unload(command: &str, hold: HoldState) {
    let transport = Arc::new(ManualTransport::default());
    let device = Arc::new(RecordingDevice::default());
    device.hold_acts(hold != HoldState::Applied);
    let mut worker = external_trigger("go", Value::Null);
    worker["identity"] = json!({"scope": "shared"});
    worker["rights"] = json!(["fire", "renew", "commit", "hid"]);
    worker["input"]["tools"]["tail"] = json!(["hold_key"]);
    let doc = json!({
        "model": model_section(),
        "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
    });
    let (mut host, handles) = boot_with_device(doc, transport.clone(), device.clone());
    let (worker, manager) = (handles[0], handles[1]);
    let config = host.kernel().config(worker).unwrap().clone();
    let rights = host.kernel().rights(worker).unwrap();
    grant_all_management(&mut host, manager, worker);
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    let id = host.llm_rounds()[0].id;
    let token = host.llm_rounds()[0].cancel.clone();
    let sink = transport.sinks.lock().unwrap()[0].clone();
    assert!(sink.send(TransportEvent::FunctionArgsDone {
        call_id: "held".into(),
        name: "hold_key".into(),
        arguments: json!({"text": "Shift"}).to_string(),
    }));
    let count = |host: &Host, kind: EventKind| {
        host.bus()
            .snapshot(0)
            .iter()
            .filter(|e| e.round == Some(id.get()) && e.kind == kind)
            .count()
    };
    if hold == HoldState::Applied {
        pump(&mut host, &mut now, |h| count(h, EventKind::EffectApplied) == 1);
    } else {
        pump(&mut host, &mut now, |_| device.held() == 1);
        if hold == HoldState::Started {
            assert!(device.start_held(device.held_tickets()[0]));
        }
    }

    // A separate open task must survive removal of this listener.
    assert_eq!(host.deliver(channel_event("admin"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 2);
    let line = command.replace("{}", &host.trigger_label(worker));
    run_tg_probe(&mut host, manager, "admin", &line, now).unwrap();
    assert!(host.next_wake_us().is_some_and(|at| at <= now + 1));
    host.step(now);
    assert!(token.is_cancelled(), "{line}");
    if hold == HoldState::Started {
        let old = host.llm_rounds().iter().find(|r| r.id == id).unwrap();
        assert!(!old.can_advance(host.kernel()), "wait for the real receipt");
        assert_eq!(count(&host, EventKind::RoundAborted), 0);
        device.start_acts();
    }
    pump(&mut host, &mut now, |h| {
        h.round(id).is_none() && count(h, EventKind::Other("input.released".into())) > 0
    });
    assert_eq!(device.held(), 0);
    assert_eq!(count(&host, EventKind::EffectApplied), usize::from(hold != HoldState::Queued));
    assert_eq!(count(&host, EventKind::EffectRejected), usize::from(hold == HoldState::Queued));
    assert_eq!(count(&host, EventKind::RoundAborted), 1);
    assert!(host.bus().snapshot(0).iter().any(|e| {
        e.round == Some(id.get())
            && e.kind.as_str() == "input.released"
            && e.data["requested"]["keys"] == json!(["Shift"])
    }));
    assert_eq!(host.llm_rounds().len(), 1);
    assert_eq!(host.llm_rounds()[0].source, manager);
    assert!(!host.llm_rounds()[0].cancel.is_cancelled());

    let next = host
        .register(worker.slot(), Ring::Reactor, rights, config, now)
        .unwrap();
    assert_ne!(next, worker);
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 3);
    transport.complete(0); // late response from the removed generation
    host.step(now);
    assert_eq!(host.llm_rounds().len(), 2);
    assert_eq!(count(&host, EventKind::RoundFinished), 0);
    transport.complete(1);
    transport.complete(2);
    pump(&mut host, &mut now, |h| h.rounds().is_empty());
    for source in [manager, next] {
        assert!(host.bus().snapshot(0).iter().any(|e| {
            e.trigger == Some(source) && e.kind == EventKind::RoundFinished
        }));
    }
    assert_eq!(device.acts().len(), 1);
    host.shutdown();
}

#[test]
fn refreshing_a_live_definition_preserves_withdrawn_self_permissions() {
    let transport = Arc::new(ManualTransport::default());
    let doc = json!({
        "model": model_section(),
        "triggers": [system_manager(external_trigger("admin", Value::Null))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let actor = handles[0];
    let label = host.trigger_label(actor);
    let read = format!("get {label}");
    let pause = format!("pause {label}");
    host.allow_root(actor, actor, "read").unwrap();
    run_tg_probe(&mut host, actor, "admin", &read, NOW).unwrap();
    assert!(host.harness().has(actor, actor, "pause"));
    assert!(host.harness().has(actor, actor, "new"));
    host.withdraw_root(actor, actor, "pause");
    host.withdraw_root(actor, actor, "new");
    assert!(run_tg_probe(&mut host, actor, "admin", &pause, NOW).is_err());

    // A trusted host edits the effective definition outside the command store.
    let mut next = (**host.kernel().config(actor).unwrap()).clone();
    next.limits.max_fires = Some(500);
    host.kernel_mut()
        .replace_config(actor, Arc::new(next), ConfigVersion::new(2).unwrap(), NOW)
        .unwrap();
    let got = run_tg_probe(&mut host, actor, "admin", &read, NOW).unwrap();
    assert_eq!(got["version"], 2);
    assert_eq!(got["config"]["limits"]["max_fires"], 500);
    let result = run_tg_probe(&mut host, actor, "admin", &pause, NOW);
    assert!(
        result.is_err(),
        "withdrawn permission unexpectedly returned: {result:?}"
    );
    assert!(!host.harness().has(actor, actor, "pause"));
    assert!(!host.harness().has(actor, actor, "new"));
    assert!(host.harness().has(actor, actor, "read"));
    assert_eq!(host.kernel().config_version(actor), Some(2));
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("admin"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    transport.complete(0);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());

    host.allow_root(actor, actor, "pause").unwrap();
    run_tg_probe(&mut host, actor, "admin", &pause, now).unwrap();
    assert_eq!(host.kernel().state(actor).unwrap().status(), Status::Paused);
    assert_eq!(host.deliver(channel_event("admin"), now), 0);
    assert_eq!(transport.streams(), 1);
}

fn edit_renewal_in_flight(from: &str, to: &str) -> (Host, Arc<ManualTransport>, Handle, u64) {
    let transport = Arc::new(ManualTransport::default());
    let mut worker = external_trigger("go", Value::Null);
    worker["identity"] = json!({"scope": "shared"});
    worker["context"] = json!({"follow": false});
    worker["lifecycle"]["renew_mode"] = json!(from);
    let doc = json!({
        "model": model_section(),
        "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let (worker, manager) = (handles[0], handles[1]);
    grant_all_management(&mut host, manager, worker);
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);

    let label = host.trigger_label(worker);
    let patch = json!({"v": 1, "lifecycle": {"renew_mode": to}});
    run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!("set {label} {patch}"),
        now,
    )
    .unwrap();
    assert_eq!(host.kernel().config_version(worker), Some(2));
    assert_eq!(host.rounds().iter().next().unwrap().version.get(), 1);
    (host, transport, worker, now)
}

fn edit_renewal_during_silent_round(from: &str, to: &str) {
    let (mut host, transport, worker, mut now) = edit_renewal_in_flight(from, to);
    transport.complete(0);
    pump(&mut host, &mut now, |host| {
        host.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.trigger == Some(worker) && e.kind == EventKind::RoundFinished)
    });
    let fired = host
        .bus()
        .snapshot(0)
        .into_iter()
        .find(|e| e.trigger == Some(worker) && e.kind == EventKind::RoundFinished)
        .unwrap();
    if from == "auto" {
        assert_eq!(fired.data["outcome"], "Continued");
        assert_eq!(
            host.kernel().state(worker).unwrap().status(),
            Status::Running
        );
        assert_eq!(transport.streams(), 1);
        // The next external event is the first round fired in explicit mode.
        assert_eq!(host.deliver(channel_event("go"), now), 1);
        pump(&mut host, &mut now, |_| transport.streams() == 2);
        transport.complete(1);
    } else {
        assert_eq!(fired.data["outcome"], "ScheduleGrace");
    }
    let expected = if from == "auto" { 3 } else { 2 };
    pump(&mut host, &mut now, |_| transport.streams() == expected);
    let starts: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.trigger == Some(worker) && e.kind == EventKind::RoundStarted)
        .collect();
    assert_eq!(starts.len(), expected);
    assert_eq!(starts[0].data["version"], 1);
    assert!(starts[1..].iter().all(|e| e.data["version"] == 2));
    assert_eq!(starts.iter().filter(|e| e.data["grace"] == true).count(), 1);
    assert_eq!(starts.last().unwrap().data["grace"], true);
    transport.complete(expected - 1);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    assert_eq!(transport.streams(), expected);
}

#[test]
fn silent_auto_round_keeps_its_renewal_after_tg_set_explicit() {
    edit_renewal_during_silent_round("auto", "explicit");
}

#[test]
fn silent_explicit_round_keeps_its_confirmation_after_tg_set_auto() {
    edit_renewal_during_silent_round("explicit", "auto");
}

#[test]
fn silent_explicit_round_cannot_request_grace_after_a_newer_auto_round_settles() {
    let (mut host, transport, worker, mut now) = edit_renewal_in_flight("explicit", "auto");
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 2);
    transport.complete(1);
    pump(&mut host, &mut now, |host| {
        host.rounds().iter().count() == 1
    });
    transport.complete(0);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    let outcomes: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.trigger == Some(worker) && e.kind == EventKind::RoundFinished)
        .map(|e| e.data["outcome"].clone())
        .collect();
    assert_eq!(outcomes, [json!("Continued"), json!("Stale")]);
    assert_eq!(transport.streams(), 2);
    assert_eq!(
        host.kernel().state(worker).unwrap().status(),
        Status::Running
    );
}

#[test]
fn silent_explicit_round_cannot_schedule_grace_past_a_lowered_fire_limit() {
    let (mut host, transport, worker, mut now) = edit_renewal_in_flight("explicit", "auto");
    let mut limited = (**host.kernel().config(worker).unwrap()).clone();
    limited.limits.max_fires = Some(1);
    host.kernel_mut()
        .replace_config(
            worker,
            Arc::new(limited),
            ConfigVersion::new(3).unwrap(),
            now,
        )
        .unwrap();
    transport.complete(0);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    assert_eq!(
        host.kernel().state(worker).unwrap().status(),
        Status::Exhausted
    );
    assert_eq!(host.deliver(channel_event("go"), now), 0);
    assert_eq!(transport.streams(), 1);
}

fn pending_confirmation() -> (Host, Arc<ManualTransport>, Handle, Handle, String) {
    use hyperreactor_kernel::{Decision, Outcome};

    let transport = Arc::new(ManualTransport::default());
    let mut worker = external_trigger("go", Value::Null);
    worker["identity"] = json!({"scope": "shared"});
    worker["lifecycle"]["renew_mode"] = json!("explicit");
    let doc = json!({
        "model": model_section(),
        "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let (worker, manager) = (handles[0], handles[1]);
    grant_all_management(&mut host, manager, worker);
    let label = host.trigger_label(worker);
    // Stop between settlement and the scheduler pass that would offer Grace.
    let turn = host
        .kernel_mut()
        .trigger(worker, channel_event("go"), NOW, || true)
        .unwrap();
    assert_eq!(
        host.kernel_mut().finish(turn, Decision::Silent),
        Outcome::ScheduleGrace
    );
    assert_eq!(
        host.kernel().state(worker).unwrap().status(),
        Status::PendingGrace
    );
    (host, transport, worker, manager, label)
}

#[test]
fn unloading_a_grace_stream_distinguishes_stop_fire_from_stop_all() {
    for scope in ["fire", "all"] {
        let (mut host, transport, worker, manager, label) = pending_confirmation();
        let mut now = NOW;
        pump(&mut host, &mut now, |_| transport.streams() == 1);
        assert_eq!(host.kernel().state(worker).unwrap().status(), Status::InGrace);
        let token = host.llm_rounds()[0].cancel.clone();
        // Withdrawing RUN alone does not revoke a model Trigger.
        assert!(host.kernel_mut().revoke(None, worker, Rights::RUN, |_, _, _| true));
        host.step(now);
        assert!(!token.is_cancelled());
        run_tg_probe(
            &mut host,
            manager,
            "admin",
            &format!("stop {label} {scope}"),
            now,
        )
        .unwrap();
        host.step(now);
        assert_eq!(token.is_cancelled(), scope == "all");
        if scope == "fire" {
            assert_eq!(host.llm_rounds().len(), 1);
            transport.complete(0);
        }
        pump(&mut host, &mut now, |h| h.rounds().is_empty());
        assert_eq!(host.deliver(channel_event("go"), now), 0);
        assert_eq!(transport.streams(), 1);
        host.shutdown();
    }
}

#[test]
fn tg_pause_parks_a_pending_confirmation_until_resume() {
    let (mut host, transport, worker, manager, label) = pending_confirmation();
    run_tg_probe(&mut host, manager, "admin", &format!("pause {label}"), NOW).unwrap();
    host.step(NOW);
    let got = run_tg_probe(&mut host, manager, "admin", &format!("get {label}"), NOW).unwrap();
    assert_eq!(got["state"]["status"], "paused");
    assert_eq!(
        host.kernel().state(worker).unwrap().status(),
        Status::Paused
    );
    assert_eq!(host.harness().deadline(), Some(FAR));
    assert!(host.rounds().is_empty());
    assert_eq!(transport.streams(), 0);
    run_tg_probe(&mut host, manager, "admin", &format!("resume {label}"), NOW).unwrap();
    assert_eq!(host.harness().deadline(), Some(NOW));
    let mut now = NOW;
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    assert_eq!(
        host.kernel().state(worker).unwrap().status(),
        Status::InGrace
    );
    assert_eq!(host.kernel().state(worker).unwrap().fires(), 1);
    transport.complete(0);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    assert_eq!(transport.streams(), 1);
}

#[test]
fn tg_once_cannot_dispatch_a_pending_confirmation_after_the_first_fire() {
    let (mut host, transport, worker, manager, label) = pending_confirmation();
    let patch = json!({"v": 1, "lifecycle": {"renew_mode": "once"}});
    run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!("set {label} {patch}"),
        NOW,
    )
    .unwrap();
    host.step(NOW);
    assert!(
        host.rounds().is_empty(),
        "a spent once trigger started a model round"
    );
    assert_eq!(transport.streams(), 0);
    assert!(host.kernel().state(worker).is_none());
    assert_eq!(host.harness().deadline(), Some(FAR));
}

#[test]
fn tg_fire_limit_retires_a_pending_confirmation_at_the_spent_budget() {
    let (mut host, transport, worker, manager, label) = pending_confirmation();
    let patch = json!({"v": 1, "limits": {"max_fires": 1}});
    run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!("set {label} {patch}"),
        NOW,
    )
    .unwrap();
    host.step(NOW);
    assert!(host.rounds().is_empty());
    assert_eq!(transport.streams(), 0);
    let state = host.kernel().state(worker).unwrap();
    assert_eq!(state.status(), Status::Exhausted);
    assert_eq!(state.version().get(), 2);
    assert_eq!(state.fires(), 1);
    assert_eq!(host.harness().deadline(), Some(FAR));
}

#[test]
fn a_host_parked_definition_is_visible_at_its_reported_revision() {
    check_host_parked_edit(false);
}

#[test]
fn a_field_limited_editor_preserves_a_parked_host_change_on_first_use() {
    check_host_parked_edit(true);
}

fn check_host_parked_edit(restricted: bool) {
    let transport = Arc::new(ManualTransport::default());
    let mut worker = external_trigger("go", Value::Null);
    worker["identity"] = json!({"scope": "shared"});
    let doc = json!({
        "model": model_section(),
        "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let (worker, manager) = (handles[0], handles[1]);
    let label = host.trigger_label(worker);
    let get = format!("get {label}");
    let read = if restricted {
        "read:limits.max_fires"
    } else {
        "read"
    };
    host.allow_root(manager, worker, read).unwrap();
    host.allow_root(manager, worker, "write:limits.max_fires")
        .unwrap();
    let mut now = NOW;
    if !restricted {
        let original = run_tg_probe(&mut host, manager, "admin", &get, now).unwrap();
        assert_eq!(original["config"]["source"]["external"]["channel"], "go");
    }
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    let mut next = (**host.kernel().config(worker).unwrap()).clone();
    next.input.tools.core = false;
    next.source.external.as_mut().unwrap().channel = "after".to_owned();
    host.kernel_mut()
        .replace_config(worker, Arc::new(next), ConfigVersion::new(2).unwrap(), now)
        .unwrap();
    assert_eq!(
        host.kernel().state(worker).unwrap().status(),
        Status::Draining
    );
    let got = run_tg_probe(&mut host, manager, "admin", &get, now).unwrap();
    assert_eq!(got["version"], 2);
    assert_eq!(got["state"]["version"], 1);
    assert_eq!(got["state"]["status"], "draining");
    if restricted {
        assert!(got["config"].get("source").is_none());
        assert!(got["config"].get("input").is_none());
    } else {
        assert_eq!(got["config"]["source"]["external"]["channel"], "after");
        assert_eq!(got["config"]["input"]["tools"]["core"], false);
    }
    // The writer can change the limit only. It cannot revert the host's
    // source or tool menu, even when it cannot see those fields.
    let edit = format!("set {label} {}", json!({"v":2, "limits":{"max_fires":500}}));
    run_tg_probe(&mut host, manager, "admin", &edit, now).unwrap();
    assert!(run_tg_probe(&mut host, manager, "admin", &edit, now).is_err());
    let revised = run_tg_probe(&mut host, manager, "admin", &get, now).unwrap();
    assert_eq!(revised["version"], 3);
    assert_eq!(revised["config"]["limits"]["max_fires"], 500);
    assert_eq!(host.kernel().config_version(worker), Some(1));
    assert_eq!(host.rounds().iter().next().unwrap().version.get(), 1);
    assert_eq!(host.deliver(channel_event("go"), now), 0);
    assert_eq!(host.deliver(channel_event("after"), now), 0);
    transport.complete(0);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    assert_eq!(host.kernel().config_version(worker), Some(3));
    let config = host.kernel().config(worker).unwrap();
    assert!(!config.input.tools.core);
    assert_eq!(config.limits.max_fires, Some(500));
    assert_eq!(host.deliver(channel_event("go"), now), 0);
    assert_eq!(host.deliver(channel_event("after"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 2);
    assert_eq!(host.rounds().iter().next().unwrap().version.get(), 3);
    let requests = transport.requests();
    assert!(
        requests[0]
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
    );
    assert!(
        requests[1]
            .tools
            .as_ref()
            .is_none_or(|tools| tools.is_empty())
    );
    transport.complete(1);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    assert_eq!(transport.streams(), 2);
}

#[test]
fn cancelling_a_parked_edit_keeps_tg_versions_monotonic_through_the_next_dispatch() {
    let transport = Arc::new(ManualTransport::default());
    let mut worker = external_trigger("go", Value::Null);
    worker["identity"] = json!({"scope": "shared"});
    let doc = json!({
        "model": model_section(),
        "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let (worker, manager) = (handles[0], handles[1]);
    let label = host.trigger_label(worker);
    grant_all_management(&mut host, manager, worker);
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);

    // Changing the tool menu waits for the open round. Undo it before drain.
    for (version, core) in [(1, false), (2, true)] {
        let patch = json!({"v": version, "input": {"tools": {"core": core}}});
        run_tg_probe(&mut host, manager, "admin", &format!("set {label} {patch}"), now).unwrap();
        host.step(now);
        assert!(host.kernel().config(worker).unwrap().input.tools.core);
        let got = run_tg_probe(&mut host, manager, "admin", &format!("get {label}"), now).unwrap();
        assert_eq!(got["version"], version + 1);
    }
    assert_eq!(host.rounds().iter().next().unwrap().version.get(), 1);
    transport.complete(0);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());

    // Only a writer that observed the rollback can redirect the next round.
    for version in [1, 2, 3] {
        let patch = json!({"v": version, "source": {"external": {"channel": "next"}}});
        let result = run_tg_probe(&mut host, manager, "admin", &format!("set {label} {patch}"), now);
        assert_eq!(result.is_ok(), version == 3, "v{version}: {result:?}");
    }
    host.step(now);
    let versions: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::TriggerConfigChanged && event.trigger == Some(worker))
        .map(|event| event.data["version"].as_u64().unwrap())
        .collect();
    assert_eq!(versions, [2, 3, 4]);
    assert_eq!(host.deliver(channel_event("go"), now), 0);
    assert_eq!(host.deliver(channel_event("next"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 2);
    assert_eq!(host.rounds().iter().next().unwrap().version.get(), 4);
    transport.complete(1);
    pump(&mut host, &mut now, |host| host.rounds().is_empty());
    host.shutdown();
}

#[cfg(feature = "sqlite")]
fn durable_edit_doc(name: &str) -> (Value, std::path::PathBuf) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("hr-edit-{name}-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let mut worker = external_trigger("go", Value::Null);
    worker["identity"] = json!({"scope": "shared"});
    let doc = json!({
        "model": model_section(), "tools": {"enabled": false},
        "archive": {"path": dir.join("history.sqlite"), "mode": "durable"},
        "checkpoint": {"path": dir.join("state.json"), "mode": "durable"},
        "triggers": [worker, system_manager(external_trigger("admin", Value::Null))]
    });
    (doc, dir)
}

#[cfg(feature = "sqlite")]
#[path = "trigger_wiring/rewind.rs"]
mod rewind;

#[cfg(feature = "sqlite")]
#[test]
fn recovering_a_parked_edit_cannot_reuse_its_version_for_another_candidate() {
    let (doc, dir) = durable_edit_doc("restart");
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(doc.clone(), transport.clone());
    let (worker, manager) = (handles[0], handles[1]);
    grant_all_management(&mut host, manager, worker);
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    let label = host.trigger_label(worker);
    let edit = |host: &mut Host, version: u64, channel: &str, core: bool| {
        let patch = json!({"v": version, "input": {"tools": {"core": core}},
            "source": {"external": {"channel": channel}}});
        run_tg_probe(host, manager, "admin", &format!("set {label} {patch}"), now)
    };
    let read = |host: &mut Host| {
        run_tg_probe(host, manager, "admin", &format!("get {label}"), now).unwrap()
    };
    edit(&mut host, 1, "first", false).unwrap();
    edit(&mut host, 2, "second", false).unwrap();
    let revision = host.checkpoint_now().unwrap();
    // Export does not drain the live task or cancel its pending replacement.
    let active = host.kernel().state(worker).unwrap();
    assert_eq!(active.status(), Status::Draining);
    assert_eq!(active.version().get(), 1);
    let latest = read(&mut host);
    assert_eq!(latest["version"], 3);
    assert_eq!(latest["config"]["source"]["external"]["channel"], "second");
    drop(host);

    let reopen = || {
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.model = Some(transport.clone());
        deps.clock = Arc::new(ManualClock::new(now));
        deps.output = Arc::new(RecordingOutput::new());
        Host::try_new(parse_doc(doc.clone()), deps).unwrap()
    };
    let mut host = reopen();
    assert_eq!(host.recovery_report().unwrap().revision, revision);
    assert_eq!(host.kernel().state(worker).unwrap().version().get(), 4);
    host.checkpoint_now().unwrap();
    drop(host);
    let mut host = reopen();
    host.resume_all_recovered();
    let restored = read(&mut host);
    assert_eq!(restored["version"], 4);
    assert_eq!(restored["config"]["source"]["external"]["channel"], "go");
    assert!(edit(&mut host, 1, "other", true).is_err());
    edit(&mut host, 4, "other", true).unwrap();
    for stale in [2, 3] {
        assert!(edit(&mut host, stale, "go", true).is_err());
    }
    assert_eq!(host.deliver(channel_event("go"), now), 0);
    assert_eq!(host.deliver(channel_event("other"), now), 1);
    assert_eq!(host.rounds().iter().next().unwrap().version.get(), 5);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(feature = "sqlite")]
#[test]
fn recovering_a_parked_edit_checks_the_last_accepted_version_for_overflow() {
    use hyperreactor_kernel::{checkpoint::export_kernel, triggers::ReplaceError};

    let (doc, dir) = durable_edit_doc("limit");
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(doc, transport.clone());
    let worker = handles[0];
    let mut now = NOW;
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    let mut next = (**host.kernel().config(worker).unwrap()).clone();
    next.input.tools.core = false;
    let park = |host: &mut Host, config, version| {
        host.kernel_mut().replace_config(worker, Arc::new(config), ConfigVersion::new(version).unwrap(), now)
    };
    park(&mut host, next.clone(), u64::MAX - 1).unwrap();
    let saved = export_kernel(host.kernel()).unwrap();
    assert_eq!(saved.slots.iter().find(|s| s.slot == worker.slot()).unwrap().version, u64::MAX);
    host.checkpoint_now().unwrap();
    let path = dir.join("state.json");
    let good = std::fs::read(&path).unwrap();
    next.source.external = Some(ExternalSpec { channel: "last".into() });
    park(&mut host, next.clone(), u64::MAX).unwrap();
    assert!(export_kernel(host.kernel()).is_err());
    assert_eq!(host.kernel().state(worker).unwrap().version().get(), 1);
    assert!(matches!(park(&mut host, next, 2), Err(ReplaceError::Version { current, .. })
        if current.get() == u64::MAX));
    assert!(host.checkpoint_now().is_err());
    assert!(host.checkpoint_failed());
    assert_eq!(std::fs::read(path).unwrap(), good);
    drop(host);
    std::fs::remove_dir_all(dir).unwrap();
}

fn voice_owner_trigger(expires_at_us: u64) -> Value {
    let mut trigger = external_trigger("voice", json!({"rpm_class": "voice"}));
    trigger["limits"]["expires_at_us"] = json!(expires_at_us);
    trigger["identity"] = json!({"scope": "shared"});
    trigger
}

#[test]
fn tg_reincarnate_self_moves_the_voice_lane_to_the_new_generation() {
    let admin = system_manager(external_trigger("admin", json!({"rpm_class": "shared"})));
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 6, "hard_rpm": 8, "voice_rpm": 1, "concurrency": 4, "voice_slots": 1}},
        "triggers": [voice_owner_trigger(FAR), admin]
    });
    let (mut host, handles) = boot(doc, Arc::new(ManualTransport::default()));
    let (voice, manager) = (handles[0], handles[1]);
    let label = host.trigger_label(voice);
    assert_eq!(host.kernel().ring(manager), Some(Ring::System));
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    grant_all_management(&mut host, manager, manager);
    grant_all_management(&mut host, manager, voice);
    #[cfg(feature = "sqlite")]
    if let Some(archive) = host.harness_mut().archive_mut() {
        archive.grant(
            &hyperreactor_kernel::history::Principal::host(),
            "T2",
            hyperreactor_kernel::history::Verb::Read,
            hyperreactor_kernel::history::Scope::Branch,
            1,
            None,
        ).expect("grant node:1 read");
    }
    // tg new / tg copy declaring another voice owner are still refused while
    // the current generation owns the reserved lane.
    let new_patch = json!({"source":{"kind":"external","external":{"channel":"voice-new"}},"input":{"blocks":[{"kind":"text","text":"new voice"}],"tools":{"core":true,"tail":[]}},"limits":{"budget":{"rpm_class":"voice"}}});
    let new_out = run_tg_probe(&mut host, manager, "admin", &format!("new base {new_patch}"), NOW + 10);
    host.step(NOW + 10);
    assert!(new_out.is_err(), "tg new another voice generation must be refused: {new_out:?}");
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    let copy_line = format!(r#"copy {label} {{"limits":{{"max_fires":5}}}}"#);
    host.harness_mut().drain_anchor_events();
    let copy_out = run_tg_probe(&mut host, manager, "admin", &copy_line, NOW + 20);
    let _ = host.harness_mut().drain_anchor_events();
    host.step(NOW + 20);
    assert!(copy_out.is_err(), "tg copy of the voice owner must refuse a second voice owner: {copy_out:?}");
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    // Reincarnating the owner itself succeeds and moves the binding to the
    // new generation in the same slot; the old Handle holds nothing.
    let line = format!(r#"reincarnate {label} {{"limits":{{"max_fires":5}}}}"#);
    let out = run_tg_probe(&mut host, manager, "admin", &line, NOW + 30);
    let _ = host.harness_mut().drain_anchor_events();
    host.step(NOW + 30);
    assert!(out.is_ok(), "same-owner reincarnate of the voice owner succeeds: {out:?}");
    let next_label = out.as_ref().expect("receipt label").as_str().expect("T1.2 label");
    let next = host
        .live_handles()
        .into_iter()
        .find(|handle| host.trigger_label(*handle) == next_label)
        .expect("the reincarnated generation is a live handle");
    assert_eq!(next_label, format!("{label}.2"));
    assert!(host.kernel().state(voice).is_none(), "old handle is no longer a live instance");
    assert!(host.kernel().config(voice).is_none(), "old handle holds no config");
    assert_eq!(host.kernel().voice_binding(), Some(next), "new generation owns the reserved voice lane");
    assert_ne!(host.kernel().voice_binding(), Some(voice), "old handle no longer owns the lane");
    assert_eq!(host.kernel().config(next).and_then(|config| config.limits.max_fires), Some(5), "reincarnated max_fires is effective");
    // A fresh voice owner still cannot take the lane from the new generation.
    let mut rival: TriggerConfig = host.kernel().config(next).unwrap().as_ref().clone();
    rival.source.external = Some(ExternalSpec { channel: "voice-rival".to_owned() });
    let refused = host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(rival), NOW + 40)
        .expect_err("a fresh voice owner is refused while the reincarnated generation owns the lane");
    assert!(refused.to_string().contains("reserved voice lane"), "{refused}");
    assert_eq!(host.kernel().voice_binding(), Some(next), "the new generation keeps the lane");
    host.shutdown();
}

#[test]
fn tg_reincarnate_self_moves_the_temporary_raise_to_the_new_generation() {
    let admin = system_manager(external_trigger("admin", json!({"rpm_class": "shared"})));
    let burst = external_trigger("burst", json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": 60_000}));
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": 2, "hard_rpm": 4, "concurrency": 4}},
        "triggers": [burst, admin]
    });
    let (mut host, handles) = boot(doc, Arc::new(ManualTransport::default()));
    let (owner, manager) = (handles[0], handles[1]);
    let label = host.trigger_label(owner);
    assert_eq!(host.kernel().active_burst().map(|(h, e, _)| (h, e)), Some((owner, 1)));
    grant_all_management(&mut host, manager, manager);
    grant_all_management(&mut host, manager, owner);
    #[cfg(feature = "sqlite")]
    if let Some(archive) = host.harness_mut().archive_mut() {
        for node in 1..=6 {
            let _ = archive.grant(
                &hyperreactor_kernel::history::Principal::host(),
                "T2",
                hyperreactor_kernel::history::Verb::Read,
                hyperreactor_kernel::history::Scope::Branch,
                node,
                None,
            );
        }
    }
    let line = format!(r#"reincarnate {label} {{"limits":{{"max_fires":5}}}}"#);
    let out = run_tg_probe(&mut host, manager, "admin", &line, NOW + 10);
    let _ = host.harness_mut().drain_anchor_events();
    host.step(NOW + 10);
    assert!(out.is_ok(), "same-owner reincarnate of the burst owner succeeds: {out:?}");
    let next_label = out.as_ref().expect("receipt label").as_str().expect("T1.2 label");
    let next = host
        .live_handles()
        .into_iter()
        .find(|handle| host.trigger_label(*handle) == next_label)
        .expect("the reincarnated generation is a live handle");
    assert_eq!(next_label, format!("{label}.2"));
    assert!(host.kernel().state(owner).is_none(), "old handle is no longer a live instance");
    assert!(host.kernel().config(owner).is_none(), "old handle holds no config");
    let (active_owner, extra, until) = host.kernel().active_burst().expect("new generation owns the raise");
    assert_eq!(active_owner, next, "binding moved to the new generation Handle");
    assert_ne!(active_owner, owner, "old handle no longer owns the raise");
    assert_eq!(extra, 1);
    assert_eq!(until, NOW + 10 + 60_000_000, "the raise TTL is measured from the reincarnating event");
    assert_eq!(host.kernel().config(next).and_then(|config| config.limits.max_fires), Some(5), "reincarnated max_fires is effective");
    // A fresh burst owner is still refused while the new generation holds it.
    let mut rival: TriggerConfig = host.kernel().config(next).unwrap().as_ref().clone();
    rival.source.external = Some(ExternalSpec { channel: "burst-rival".to_owned() });
    let refused = host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(rival), NOW + 20)
        .expect_err("a fresh burst owner is refused while the reincarnated generation holds the raise");
    assert!(refused.to_string().contains("temporary raise"), "{refused}");
    assert!(host.kernel().active_burst().is_some_and(|(h, _, _)| h == next));
    // tg new declaring a burst is refused while the raise has an owner.
    let new_patch = json!({"source":{"kind":"external","external":{"channel":"burst-new"}},"input":{"blocks":[{"kind":"text","text":"new burst"}],"tools":{"core":true,"tail":[]}},"limits":{"max_fires":10,"expires_at_us":FAR,"budget":{"rpm_class":"shared","burst":1,"burst_ttl_ms":60000}}});
    let new_out = run_tg_probe(&mut host, manager, "admin", &format!("new base {new_patch}"), NOW + 30);
    host.step(NOW + 30);
    assert!(new_out.is_err(), "tg new another burst owner must be refused: {new_out:?}");
    assert!(host.kernel().active_burst().is_some_and(|(h, _, _)| h == next));
    host.shutdown();
}

// Keep the kernel-level program trigger status helper in use when these tests
// are compiled with the plain feature set.
#[test]
fn program_trigger_status_reports_running_and_fires_the_kernel_entry() {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "go".to_owned(),
    });
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "go".to_owned(),
    });
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(FAR);
    config.lifecycle.renew_mode = RenewMode::Auto;
    let mut k = Kernel::new(4);
    assert!(k.install_program(17, program_limits()));
    assert!(k.export(17, "go", entry(17, "go")).is_some());
    let h = k
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config), 1)
        .unwrap();
    assert_eq!(
        k.state(h).map(|state| state.status()),
        Some(Status::Running)
    );
    let turn = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "go".into(),
            },
            2,
            || true,
        )
        .unwrap();
    assert_eq!(turn.target().program_id(), Some(17));
    k.fail(turn);
    let _ = Builtin::Click;
    let _ = (
        BlockKind::Text,
        BlockSpec::default(),
        SourceKind::Once,
        TargetKind::Llm,
        RpmClass::Shared,
    );
}

#[test]
fn estop_discards_a_pending_broadcast_offer_with_an_estopped_receipt() {
    let transport = Arc::new(ManualTransport::default());
    let mut trigger = external_trigger("go", Value::Null);
    trigger["schedule"]["max_inflight"] = json!(1);
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 4, "admission": {"base_rpm": 6, "hard_rpm": 8, "concurrency": 4}},
        "triggers": [trigger]
    });
    let (mut host, handles) = boot(doc, transport.clone());
    let h = handles[0];
    let mut now = NOW + 10;
    assert_eq!(host.deliver(channel_event("go"), now), 1);
    pump(&mut host, &mut now, |_| transport.streams() == 1);
    let pending_at = now + 1_000;
    assert_eq!(host.deliver(channel_event("go"), pending_at), 0);
    let ledger = host.kernel().event_ledger(h).expect("event ledger");
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 0, 1)
    );
    assert_eq!(ledger.pending_since_us, Some(pending_at));
    assert_eq!(ledger.pending_superseded, 0);
    assert!(host.kernel().has_pending_event(h));
    host.estop("test estop");
    let ledger = host.kernel().event_ledger(h).expect("event ledger");
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 1, 0)
    );
    assert_eq!(ledger.pending_since_us, None);
    assert_eq!(ledger.pending_superseded, 0);
    assert!(!host.kernel().has_pending_event(h));
    let receipts = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("trigger.event".to_owned()))
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    assert_eq!(receipt.trigger, Some(h));
    assert_eq!(receipt.at_us, pending_at);
    assert_eq!(receipt.data["outcome"], json!("dropped"));
    assert_eq!(receipt.data["reason"], json!("estopped"));
    assert_eq!(receipt.data["source"], json!("external"));
    assert_eq!(receipt.data["name"], json!("go"));
    assert_eq!(receipt.data["opportunity_us"], json!(pending_at));
    assert_eq!(receipt.data["waited_us"], json!(0));
    assert_eq!(receipt.data["attempts"], json!(0));
    assert_eq!(receipt.data["merged"], json!(0));
    assert!(receipt.data["merged_into"].is_null());
    // Once estopped, another delivery is refused before the kernel and leaves
    // the balanced ledger and single drop receipt unchanged.
    assert_eq!(host.deliver(channel_event("go"), pending_at + 50), 0);
    assert_eq!(
        host.kernel().event_ledger(h).expect("event ledger").offered,
        2
    );
    let receipts = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::Other("trigger.event".to_owned()))
        .count();
    assert_eq!(receipts, 1);
    host.shutdown();
}
