//! Temporary-raise TTL stability across unrelated effective configuration edits.
//!
//! Every case enters through the formal `HostConfig` -> `resolve` ->
//! `Host::register` path with an injected manual clock and observes admission
//! through real model starts or public admission state/events.
//!
//! Budget contract under test (no silent expansion):
//! - unrelated hot edits, retargets and parked (not yet effective) edits never
//!   grant or re-arm a temporary raise;
//! - burst amount edits keep the original `until` and change only the cap;
//! - burst_ttl_ms edits use the original grant anchor (`anchor + TTL`), never
//!   the edit instant; shortening withdraws a grant whose new deadline is
//!   already past;
//! - removing burst withdraws it; adding it again is a new grant from that
//!   effective edit instant;
//! - a checkpoint-restored host has a fresh admission: its first effective edit
//!   refreshes voice idempotently but only records the restored budget as the
//!   baseline (it neither creates nor re-arms a raise).

use hyperreactor_kernel::{
    Handle,
    contract::{ConfigVersion, TriggerConfig, config::Effort},
    host::{
        Host, HostDeps, ManualClock,
        config::{ArchiveMode, CheckpointMode, HostConfig},
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::EventKind,
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

#[path = "test_helpers/policy.rs"]
mod test_policy;

use test_policy::open_policy;

const NOW: u64 = 10_000_000;
const FAR: u64 = 9_000_000_000_000_000;
const SECOND: u64 = 1_000_000;
const TTL_MS: u64 = 30_000;
const TTL_US: u64 = TTL_MS * 1_000;

fn parse_doc(mut doc: Value) -> HostConfig {
    if doc.get("device").is_none() {
        doc["device"] = json!({"url": "page.html"});
    }
    HostConfig::from_json_str(&doc.to_string()).expect("the document parses")
}

fn model_section() -> Value {
    json!({"kind": "script", "path": "unused-script.json", "model": "scripted", "provider": "scripted"})
}

fn external_trigger_json(channel: &str, budget: Value) -> Value {
    json!({
        "source": {"kind": "external", "external": {"channel": channel}},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions", "effort": "none"},
        "input": {
            "blocks": [{"kind": "text", "text": "look at the screen"}],
            "tools": {"core": true, "tail": []}
        },
        "schedule": {"max_inflight": 4},
        "limits": {"max_fires": 10000, "expires_at_us": FAR, "budget": budget},
        "lifecycle": {"renew_mode": "auto"}
    })
}

/// One external, model-target Trigger under the formal host configuration.
fn config_doc(base_rpm: u32, hard_rpm: u32, concurrency: u32, budget: Value) -> Value {
    json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {"base_rpm": base_rpm, "hard_rpm": hard_rpm, "concurrency": concurrency}},
        "triggers": [external_trigger_json("go", budget)]
    })
}

/// Build and register every planned Trigger, without taking the first step yet.
fn register_doc(
    doc: Value,
    transport: Arc<dyn ModelTransport + Send + Sync>,
) -> (Host, Vec<Handle>) {
    let mut config = parse_doc(doc);
    config.security.policy = open_policy();
    let planned = config
        .resolve(NOW)
        .expect("the configuration resolves")
        .triggers;
    let device = Arc::new(RecordingDevice::default());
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
    (host, handles)
}

fn boot(doc: Value, transport: Arc<dyn ModelTransport + Send + Sync>) -> (Host, Vec<Handle>) {
    let (mut host, handles) = register_doc(doc, transport);
    host.step(NOW);
    (host, handles)
}

/// A transport whose model requests stay open until the test completes them.
/// One `stream_into` call is one real model start; its start remains charged in
/// the per-minute admission pool even while the round is open.
#[derive(Clone, Default)]
struct ManualTransport {
    sinks: Arc<Mutex<Vec<EventSink>>>,
}

impl ModelTransport for ManualTransport {
    fn stream_into(&self, _request: ModelRequest, _cancel: CancelToken, sink: EventSink) {
        self.sinks.lock().unwrap().push(sink);
    }
}

impl ManualTransport {
    fn streams(&self) -> usize {
        self.sinks.lock().unwrap().len()
    }

    fn complete(&self, index: usize) {
        let sink = self
            .sinks
            .lock()
            .unwrap()
            .get(index)
            .cloned()
            .expect("a started model stream");
        let _ = sink.send(TransportEvent::Completed { usage: None });
    }
}

fn channel_event() -> Event {
    Event::ExternalChannel {
        channel: "go".to_owned(),
    }
}

fn wait_for_streams(host: &mut Host, transport: &ManualTransport, expected: usize, now: u64) {
    for _ in 0..4000 {
        if transport.streams() == expected {
            return;
        }
        host.step(now);
        thread::sleep(Duration::from_micros(200));
    }
    panic!(
        "the host did not open the expected model start at {now}: wanted {expected}, got {}",
        transport.streams()
    );
}

fn start_round(host: &mut Host, transport: &ManualTransport, now: u64, expected_streams: usize) {
    assert_eq!(
        host.deliver(channel_event(), now),
        1,
        "the event at {now} starts one model round"
    );
    wait_for_streams(host, transport, expected_streams, now);
}

fn config_event_count(host: &Host) -> usize {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::TriggerConfigChanged)
        .count()
}

fn last_config_paths(host: &Host) -> Vec<String> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .rev()
        .find(|event| event.kind == EventKind::TriggerConfigChanged)
        .and_then(|event| event.data["changes"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|change| change["path"].as_str().map(str::to_owned))
        .collect()
}

/// Replace the effective config through the kernel's formal replacement API,
/// then drain the emitted configuration event through Host::step at the same
/// injected-clock instant.
fn replace_and_drain(
    host: &mut Host,
    handle: Handle,
    now: u64,
    version: u64,
    mutate: impl FnOnce(&mut TriggerConfig),
) {
    let events_before = config_event_count(host);
    replace(host, handle, now, version, mutate);
    host.step(now);
    assert_eq!(
        config_event_count(host),
        events_before + 1,
        "the effective edit v{version} is drained through the host at {now}"
    );
}

fn replace(
    host: &mut Host,
    handle: Handle,
    now: u64,
    version: u64,
    mutate: impl FnOnce(&mut TriggerConfig),
) {
    let mut next = host
        .kernel()
        .config(handle)
        .expect("the Trigger has an effective configuration")
        .as_ref()
        .clone();
    mutate(&mut next);
    let result = host.kernel_mut().replace_config(
        handle,
        Arc::new(next),
        ConfigVersion::new(version).expect("non-zero config version"),
        now,
    );
    assert!(result.is_ok(), "the edit v{version} at {now} applies: {result:?}");
}

fn denied_events(host: &Host) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::AdmissionDenied)
        .collect()
}

fn wait_events(host: &Host) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind == EventKind::AdmissionWait)
        .collect()
}

fn event_receipts(host: &Host) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| event.kind.as_str() == "trigger.event")
        .collect()
}

fn pump_rounds_empty(host: &mut Host, now: &mut u64) {
    for _ in 0..4000 {
        host.step(*now);
        if host.rounds().is_empty() && host.llm_rounds().is_empty() {
            return;
        }
        *now = (*now).saturating_add(1_000);
        thread::sleep(Duration::from_micros(200));
    }
    panic!("the model round did not drain at {now}");
}

fn raised_doc() -> Value {
    config_doc(
        1,
        2,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    )
}

fn withdraw_raise(config: &mut TriggerConfig) {
    config.limits.budget.burst = None;
    config.limits.budget.burst_ttl_ms = None;
}

#[test]
fn effective_budget_follows_combined_pause_and_resume_edits() {
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(raised_doc(), transport.clone());
    let owner = handles[0];
    replace(&mut host, owner, NOW + SECOND, 2, |c| {
        c.lifecycle.enabled = false;
        withdraw_raise(c);
    });
    host.step(NOW + SECOND);
    assert_eq!(
        host.kernel().active_burst(),
        None,
        "pause also withdrew the raise"
    );
    assert_eq!(host.deliver(channel_event(), NOW + SECOND), 0);

    let resumed = NOW + 5 * SECOND;
    replace(&mut host, owner, resumed, 3, |c| {
        c.lifecycle.enabled = true;
        c.limits.budget.burst = Some(1);
        c.limits.budget.burst_ttl_ms = Some(TTL_MS);
    });
    host.step(resumed + SECOND);
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, resumed + TTL_US))
    );
    start_round(&mut host, &transport, resumed + SECOND, 1);
    start_round(&mut host, &transport, NOW + TTL_US, 2);
    host.shutdown();
}

#[test]
fn effective_budget_restarts_on_withdrawal_and_regrant_in_one_step() {
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(raised_doc(), transport.clone());
    let owner = handles[0];
    replace(&mut host, owner, NOW + SECOND, 2, withdraw_raise);
    let readded = NOW + 5 * SECOND;
    replace(&mut host, owner, readded, 3, |c| {
        c.limits.budget.burst = Some(1);
        c.limits.budget.burst_ttl_ms = Some(TTL_MS);
    });
    host.step(readded + SECOND);
    assert_eq!(config_event_count(&host), 2);
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, readded + TTL_US))
    );
    start_round(&mut host, &transport, readded + SECOND, 1);
    start_round(&mut host, &transport, NOW + TTL_US, 2);
    host.shutdown();
}

#[test]
fn effective_budget_withdrawal_precedes_the_next_direct_delivery() {
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(raised_doc(), transport.clone());
    let owner = handles[0];
    start_round(&mut host, &transport, NOW, 1);
    transport.complete(0);
    let mut drained = NOW;
    pump_rounds_empty(&mut host, &mut drained);
    let at = drained + SECOND;
    replace(&mut host, owner, at, 2, withdraw_raise);
    assert_eq!(host.deliver(channel_event(), at), 0, "ordinary RPM is full");
    assert_eq!(host.kernel().active_burst(), None);
    assert_eq!(transport.streams(), 1);
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    let ledger = host.kernel().event_ledger(owner).unwrap();
    assert_eq!((ledger.admitted, ledger.pending), (1, 1));
    assert_eq!(wait_events(&host).len(), 1);
    host.step(NOW + 60 * SECOND);
    wait_for_streams(&mut host, &transport, 2, NOW + 60 * SECOND);
    let ledger = host.kernel().event_ledger(owner).unwrap();
    assert_eq!((ledger.admitted, ledger.pending), (2, 0));
    host.shutdown();
}

#[test]
fn effective_budget_withdrawal_precedes_a_due_timer() {
    let transport = Arc::new(ManualTransport::default());
    let mut doc = raised_doc();
    doc["triggers"][0]["source"] = json!({"kind": "once", "at_ms": (NOW + 2 * SECOND) / 1000});
    doc["triggers"][0]["limits"]["max_fires"] = json!(1);
    doc["triggers"]
        .as_array_mut()
        .unwrap()
        .push(external_trigger_json("go", json!({"rpm_class":"shared"})));
    let (mut host, handles) = boot(doc, transport.clone());
    let timer = handles[0];
    let due = host.kernel().next_due_us(timer).unwrap();
    assert!(due > NOW && due < NOW + TTL_US);
    start_round(&mut host, &transport, NOW, 1);
    replace(&mut host, timer, due - 1, 2, withdraw_raise);
    assert_eq!(host.step(due), 0);
    assert_eq!(host.kernel().active_burst(), None);
    assert_eq!(transport.streams(), 1);
    let waits = wait_events(&host);
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].trigger, Some(timer));
    assert_eq!(waits[0].at_us, due);
    host.step(NOW + 60 * SECOND);
    wait_for_streams(&mut host, &transport, 2, NOW + 60 * SECOND);
    host.shutdown();
}

#[test]
fn unrelated_hot_edits_preserve_the_raise_until_and_cannot_readmit_an_expired_extra_start() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        2,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    let deadline = NOW + TTL_US;
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, deadline)),
        "initial registration grants the configured burst from the registration instant"
    );

    // t0: a normal start fills base=1. t0+1s: only the temporary raise can
    // start a second model request, which fills its one extra slot.
    start_round(&mut host, &transport, NOW, 1);
    assert_eq!(host.kernel().admission_charges(), (1, 0));
    let extra_started = NOW + SECOND;
    start_round(&mut host, &transport, extra_started, 2);
    assert_eq!(host.kernel().admission_charges(), (2, 0));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    // t0+29s: unrelated hot edits, one each for limits, inference, input and
    // output. None is a voice/burst binding input: every deadline must stay the
    // t0 deadline. (The Retargeted event path has its own case below.)
    let near_ttl = NOW + 29 * SECOND;
    let mut version = 2u64;
    replace_and_drain(&mut host, owner, near_ttl, version, |c| c.limits.max_fires = Some(9000));
    version += 1;
    assert_eq!(host.kernel().config(owner).unwrap().limits.max_fires, Some(9000));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    replace_and_drain(&mut host, owner, near_ttl, version, |c| c.inference.effort = Effort::Low);
    version += 1;
    assert_eq!(host.kernel().config(owner).unwrap().inference.effort, Effort::Low);
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    replace_and_drain(&mut host, owner, near_ttl, version, |c| c.inference.target_ttfa_ms = Some(250));
    version += 1;
    assert_eq!(host.kernel().config(owner).unwrap().inference.target_ttfa_ms, Some(250));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    replace_and_drain(&mut host, owner, near_ttl, version, |c| {
        c.input.blocks[0].text = "edited hot input text".to_owned();
    });
    version += 1;
    assert_eq!(
        host.kernel().config(owner).unwrap().input.blocks[0].text,
        "edited hot input text"
    );
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    replace_and_drain(&mut host, owner, near_ttl, version, |c| c.output.free_text = false);
    version += 1;
    assert!(!host.kernel().config(owner).unwrap().output.free_text);
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));
    assert_eq!(host.kernel().admission_charges(), (2, 0), "edits charge no model start");

    // Crossing the original TTL: normal=1 is still full until t0+60s and the
    // extra slot is full until t0+61s, so the expired raise admits nothing.
    let original_deadline = NOW + 30 * SECOND;
    assert_eq!(
        host.deliver(channel_event(), original_deadline),
        0,
        "at the original deadline the expired raise cannot admit another start"
    );
    assert_eq!(transport.streams(), 2);
    assert_eq!(host.kernel().admission_charges(), (2, 1));
    assert_eq!(host.kernel().active_burst(), None);

    // t0+58s: edits after the original expiry must not resurrect the raise.
    let after_expiry = NOW + 58 * SECOND;
    replace_and_drain(&mut host, owner, after_expiry, version, |c| c.inference.target_ttfa_ms = Some(400));
    version += 1;
    assert_eq!(host.kernel().active_burst(), None, "an unrelated edit cannot revive an expired raise");
    replace_and_drain(&mut host, owner, after_expiry, version, |c| c.output.free_text = true);
    assert_eq!(host.kernel().active_burst(), None);
    assert_eq!(host.kernel().admission_charges(), (2, 1));

    // t0+60s: the t0 normal start refunds. Its ordinary start now occupies
    // normal again while the t0+1s extra start still occupies the extra pool.
    let normal_refund = NOW + 60 * SECOND;
    start_round(&mut host, &transport, normal_refund, 3);
    assert_eq!(host.kernel().admission_charges(), (3, 1));

    // t0+61s: the t0+1s extra start also refunds. With normal full again, the
    // ONLY way to start a fourth request would be a still-live raise. The
    // original TTL ended at t0+30s (unrelated edits did not move it), so the
    // attempt is refused and no fourth model request starts. The untouched
    // implementation moves until to t0+88s at t0+58s and admits this start.
    let extra_refund = extra_started + 60 * SECOND;
    assert_eq!(
        host.deliver(channel_event(), extra_refund),
        0,
        "after the original TTL, a refunded extra slot must not admit another model start"
    );
    assert_eq!(transport.streams(), 3, "the refused attempt opens no model request");
    assert_eq!(host.kernel().admission_charges(), (3, 2));
    assert_eq!(host.kernel().active_burst(), None);

    assert!(
        denied_events(&host).is_empty(),
        "neither the expired-raise refusal nor the post-refund refusal is a permanent denial"
    );
    let waits = wait_events(&host);
    assert_eq!(
        waits.len(),
        2,
        "one expiry refusal wait and one post-refund refusal wait: {waits:?}"
    );
    for (event, at) in waits.iter().zip([original_deadline, extra_refund]) {
        assert_eq!(event.trigger, Some(owner));
        assert_eq!(event.data["reason"], json!("burst does not apply"));
        assert_eq!(event.data["wait"], json!(true));
        assert_eq!(event.at_us, at);
    }
    // The first pending offer was not left alive across the t0+58s edits: the
    // edit dropped it once with a visible trigger.event receipt, never fired
    // it, and only the second post-refund refusal remains pending.
    let receipts = event_receipts(&host);
    assert_eq!(receipts.len(), 1, "one explicit drop receipt: {receipts:?}");
    assert_eq!(receipts[0].trigger, Some(owner));
    assert_eq!(receipts[0].data["outcome"], json!("dropped"));
    assert_eq!(receipts[0].data["reason"], json!("config_changed"));
    assert_eq!(receipts[0].data["source"], json!("external"));
    assert_eq!(receipts[0].data["opportunity_us"], json!(original_deadline));
    assert_eq!(receipts[0].data["at_us"], json!(after_expiry));
    let ledger = host.kernel().event_ledger(owner).expect("event ledger");
    assert_eq!(
        (ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending),
        (5, 3, 0, 1, 1),
        "three admitted, one edited-away drop, one latest pending; no silent loss or double fire"
    );
    assert_eq!(ledger.pending_since_us, Some(extra_refund));
    assert!(host.kernel().has_pending_event(owner));
    host.shutdown();
}

#[test]
fn draining_the_creation_event_does_not_restart_the_registered_ttl() {
    let doc = config_doc(
        1,
        2,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = register_doc(doc, Arc::new(ManualTransport::default()));
    let owner = handles[0];
    let deadline = NOW + TTL_US;
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));
    // The first step that drains the Created event is later than registration
    // but still inside the original lifetime. Re-applying at that step clock
    // would silently move until to NOW+5s+30s.
    host.step(NOW + 5 * SECOND);
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, deadline)),
        "the Created event confirms the binding at its creation instant, not at a later step"
    );
    host.shutdown();
}

#[test]
fn explicit_burst_ttl_edits_use_the_original_anchor_and_expired_shortenings_are_withdrawn() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        2,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    let anchor = NOW;
    let original = anchor + TTL_US;
    start_round(&mut host, &transport, NOW, 1);
    assert_eq!(host.kernel().admission_charges(), (1, 0));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, original)));

    // Budget fields are DRAIN-class: end the in-flight start before an
    // explicit edit can install. The already charged start remains in its pool.
    transport.complete(0);
    let mut drained = NOW;
    pump_rounds_empty(&mut host, &mut drained);
    assert_eq!(host.kernel().admission_charges(), (1, 0));

    // Explicitly lengthening burst_ttl_ms at t0+10s is measured from the
    // original grant anchor t0: until = t0+120s, NOT t0+10s+120s.
    let extend_at = NOW + 10 * SECOND;
    replace_and_drain(&mut host, owner, extend_at, 2, |c| {
        c.limits.budget.burst_ttl_ms = Some(120_000);
    });
    let extended = anchor + 120_000_000;
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, extended)));
    assert_ne!(host.kernel().active_burst(), Some((owner, 1, extend_at + 120_000_000)));
    assert_eq!(host.kernel().admission_charges(), (1, 0));

    // Explicitly shortening burst_ttl_ms at t0+29s gives original anchor+5s =
    // t0+5s, which is already past. This must withdraw the old longer grant
    // immediately; handing until<=now to grant_burst would refuse and leave
    // the t0+120s grant alive. The real next admission attempt must fail.
    let shorten_at = NOW + 29 * SECOND;
    replace_and_drain(&mut host, owner, shorten_at, 3, |c| {
        c.limits.budget.burst_ttl_ms = Some(5_000);
    });
    let shortened = anchor + 5_000_000;
    assert!(shortened <= extended, "shortening never moves the deadline later");
    assert_eq!(host.kernel().active_burst(), None, "a past deadline cannot leave the old grant alive");
    assert_eq!(
        host.deliver(channel_event(), shorten_at),
        0,
        "normal is still full and the shortened-past raise must not admit"
    );
    assert_eq!(transport.streams(), 1);
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    assert_eq!(host.kernel().active_burst(), None);
    assert!(
        denied_events(&host).is_empty(),
        "the withdrawn grant refusal is a pending wait, not a permanent denial"
    );
    let waits = wait_events(&host);
    assert_eq!(waits.len(), 1, "one truthful wait: {waits:?}");
    assert_eq!(waits[0].trigger, Some(owner));
    assert_eq!(
        waits[0].data["reason"],
        json!("per-minute quota spent"),
        "the withdrawn grant no longer exists to produce a burst refusal"
    );
    assert_eq!(waits[0].data["wait"], json!(true));
    assert_eq!(waits[0].at_us, shorten_at);
    let ledger = host.kernel().event_ledger(owner).expect("event ledger");
    assert_eq!(
        (ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending),
        (2, 1, 0, 0, 1),
        "the refusal retains exactly one latest opportunity"
    );
    assert_eq!(ledger.pending_since_us, Some(shorten_at));

    // An explicit TTL extension after the past shortening still uses the
    // original anchor t0: until = t0+60s, NOT t0+30s+60s.
    let rearm_at = NOW + 30 * SECOND;
    replace_and_drain(&mut host, owner, rearm_at, 4, |c| {
        c.limits.budget.burst_ttl_ms = Some(60_000);
    });
    let receipts = event_receipts(&host);
    assert_eq!(receipts.len(), 1, "the edit drops the old pending offer with its own receipt: {receipts:?}");
    assert_eq!(receipts[0].trigger, Some(owner));
    assert_eq!(receipts[0].data["outcome"], json!("dropped"));
    assert_eq!(receipts[0].data["reason"], json!("config_changed"));
    assert_eq!(receipts[0].data["source"], json!("external"));
    assert_eq!(receipts[0].data["opportunity_us"], json!(shorten_at));
    assert_eq!(receipts[0].data["at_us"], json!(rearm_at));
    let ledger = host.kernel().event_ledger(owner).expect("event ledger");
    assert_eq!(
        (ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending),
        (2, 1, 0, 1, 0),
        "the old opportunity is visibly dropped and cannot cross the edit"
    );
    assert!(!host.kernel().has_pending_event(owner));
    let rearmed = anchor + 60_000_000;
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, rearmed)));
    assert_ne!(host.kernel().active_burst(), Some((owner, 1, rearm_at + 60_000_000)));
    start_round(&mut host, &transport, rearm_at + SECOND, 2);
    assert_eq!(host.kernel().admission_charges(), (2, 1));
    host.shutdown();
}

#[test]
fn explicit_burst_amount_increase_preserves_until_and_changes_cap_immediately() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        4,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    let deadline = NOW + TTL_US;
    start_round(&mut host, &transport, NOW, 1);
    assert_eq!(host.kernel().admission_charges(), (1, 0));

    // Budget fields are DRAIN-class: end the in-flight start first. Its charged
    // start remains in the normal pool, so the extra cap checks below are real.
    transport.complete(0);
    let mut drained = NOW;
    pump_rounds_empty(&mut host, &mut drained);

    // t0+10s: burst 1 -> 2 is an amount-only edit. The deadline stays t0+30s
    // (never t0+10s+30s), while the new cap admits two extra starts now.
    let amount_at = NOW + 10 * SECOND;
    replace_and_drain(&mut host, owner, amount_at, 2, |c| c.limits.budget.burst = Some(2));
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 2, deadline)),
        "an amount-only edit changes the cap without moving until"
    );
    assert_ne!(host.kernel().active_burst(), Some((owner, 2, amount_at + TTL_US)));
    let extra_one = amount_at + SECOND;
    start_round(&mut host, &transport, extra_one, 2);
    let extra_two = amount_at + 2 * SECOND;
    start_round(&mut host, &transport, extra_two, 3);
    assert_eq!(host.kernel().admission_charges(), (3, 0));
    assert_eq!(
        host.deliver(channel_event(), amount_at + 3 * SECOND),
        0,
        "the explicit cap of two extra starts is already exhausted"
    );
    assert_eq!(host.kernel().admission_charges(), (3, 1));
    assert_eq!(host.kernel().active_burst(), Some((owner, 2, deadline)));
    host.shutdown();
}

#[test]
fn explicit_burst_amount_decrease_caps_extra_starts_immediately_and_keeps_until() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        3,
        4,
        json!({"rpm_class": "shared", "burst": 2, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    let deadline = NOW + TTL_US;
    start_round(&mut host, &transport, NOW, 1);
    // One of the two extra starts is already spent.
    start_round(&mut host, &transport, NOW + SECOND, 2);
    assert_eq!(host.kernel().admission_charges(), (2, 0));
    assert_eq!(host.kernel().active_burst(), Some((owner, 2, deadline)));

    // Both starts must drain before the DRAIN-class budget edit can install.
    transport.complete(0);
    transport.complete(1);
    let mut drained = NOW + SECOND;
    pump_rounds_empty(&mut host, &mut drained);
    assert_eq!(host.kernel().admission_charges(), (2, 0));
    assert_eq!(host.kernel().active_burst(), Some((owner, 2, deadline)));

    // t0+10s: burst 2 -> 1. The deadline stays t0+30s and the one remaining
    // extra start is immediately unavailable (one start is already spent).
    let amount_at = NOW + 10 * SECOND;
    replace_and_drain(&mut host, owner, amount_at, 2, |c| c.limits.budget.burst = Some(1));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));
    assert_eq!(
        host.deliver(channel_event(), amount_at + SECOND),
        0,
        "the lowered cap refuses the second extra start immediately"
    );
    assert_eq!(transport.streams(), 2);
    assert_eq!(host.kernel().admission_charges(), (2, 1));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));
    host.shutdown();
}

#[test]
fn removing_then_re_adding_burst_starts_a_new_grant_at_the_effective_edit() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        2,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    start_round(&mut host, &transport, NOW, 1);
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, NOW + TTL_US)));

    // The raise is DRAIN-bound: drain the in-flight start before the edit can
    // become effective.
    transport.complete(0);
    let mut drained = NOW;
    pump_rounds_empty(&mut host, &mut drained);

    let remove_at = NOW + 10 * SECOND;
    replace_and_drain(&mut host, owner, remove_at, 2, |c| {
        c.limits.budget.burst = None;
        c.limits.budget.burst_ttl_ms = None;
    });
    assert_eq!(host.kernel().active_burst(), None);
    assert_eq!(host.kernel().admission_charges(), (1, 0));

    // Removing burst withdrew the grant. Adding it again is a fresh grant
    // anchored at this effective edit (t0+11s), not at the old t0 anchor.
    let readd_at = NOW + 11 * SECOND;
    replace_and_drain(&mut host, owner, readd_at, 3, |c| {
        c.limits.budget.burst = Some(1);
        c.limits.budget.burst_ttl_ms = Some(TTL_MS);
    });
    let new_deadline = readd_at + TTL_US;
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, new_deadline)));
    assert_ne!(host.kernel().active_burst(), Some((owner, 1, NOW + TTL_US)));

    // The fresh raise is live: normal is still full from t0, extra is free.
    start_round(&mut host, &transport, readd_at + SECOND, 2);
    assert_eq!(host.kernel().admission_charges(), (2, 0));
    host.shutdown();
}

#[test]
fn expired_amount_edit_does_not_revive_and_explicit_ttl_extension_uses_anchor_and_new_cap() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        4,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    let anchor = NOW;
    let original = anchor + TTL_US;
    start_round(&mut host, &transport, NOW, 1);
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, original)));

    // The start must drain before any DRAIN-class budget edit can install; its
    // charged start still occupies normal until t0+60s.
    transport.complete(0);
    let mut drained = NOW;
    pump_rounds_empty(&mut host, &mut drained);

    // At the original deadline the raise is expired: normal is full and the
    // empty extra pool must still refuse.
    assert_eq!(host.deliver(channel_event(), original), 0);
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    assert_eq!(host.kernel().active_burst(), None);

    // t0+31s: burst 1 -> 2 after expiry is an amount-only edit. It must not
    // revive the raise; until stays the original anchor+TTL (expired).
    let amount_at = NOW + 31 * SECOND;
    replace_and_drain(&mut host, owner, amount_at, 2, |c| c.limits.budget.burst = Some(2));
    assert_eq!(host.kernel().active_burst(), None, "an expired raise must stay expired on an amount edit");
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    assert_eq!(
        host.deliver(channel_event(), amount_at + SECOND),
        0,
        "changing the burst cap after expiry must not admit another start"
    );
    assert_eq!(host.kernel().admission_charges(), (1, 2));
    assert_eq!(transport.streams(), 1);

    // t0+33s: an explicit TTL extension uses the original anchor t0 and the
    // stored new cap 2: until = t0+60s (not t0+33s+60s), and the next two
    // extra starts are admitted.
    let extend_at = NOW + 33 * SECOND;
    replace_and_drain(&mut host, owner, extend_at, 3, |c| {
        c.limits.budget.burst_ttl_ms = Some(60_000);
    });
    let extended = anchor + 60_000_000;
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 2, extended)),
        "an explicit TTL extension measures from the original anchor and carries the new cap"
    );
    assert_ne!(host.kernel().active_burst(), Some((owner, 2, extend_at + 60_000_000)));
    start_round(&mut host, &transport, extend_at + SECOND, 2);
    start_round(&mut host, &transport, extend_at + 2 * SECOND, 3);
    assert_eq!(
        host.deliver(channel_event(), extend_at + 3 * SECOND),
        0,
        "the stored cap of two extra starts is enforced after the TTL extension"
    );
    assert_eq!(host.kernel().admission_charges(), (3, 3));
    host.shutdown();
}

#[test]
fn unrelated_edits_without_a_raise_do_not_create_one() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(1, 2, 4, json!({"rpm_class": "shared"}));
    let (mut host, handles) = boot(doc, transport.clone());
    let owner = handles[0];
    assert_eq!(host.kernel().active_burst(), None, "no burst is configured");
    start_round(&mut host, &transport, NOW, 1);
    assert_eq!(host.kernel().admission_charges(), (1, 0));

    replace_and_drain(&mut host, owner, NOW + SECOND, 2, |c| c.inference.effort = Effort::Low);
    assert_eq!(host.kernel().active_burst(), None, "an unrelated edit grants no temporary raise");
    assert_eq!(host.kernel().admission_charges(), (1, 0));
    assert_eq!(
        host.deliver(channel_event(), NOW + 2 * SECOND),
        0,
        "the spent normal pool still refuses without a raise"
    );
    assert_eq!(transport.streams(), 1);
    assert_eq!(host.kernel().admission_charges(), (1, 1));
    assert!(
        denied_events(&host).is_empty(),
        "a temporarily refused broadcast event is pending, not permanently denied"
    );
    let waits = wait_events(&host);
    assert_eq!(waits.len(), 1, "one truthful wait: {waits:?}");
    assert_eq!(waits[0].trigger, Some(owner));
    assert_eq!(waits[0].data["reason"], json!("per-minute quota spent"));
    assert_eq!(waits[0].data["wait"], json!(true));
    assert_eq!(waits[0].at_us, NOW + 2 * SECOND);
    let ledger = host.kernel().event_ledger(owner).expect("event ledger");
    assert_eq!(
        (ledger.offered, ledger.admitted, ledger.merged, ledger.dropped, ledger.pending),
        (2, 1, 0, 0, 1),
        "one pending offer, no denial or hidden replay"
    );
    assert_eq!(ledger.pending_since_us, Some(NOW + 2 * SECOND));
    assert!(host.kernel().has_pending_event(owner));
    host.shutdown();
}

#[test]
fn retarget_event_preserves_the_raise_until() {
    let transport = Arc::new(ManualTransport::default());
    let doc = config_doc(
        1,
        2,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let (mut host, handles) = boot(doc, transport);
    let owner = handles[0];
    let deadline = NOW + TTL_US;
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    // A sole context.anchor change is the Retargeted config event, not Edited.
    // It binds no budget leaf and must leave the raise's deadline untouched.
    replace_and_drain(&mut host, owner, NOW + SECOND, 2, |c| c.context.anchor = "T1".to_owned());
    assert_eq!(host.kernel().config(owner).unwrap().context.anchor, "T1");
    assert_eq!(
        last_config_paths(&host),
        vec!["context.anchor".to_owned()],
        "changing only the anchor is the Retargeted event path"
    );
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));
    assert_eq!(host.kernel().admission_charges(), (0, 0));
    host.shutdown();
}

const MANAGEMENT_VERBS: &[&str] = &["read", "write", "new", "copy", "reincarnate", "pause", "resume", "stop", "delete"];

fn grant_all_management(host: &mut Host, who: Handle, target: Handle) {
    for verb in MANAGEMENT_VERBS {
        host.harness_mut()
            .allow(who, target, verb)
            .unwrap_or_else(|error| panic!("allow {verb}: {error:?}"));
        host.harness_mut()
            .allow(who, target, &format!("@@{verb}"))
            .unwrap_or_else(|error| panic!("allow @@{verb}: {error:?}"));
    }
}

/// Drive one real `tg` command through a synthetic harness turn, as in
/// trigger_wiring.rs. The synthetic turn has no model stream and commits
/// nothing.
fn run_tg_probe(host: &mut Host, actor: Handle, channel: &str, line: &str, now: u64) -> Result<Value, String> {
    let mut turn = host
        .harness_mut()
        .kernel_mut()
        .trigger(actor, Event::ExternalChannel { channel: channel.to_owned() }, now, || true)
        .ok_or_else(|| "kernel trigger refused the probe actor round".to_owned())?;
    let out = host.harness_mut().tg(&mut turn, line, now).map_err(|error| format!("{error:?}"));
    let kernel = host.harness_mut().kernel_mut();
    if let Ok(stream) = kernel.open_stream(turn, now) {
        let _ = kernel.close_stream(stream, now);
        if let Ok(Some(mut collected)) = kernel.collect_stream(stream, &mut hyperreactor_kernel::timing::Window::new(1)) {
            kernel.commit_branch(&mut collected, vec![json!({"role": "assistant", "content": "done"})]);
            kernel.fail(collected);
        }
    }
    out
}

/// Owner (slot 0, channel go) plus a system manager Trigger used to issue
/// managed `tg set` commands. Base RPM 4 / hard RPM 6 leaves enough ordinary
/// quota for both the in-flight owner round and the synthetic manager turns.
fn tg_doc() -> Value {
    let mut doc = config_doc(
        4,
        6,
        4,
        json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}),
    );
    let mut admin = external_trigger_json("admin", json!({"rpm_class": "shared"}));
    admin["ring"] = json!("system");
    admin["identity"] = json!({"scope": "shared"});
    doc["triggers"].as_array_mut().expect("triggers array").push(admin);
    doc
}

fn capability_doc() -> Value {
    let mut doc = tg_doc();
    doc["triggers"][0]["rights"] = json!(["fire", "renew", "commit", "inference", "hid", "tts"]);
    doc["triggers"][1]["rights"] = json!(["fire", "renew", "commit", "inference", "revoke"]);
    doc
}

#[test]
fn partial_revoke_keeps_the_live_raise_and_does_not_report_completion() {
    use hyperreactor_kernel::Rights;
    let transport = Arc::new(ManualTransport::default());
    let (mut host, handles) = boot(capability_doc(), transport.clone());
    let (owner, manager) = (handles[0], handles[1]);
    for right in ["hid", "tts"] {
        host.allow_root(manager, owner, right).unwrap();
    }
    for i in 1..=3 {
        start_round(&mut host, &transport, NOW, i);
    }
    // The management turn consumes the fourth and last ordinary start.
    let receipt = run_tg_probe(
        &mut host,
        manager,
        "admin",
        "revoke T1 hid,tts",
        NOW + SECOND,
    )
    .unwrap();
    assert_eq!(receipt["revoked"], json!(["hid", "tts"]));
    assert!(!host.kernel().permits(owner, Rights::HID));
    assert!(!host.kernel().permits(owner, Rights::TTS));
    assert!(host.kernel().permits(owner, Rights::FIRE));
    start_round(&mut host, &transport, NOW + 2 * SECOND, 4);
    assert_eq!(host.kernel().admission_charges(), (5, 0));
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, NOW + TTL_US)));
    let events = host.bus().snapshot(0);
    let states: Vec<_> = events
        .iter()
        .filter(|e| e.trigger == Some(owner) && e.kind == EventKind::TriggerStateChanged)
        .collect();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].data["note"], "hid,tts");
    assert_eq!(states[0].data["to"], "revoked");
    assert_eq!(states[0].data["scope"], "capabilities");
    assert_eq!(states[0].data["actor"], "T2");
    let mut projection = hyperreactor_kernel::obs::Projection::new();
    projection.apply_all(events.iter());
    let summary = projection.summary();
    let view = summary.triggers.iter().find(|view| view.slot == 0).unwrap();
    assert_eq!(view.status.as_deref(), Some("running"));
    assert_eq!(view.finish_reason, None);
    assert!(
        !events
            .iter()
            .any(|e| e.trigger == Some(owner) && e.kind == EventKind::TriggerFinished)
    );
    host.shutdown();
}

#[test]
fn partial_revoke_preserves_voice_but_stop_fire_releases_it() {
    use hyperreactor_kernel::voice::{VoiceAckKind, VoiceGate};
    let transport = Arc::new(ManualTransport::default());
    let mut doc = capability_doc();
    doc["kernel"]["admission"]["voice_slots"] = json!(1);
    doc["kernel"]["admission"]["voice_rpm"] = json!(1);
    doc["voice"] = json!({"enabled": true});
    doc["triggers"][0]["source"]["external"]["channel"] = json!("voice");
    doc["triggers"][0]["limits"]["budget"] = json!({"rpm_class": "voice"});
    let (mut host, handles) = boot(doc, transport.clone());
    let (owner, manager) = (handles[0], handles[1]);
    for right in ["hid", "stop"] {
        host.allow_root(manager, owner, right).unwrap();
    }
    let gate = VoiceGate::local();
    run_tg_probe(&mut host, manager, "admin", "revoke T1 hid", NOW + 1).unwrap();
    host.step(NOW + 1);
    let query = gate.query(1, 20, "first", None, NOW + 2).unwrap();
    assert_eq!(
        host.voice_indication(query, NOW + 2).kind,
        VoiceAckKind::Accepted
    );
    wait_for_streams(&mut host, &transport, 1, NOW + 2);
    run_tg_probe(&mut host, manager, "admin", "stop T1 fire", NOW + 3).unwrap();
    host.step(NOW + 3);
    assert_eq!(host.kernel().voice_binding(), None);
    let query = gate.query(2, 21, "second", None, NOW + 4).unwrap();
    assert_eq!(
        host.voice_indication(query, NOW + 4).kind,
        VoiceAckKind::Rejected
    );
    assert_eq!(transport.streams(), 1);
    let finished: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.trigger == Some(owner) && e.kind == EventKind::TriggerFinished)
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].at_us, NOW + 3);
    host.shutdown();
}

fn tg_rig(transport: Arc<ManualTransport>) -> (Host, Handle, Handle) {
    let (mut host, handles) = boot(tg_doc(), transport);
    let owner = handles[0];
    let manager = handles[1];
    grant_all_management(&mut host, manager, manager);
    grant_all_management(&mut host, manager, owner);
    (host, owner, manager)
}

#[test]
fn effective_budget_uses_install_time_when_the_managed_receipt_is_still_queued() {
    let transport = Arc::new(ManualTransport::default());
    let mut doc = tg_doc();
    doc["triggers"][0]["limits"]["budget"] = json!({"rpm_class":"shared"});
    let (mut host, handles) = boot(doc, transport);
    let (owner, manager) = (handles[0], handles[1]);
    grant_all_management(&mut host, manager, owner);
    let old = host
        .kernel_mut()
        .trigger(owner, channel_event(), NOW, || true)
        .unwrap();
    let label = host.trigger_label(owner);
    let patch = json!({"limits":{"budget":{"burst":1,"burst_ttl_ms":TTL_MS}}});
    run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!("set {label} {patch}"),
        NOW + SECOND,
    )
    .unwrap();
    assert_eq!(
        host.kernel().config(owner).unwrap().limits.budget.burst,
        None
    );

    // Advance the kernel clock with another command. No Host step separates
    // the acceptance from the return of the old permit.
    let installed = NOW + 6 * SECOND;
    run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!("get {label}"),
        installed,
    )
    .unwrap();
    host.kernel_mut().fail(old);
    assert_eq!(
        host.kernel().config(owner).unwrap().limits.budget.burst,
        Some(1)
    );
    host.step(installed + SECOND);
    assert_eq!(config_event_count(&host), 2, "both receipts remain visible");
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, installed + TTL_US))
    );
    host.shutdown();
}

#[test]
fn managed_tg_park_early_event_does_not_rearm_and_drain_installs_with_the_original_deadline() {
    let transport = Arc::new(ManualTransport::default());
    let (mut host, owner, manager) = tg_rig(transport.clone());
    let deadline = NOW + TTL_US;
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));
    start_round(&mut host, &transport, NOW, 1);

    // t0+10s: DRAIN-class burst edit while the owner round is in flight parks
    // the replacement. manage.rs queues its Edited event immediately, but the
    // kernel's effective configuration is still burst=1. That early event must
    // not touch the grant: its deadline stays the original t0+30s.
    let park_at = NOW + 10 * SECOND;
    let label = host.trigger_label(owner);
    let parked = run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!(r#"set {label} {{"limits":{{"budget":{{"burst":2}}}}}}"#),
        park_at,
    );
    assert!(parked.is_ok(), "a managed parked budget edit is accepted: {parked:?}");
    host.step(park_at);
    assert_eq!(
        host.kernel().config(owner).unwrap().limits.budget.burst,
        Some(1),
        "the parked replacement is not the effective configuration yet"
    );
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, deadline)),
        "the early parked Edited event must not re-arm or widen the grant"
    );

    // Completing the round drains the slot and installs the parked burst=2.
    // The effective install is the point where the new cap applies; it still
    // preserves the original until instead of measuring a fresh TTL from now.
    transport.complete(0);
    let mut now = park_at;
    pump_rounds_empty(&mut host, &mut now);
    host.step(now);
    assert_eq!(
        host.kernel().config(owner).unwrap().limits.budget.burst,
        Some(2),
        "draining the in-flight round installs the parked budget"
    );
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 2, deadline)),
        "the drained install resizes the cap but keeps the original deadline"
    );
    host.shutdown();
}

#[test]
fn managed_tg_parked_budget_rollback_cancels_without_rearming_on_its_early_event() {
    let transport = Arc::new(ManualTransport::default());
    let (mut host, owner, manager) = tg_rig(transport.clone());
    let deadline = NOW + TTL_US;
    start_round(&mut host, &transport, NOW, 1);
    let label = host.trigger_label(owner);

    // Park burst=2 while the round is in flight.
    let park_at = NOW + 10 * SECOND;
    let parked = run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!(r#"set {label} {{"limits":{{"budget":{{"burst":2}}}}}}"#),
        park_at,
    );
    assert!(parked.is_ok(), "parked budget edit accepted: {parked:?}");
    host.step(park_at);
    assert_eq!(host.kernel().active_burst(), Some((owner, 1, deadline)));

    // While burst=2 is parked, set burst back to 1: manage.rs builds this
    // event against the parked configuration (before=burst2, after=burst1);
    // its early Edited event arrives while the kernel still has the effective
    // burst=1. Comparing event.before with the effective config would mistake
    // this for a budget change and restart the TTL. Tracking the last applied
    // effective budget sees no change and cancels the pending replacement.
    let cancel_at = NOW + 11 * SECOND;
    let cancelled = run_tg_probe(
        &mut host,
        manager,
        "admin",
        &format!(r#"set {label} {{"limits":{{"budget":{{"burst":1}}}}}}"#),
        cancel_at,
    );
    assert!(cancelled.is_ok(), "rolling the parked budget back is accepted: {cancelled:?}");
    host.step(cancel_at);
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, deadline)),
        "the rollback early event must not rearm the original grant"
    );

    // Drain the round: the pending replacement was cancelled, so nothing is
    // installed and the original grant keeps its original deadline.
    transport.complete(0);
    let mut now = cancel_at;
    pump_rounds_empty(&mut host, &mut now);
    host.step(now);
    assert_eq!(host.kernel().config(owner).unwrap().limits.budget.burst, Some(1));
    assert_eq!(
        host.kernel().active_burst(),
        Some((owner, 1, deadline)),
        "a cancelled parked budget edit never installs or moves the deadline"
    );
    host.shutdown();
}

#[cfg(feature = "sqlite")]
fn temp_dir(label: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_DIR: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "hr-boost-{}-{}-{}",
        std::process::id(),
        label,
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temporary checkpoint directory");
    dir
}

fn recovery_config(dir: &Path) -> HostConfig {
    let doc = json!({
        "model": model_section(),
        "kernel": {"slots": 8, "admission": {
            "base_rpm": 4, "hard_rpm": 5, "voice_rpm": 1, "voice_slots": 1, "concurrency": 4
        }},
        "triggers": [
            external_trigger_json("voice", json!({"rpm_class": "voice"})),
            external_trigger_json("go", json!({"rpm_class": "shared", "burst": 1, "burst_ttl_ms": TTL_MS}))
        ]
    });
    let mut config = parse_doc(doc);
    config.security.policy = open_policy();
    config.tools.enabled = false;
    config.archive.path = Some(dir.join("archive.sqlite").to_string_lossy().into_owned());
    config.archive.mode = Some(ArchiveMode::Durable);
    config.checkpoint.mode = CheckpointMode::Durable;
    config.checkpoint.path = Some(dir.join("state.json").to_string_lossy().into_owned());
    config
}

#[cfg(not(feature = "sqlite"))]
#[test]
fn durable_budget_recovery_is_refused_without_archive_support() {
    let config = recovery_config(Path::new("unused"));
    let errors = config.resolve(NOW).expect_err("a durable restore needs SQLite");
    assert!(
        errors.iter().any(|error| error.path == "archive"
            && error.message.contains("no SQL archive support")),
        "{errors:?}"
    );
}

#[cfg(feature = "sqlite")]
fn recovery_host(config: HostConfig, transport: Arc<dyn ModelTransport + Send + Sync>) -> Host {
    use hyperreactor_kernel::host::testing::scene;
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/boost-recovery", 1, 1)));
    let clock = Arc::new(ManualClock::new(NOW));
    let mut deps = HostDeps::new(device);
    deps.model = Some(transport);
    deps.clock = clock;
    deps.output = Arc::new(RecordingOutput::new());
    Host::try_new(config, deps).expect("the durable host starts")
}

#[cfg(feature = "sqlite")]
fn recovered_host(dir: &Path) -> (Host, Handle, Handle) {
    let config = recovery_config(dir);
    let planned = config.resolve(NOW).expect("the recovery fixture resolves").triggers;
    let mut host = recovery_host(config, Arc::new(ManualTransport::default()));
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
    let voice = handles[0];
    let burst = handles[1];
    let saved_deadline = NOW + TTL_US;
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    assert_eq!(host.kernel().active_burst(), Some((burst, 1, saved_deadline)));
    let revision = host.checkpoint_now().expect("explicit durable checkpoint");
    assert!(revision >= 1);
    host.shutdown();
    drop(host);

    // A fresh Host restores the definitions and kernel counters into a fresh
    // admission (the checkpoint carries neither voice binding nor boost). The
    // host table is seeded from the restored effective budget with anchor None.
    let mut restarted = recovery_host(recovery_config(dir), Arc::new(ManualTransport::default()));
    assert!(restarted.recovery_report().is_some_and(|report| report.recovered));
    assert_eq!(restarted.kernel().voice_binding(), None, "admission lanes are not checkpointed");
    assert_eq!(restarted.kernel().active_burst(), None, "the raise is not checkpointed");
    assert_eq!(restarted.resume_all_recovered(), 2);
    let voice = restarted.harness().resolve("T1").expect("restored voice owner");
    let burst = restarted.harness().resolve("T2").expect("restored burst owner");
    (restarted, voice, burst)
}

#[cfg(feature = "sqlite")]
#[test]
fn recovery_first_explicit_ttl_edit_grants_immediately_and_a_later_unrelated_edit_does_not_extend() {
    let dir = temp_dir("recovery-explicit");
    let (mut host, voice, burst) = recovered_host(&dir);

    // The first effective edit after recovery is an explicit TTL change. It
    // must not be swallowed by a baseline-only branch: the seeded restored
    // declaration (anchor None) differs, so a new grant starts at edit_at.
    let edit_at = NOW + SECOND;
    replace_and_drain(&mut host, burst, edit_at, 2, |c| {
        c.limits.budget.burst_ttl_ms = Some(60_000);
    });
    let granted = edit_at + 60_000_000;
    assert_eq!(
        host.kernel().active_burst(),
        Some((burst, 1, granted)),
        "the first explicit TTL edit after recovery grants immediately from its effective instant"
    );

    // A following unrelated edit keeps that grant and deadline.
    replace_and_drain(&mut host, burst, edit_at + SECOND, 3, |c| c.inference.effort = Effort::Low);
    assert_eq!(
        host.kernel().active_burst(),
        Some((burst, 1, granted)),
        "an unrelated edit after recovery neither grants nor extends"
    );

    // The same first edit for the voice-class Trigger binds the restored
    // voice owner again; admission is fresh after restart.
    replace_and_drain(&mut host, voice, edit_at + 2 * SECOND, 2, |c| c.limits.max_fires = Some(9000));
    assert_eq!(
        host.kernel().voice_binding(),
        Some(voice),
        "an unrelated effective edit after recovery binds the restored voice owner again"
    );
    host.shutdown();
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(feature = "sqlite")]
#[test]
fn recovery_first_unrelated_edit_grants_no_raise_and_a_later_explicit_edit_grants_from_its_instant() {
    let dir = temp_dir("recovery-unrelated");
    let (mut host, voice, burst) = recovered_host(&dir);

    // Seeded baseline equals the restored effective budget, so an unrelated
    // first edit after recovery must not create a new raise or fresh TTL.
    let first = NOW + SECOND;
    replace_and_drain(&mut host, burst, first, 2, |c| c.inference.effort = Effort::Low);
    assert_eq!(
        host.kernel().active_burst(),
        None,
        "the first unrelated edit after recovery must not grant a raise"
    );
    replace_and_drain(&mut host, voice, first + SECOND, 2, |c| c.limits.max_fires = Some(9000));
    assert_eq!(
        host.kernel().voice_binding(),
        Some(voice),
        "an unrelated effective edit after recovery still refreshes voice"
    );

    // A real budget edit after that baseline comparison grants from its own
    // effective instant, not from the checkpoint's saved time.
    let edit_at = first + 2 * SECOND;
    replace_and_drain(&mut host, burst, edit_at, 3, |c| {
        c.limits.budget.burst_ttl_ms = Some(60_000);
    });
    assert_eq!(
        host.kernel().active_burst(),
        Some((burst, 1, edit_at + 60_000_000)),
        "an explicit budget edit after recovery grants a new raise from its effective instant"
    );
    host.shutdown();
    drop(host);
    let _ = std::fs::remove_dir_all(dir);
}
