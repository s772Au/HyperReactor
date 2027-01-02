//! Observability: schema round-trip, bus bounds and ordering, JSONL sink,
//! panel server endpoints and the hand-computed projection fixture.
//!
//! See `docs/OBSERVABILITY.md` for the definitions asserted here.

use hyperreactor_kernel::obs::*;
use hyperreactor_kernel::{Kernel, Rights};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Every kind named by `docs/ARCHITECTURE.md` section 9, in document order.
const SECTION_NINE: [&str; 30] = [
    "trigger.created",
    "trigger.config_changed",
    "trigger.state_changed",
    "trigger.fired",
    "trigger.pre_roll",
    "trigger.finished",
    "round.started",
    "round.assembled",
    "round.first_token",
    "round.first_action",
    "round.committed",
    "round.finished",
    "round.aborted",
    "effect.queued",
    "effect.dispatched",
    "effect.applied",
    "effect.rejected",
    "effect.uncertain",
    "grant.changed",
    "admission.wait",
    "admission.denied",
    "frame.captured",
    "frame.dropped",
    "frame.selected",
    "frame.missing",
    "program.enqueued",
    "program.started",
    "program.finished",
    "program.cancelled",
    "estop",
];

fn handles() -> (hyperreactor_kernel::Handle, hyperreactor_kernel::Handle) {
    let mut kernel = Kernel::new(4);
    let first = kernel.register(0, Rights::FIRE).expect("slot 0");
    let second = kernel.register(1, Rights::FIRE).expect("slot 1");
    (first, second)
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hr-obs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// The fixture documented in `docs/OBSERVABILITY.md`; the same numbers are
/// asserted by `browser/panel.test.mjs`.
fn fixture() -> Vec<ObsEvent> {
    let (t1, t2) = handles();
    let mut events: Vec<ObsEvent> = Vec::new();
    let mut push = |at_us: u64, kind: EventKind, trigger: Option<hyperreactor_kernel::Handle>, round: Option<u64>, data: Value| {
        events.push(ObsEvent {
            seq: 0,
            at_us,
            kind,
            trigger,
            round,
            data,
        });
    };

    push(1_000_000, EventKind::TriggerCreated, Some(t1), None, json!({"config_version": 1, "source": "host"}));
    push(1_000_000, EventKind::TriggerCreated, Some(t2), None, json!({"config_version": 1, "source": "model"}));
    push(
        1_000_100,
        EventKind::TriggerConfigChanged,
        Some(t1),
        None,
        json!({"version": 2, "actor": "model", "changes": [{"path": "source.period_ms", "before": 1000, "after": 500}]}),
    );
    push(
        1_000_200,
        EventKind::TriggerStateChanged,
        Some(t1),
        None,
        json!({"from": "running", "to": "running", "next_due_us": 1_500_000}),
    );
    push(
        1_000_300,
        EventKind::GrantChanged,
        Some(t1),
        None,
        json!({"holder": "T2", "verb": "fire", "level": "use", "action": "grant", "source": "host"}),
    );

    push(1_100_000, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    push(1_150_000, EventKind::FrameCaptured, None, None, json!({"feed": "cursor"}));
    push(1_200_000, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    push(1_200_000, EventKind::FrameDropped, None, None, json!({"feed": "screen", "count": 1, "reason": "budget"}));
    push(1_300_000, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    push(1_300_000, EventKind::FrameSelected, None, None, json!({"feed": "screen", "count": 2}));
    push(1_350_000, EventKind::FrameCaptured, None, None, json!({"feed": "cursor"}));
    push(1_400_000, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    push(1_500_000, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    push(1_500_000, EventKind::FrameMissing, None, None, json!({"feed": "screen", "count": 2}));

    push(1_500_000, EventKind::AdmissionWait, Some(t1), Some(1), json!({"reason": "rpm", "waited_us": 40_000}));
    push(1_500_000, EventKind::TriggerPreRoll, Some(t1), None, json!({"lead_ms": 200}));
    push(1_500_000, EventKind::TriggerFired, Some(t1), Some(1), json!({"next_due_us": 2_000_000}));
    push(1_500_000, EventKind::RoundStarted, Some(t1), Some(1), json!({"target": "llm"}));
    push(1_510_000, EventKind::RoundAssembled, Some(t1), Some(1), json!({"blocks": 3}));
    push(1_550_000, EventKind::FrameCaptured, None, None, json!({"feed": "cursor"}));
    push(1_600_000, EventKind::RoundFirstToken, Some(t1), Some(1), json!({}));
    push(1_650_000, EventKind::RoundFirstAction, Some(t1), Some(1), json!({}));
    push(1_650_000, EventKind::EffectQueued, Some(t1), Some(1), json!({"effect_id": 1, "op": "click"}));
    push(1_655_000, EventKind::EffectDispatched, Some(t1), Some(1), json!({"effect_id": 1, "op": "click"}));
    push(1_660_000, EventKind::EffectApplied, Some(t1), Some(1), json!({"effect_id": 1, "op": "click"}));
    push(1_670_000, EventKind::EffectQueued, Some(t1), Some(1), json!({"effect_id": 2, "op": "fill"}));
    push(1_675_000, EventKind::EffectDispatched, Some(t1), Some(1), json!({"effect_id": 2, "op": "fill"}));
    push(1_690_000, EventKind::EffectApplied, Some(t1), Some(1), json!({"effect_id": 2, "op": "fill"}));
    push(1_700_000, EventKind::EffectQueued, Some(t1), Some(1), json!({"effect_id": 3, "op": "press"}));
    push(1_705_000, EventKind::EffectDispatched, Some(t1), Some(1), json!({"effect_id": 3, "op": "press"}));
    push(
        1_710_000,
        EventKind::EffectRejected,
        Some(t1),
        Some(1),
        json!({"effect_id": 3, "op": "press", "reason": "stale"}),
    );
    push(1_720_000, EventKind::RoundCommitted, Some(t1), Some(1), json!({"branch": "B7"}));
    push(1_730_000, EventKind::RoundFinished, Some(t1), Some(1), json!({"outcome": "continued"}));

    push(
        1_800_000,
        EventKind::ProgramEnqueued,
        Some(t2),
        Some(2),
        json!({"program": "P17", "function": "predict", "instance": "a"}),
    );
    push(
        1_800_000,
        EventKind::ProgramEnqueued,
        Some(t2),
        Some(2),
        json!({"program": "P17", "function": "predict", "instance": "b"}),
    );
    push(
        1_810_000,
        EventKind::ProgramStarted,
        Some(t2),
        Some(2),
        json!({"program": "P17", "function": "predict", "instance": "a"}),
    );
    push(
        1_850_000,
        EventKind::ProgramCancelled,
        Some(t2),
        Some(2),
        json!({"program": "P17", "function": "predict", "instance": "b", "reason": "revoked"}),
    );
    push(1_900_000, EventKind::RoundStarted, Some(t2), Some(2), json!({"target": "program"}));
    push(
        1_900_000,
        EventKind::TriggerStateChanged,
        Some(t2),
        None,
        json!({"from": "running", "to": "running", "next_due_us": 2_500_000}),
    );

    push(2_000_000, EventKind::TriggerFired, Some(t1), Some(3), json!({"next_due_us": 2_500_000}));
    push(2_000_000, EventKind::RoundStarted, Some(t1), Some(3), json!({"target": "llm"}));
    push(2_150_000, EventKind::RoundFirstToken, Some(t1), Some(3), json!({}));
    push(2_200_000, EventKind::RoundFirstAction, Some(t1), Some(3), json!({}));
    push(2_210_000, EventKind::EffectQueued, Some(t1), Some(3), json!({"effect_id": 1, "op": "click"}));
    push(2_215_000, EventKind::EffectDispatched, Some(t1), Some(3), json!({"effect_id": 1, "op": "click"}));
    push(2_225_000, EventKind::EffectApplied, Some(t1), Some(3), json!({"effect_id": 1, "op": "click"}));
    push(2_230_000, EventKind::EffectQueued, Some(t1), Some(3), json!({"effect_id": 2, "op": "dblclick"}));
    push(2_235_000, EventKind::EffectDispatched, Some(t1), Some(3), json!({"effect_id": 2, "op": "dblclick"}));
    push(
        2_240_000,
        EventKind::EffectUncertain,
        Some(t1),
        Some(3),
        json!({"effect_id": 2, "op": "dblclick", "reason": "timeout"}),
    );
    push(2_250_000, EventKind::RoundAborted, Some(t1), Some(3), json!({"reason": "cancelled"}));
    push(2_400_000, EventKind::AdmissionDenied, Some(t1), Some(3), json!({"reason": "budget"}));

    push(2_500_000, EventKind::TriggerFired, Some(t1), Some(4), json!({"next_due_us": 3_000_000}));
    push(2_500_000, EventKind::RoundStarted, Some(t1), Some(4), json!({"target": "llm"}));
    push(2_900_000, EventKind::RoundFirstToken, Some(t1), Some(4), json!({}));
    push(2_950_000, EventKind::RoundFirstAction, Some(t1), Some(4), json!({}));
    push(3_000_000, EventKind::RoundFinished, Some(t1), Some(4), json!({"outcome": "continued"}));
    push(
        3_000_000,
        EventKind::TriggerFinished,
        Some(t1),
        None,
        json!({"status": "exhausted", "reason": "max_fires"}),
    );
    push(3_000_000, EventKind::Estop, None, None, json!({"reason": "panel", "source": "panel"}));

    events
}

fn fixture_on_bus() -> (EventBus, Vec<ObsEvent>) {
    let bus = EventBus::new(1024);
    let events = fixture();
    for event in &events {
        bus.emit_event(event.clone());
    }
    (bus.clone(), bus.snapshot(0))
}

fn projection_of_fixture() -> Summary {
    let (_, events) = fixture_on_bus();
    let mut projection = Projection::new();
    projection.apply_all(events.iter());
    projection.summary()
}

#[test]
fn event_kinds_cover_section_nine() {
    let names: Vec<&str> = EventKind::ALL.iter().map(EventKind::as_str).collect();
    assert_eq!(names, SECTION_NINE);
    assert_eq!(EventKind::ALL.len(), SECTION_NINE.len());
    for (kind, name) in EventKind::ALL.iter().zip(SECTION_NINE) {
        assert_eq!(EventKind::from_name(name), *kind);
        assert!(kind.is_known());
        let encoded = serde_json::to_string(kind).expect("encode kind");
        assert_eq!(encoded, format!("\"{name}\""));
    }
}

#[test]
fn unknown_kind_round_trips_through_other() {
    let event = ObsEvent::new(42, EventKind::Other("vendor.sparkle".to_string()))
        .with_round(7)
        .with_data(json!({"note": "from a newer producer"}));
    let encoded = serde_json::to_string(&event).expect("encode event");
    assert!(encoded.contains("\"kind\":\"vendor.sparkle\""));
    let decoded: ObsEvent = serde_json::from_str(&encoded).expect("decode event");
    assert_eq!(decoded, event);
    assert!(!decoded.kind.is_known());

    let from_wire: ObsEvent =
        serde_json::from_str(r#"{"seq":9,"at_us":5,"kind":"future.kind","data":{"x":1}}"#)
            .expect("decode unknown kind");
    assert_eq!(from_wire.kind, EventKind::Other("future.kind".to_string()));
    assert_eq!(from_wire.seq, 9);
    assert_eq!(from_wire.trigger, None);
    assert_eq!(from_wire.round, None);
}

#[test]
fn event_round_trip_keeps_every_field() {
    let (t1, _) = handles();
    let event = ObsEvent::new(1_234, EventKind::EffectApplied)
        .with_trigger(t1)
        .with_round(11)
        .with_data(json!({"effect_id": 3, "op": "click", "detail": "ok"}));
    let encoded = serde_json::to_string(&event).expect("encode");
    let value: Value = serde_json::from_str(&encoded).expect("decode as value");
    assert_eq!(value["seq"], json!(0));
    assert_eq!(value["at_us"], json!(1_234));
    assert_eq!(value["kind"], json!("effect.applied"));
    assert_eq!(value["round"], json!(11));
    assert_eq!(value["trigger"]["slot"], json!(0));
    assert_eq!(value["trigger"]["generation"], json!(1));
    let decoded: ObsEvent = serde_json::from_str(&encoded).expect("decode");
    assert_eq!(decoded, event);
    assert_eq!(decoded.trigger, Some(t1));
    assert_eq!(decoded.trigger_ref().map(|r| r.label()), Some("T1".to_string()));
}

#[test]
fn bus_drops_oldest_and_counts_dropped() {
    let bus = EventBus::new(3);
    for at_us in 1..=5 {
        bus.emit(at_us, EventKind::TriggerFired, None, Some(at_us), Value::Null);
    }
    let stats = bus.stats();
    assert_eq!(stats.latest_seq, 5);
    assert_eq!(stats.emitted, 5);
    assert_eq!(stats.dropped, 2);
    assert_eq!(stats.retained, 3);
    assert_eq!(stats.capacity, 3);
    let seqs: Vec<u64> = bus.snapshot(0).iter().map(|event| event.seq).collect();
    assert_eq!(seqs, vec![3, 4, 5]);
    assert_eq!(bus.dropped(), 2);
}

#[test]
fn subscribers_receive_events_in_seq_order() {
    let bus = EventBus::new(64);
    let mut first = bus.subscribe();
    let mut second = bus.subscribe_since(0);
    for at_us in 1..=4 {
        bus.emit(at_us, EventKind::RoundStarted, None, Some(at_us), json!({"target": "llm"}));
    }
    let a: Vec<u64> = first.poll().iter().map(|event| event.seq).collect();
    let b: Vec<u64> = second.poll().iter().map(|event| event.seq).collect();
    assert_eq!(a, vec![1, 2, 3, 4]);
    assert_eq!(b, vec![1, 2, 3, 4]);
    assert_eq!(first.cursor(), 4);
    assert_eq!(first.lagged(), 0);
    assert!(first.poll().is_empty());

    bus.emit(5, EventKind::RoundFinished, None, Some(1), Value::Null);
    assert_eq!(first.next().map(|event| event.seq), Some(5));
    assert_eq!(second.next_timeout(Duration::from_millis(200)).map(|event| event.seq), Some(5));
    assert!(first.next_timeout(Duration::from_millis(20)).is_none());
}

#[test]
fn snapshot_returns_only_greater_seq() {
    let bus = EventBus::new(16);
    for at_us in 1..=6 {
        bus.emit(at_us, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    }
    assert_eq!(bus.snapshot(0).len(), 6);
    assert_eq!(
        bus.snapshot(2).iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![3, 4, 5, 6]
    );
    assert!(bus.snapshot(6).is_empty());
    assert!(bus.snapshot(99).is_empty());
    assert!(bus.snapshot(0).iter().all(|event| event.seq > 0));
}

#[test]
fn subscription_reports_events_the_ring_evicted() {
    let bus = EventBus::new(2);
    for at_us in 1..=5 {
        bus.emit(at_us, EventKind::FrameCaptured, None, None, Value::Null);
    }
    let mut subscription = bus.subscribe();
    let batch = subscription.poll();
    assert_eq!(batch.iter().map(|event| event.seq).collect::<Vec<_>>(), vec![4, 5]);
    assert_eq!(subscription.lagged(), 3);
    assert_eq!(subscription.cursor(), 5);
}

#[test]
fn jsonl_lines_are_objects_with_seq_at_us_and_kind() {
    let dir = temp_dir("lines");
    let path = dir.join("events.jsonl");
    let sink = JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open sink");
    let (_, events) = fixture_on_bus();
    for event in &events {
        assert!(sink.write(event));
    }
    sink.close();

    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(lines.len(), events.len());
    for (line, event) in lines.iter().zip(&events) {
        let value: Value = serde_json::from_str(line).expect("line is json");
        assert!(value.is_object());
        assert_eq!(value["seq"], json!(event.seq));
        assert_eq!(value["at_us"], json!(event.at_us));
        assert_eq!(value["kind"], json!(event.kind.as_str()));
    }
    let stats = sink.stats();
    assert_eq!(stats.written, events.len() as u64);
    assert_eq!(stats.dropped, 0);
    assert_eq!(stats.errors, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonl_persists_sensitive_event_payloads_without_pattern_redaction() {
    // G3 boundary: JSONL is a raw sensitive data surface (see
    // docs/architecture/TRUST-BOUNDARIES.md). The sink serializes the payload
    // as emitted; callers must emit already-redacted data if they need it.
    // Updating this characterization test belongs to the D-01 decision.
    let dir = temp_dir("raw-canary");
    let path = dir.join("events.jsonl");
    let sink = JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open sink");
    let event = ObsEvent {
        seq: 9,
        at_us: 1_500_000,
        kind: EventKind::RoundAborted,
        trigger: None,
        round: Some(2),
        data: json!({
            "api_key": "sk-abcdefghijklmnopqrstuvwx",
            "password": "hunter2",
            "page_text": "SYNTHETIC-PAGE-TEXT-CANARY",
            "model_body": "SYNTHETIC-MODEL-BODY-CANARY",
            "changes": [{
                "path": "input.blocks[0].text",
                "before": "SYNTHETIC-BEFORE-CANARY",
                "after": "SYNTHETIC-AFTER-CANARY",
            }],
        }),
    };
    assert!(sink.write(&event));
    sink.close();

    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    for canary in [
        "sk-abcdefghijklmnopqrstuvwx",
        "hunter2",
        "SYNTHETIC-PAGE-TEXT-CANARY",
        "SYNTHETIC-MODEL-BODY-CANARY",
        "SYNTHETIC-BEFORE-CANARY",
        "SYNTHETIC-AFTER-CANARY",
    ] {
        assert!(
            raw.contains(canary),
            "JSONL serializes the emitted payload unchanged: {canary} missing"
        );
    }
    let line: Value = serde_json::from_str(raw.trim()).expect("json line");
    assert_eq!(line["seq"], json!(9));
    assert_eq!(line["kind"], json!("round.aborted"));
    assert_eq!(
        line["data"]["api_key"],
        json!("sk-abcdefghijklmnopqrstuvwx")
    );
    assert_eq!(line["data"]["password"], json!("hunter2"));
    assert_eq!(
        line["data"]["changes"][0]["before"],
        json!("SYNTHETIC-BEFORE-CANARY")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn jsonl_rotates_when_the_file_exceeds_the_configured_size() {
    let dir = temp_dir("rotate");
    let path = dir.join("events.jsonl");
    let sink = JsonlSink::open(
        &path,
        JsonlSinkConfig {
            max_file_bytes: 512,
            max_backups: 3,
            queue_capacity: 64,
            flush_every: 4,
        },
    )
    .expect("open sink");
    let (_, events) = fixture_on_bus();
    for event in &events {
        sink.write(event);
    }
    sink.close();

    let stats = sink.stats();
    assert!(stats.rotations >= 4, "expected several rotations, got {}", stats.rotations);
    let mut seen: Vec<u64> = Vec::new();
    let mut files = vec![path.clone()];
    for index in 1..=3 {
        let backup = dir.join(format!("events.jsonl.{index}"));
        if backup.exists() {
            files.push(backup);
        }
    }
    assert_eq!(files.len(), 4, "current file plus the configured backups");
    assert!(!dir.join("events.jsonl.4").exists(), "backups beyond the limit must be dropped");
    for file in files.iter().rev() {
        let raw = std::fs::read_to_string(file).expect("read rotated file");
        for line in raw.lines() {
            let value: Value = serde_json::from_str(line).expect("rotated line is json");
            assert!(value.is_object());
            seen.push(value["seq"].as_u64().expect("seq"));
        }
    }
    // Oldest backup first, current file last: contiguous and ascending.
    assert!(seen.windows(2).all(|pair| pair[1] == pair[0] + 1));
    assert_eq!(seen.last(), Some(&(events.len() as u64)));
    assert!(seen[0] > 1, "older rotations must have been discarded, kept {}", seen[0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sink_pump_copies_bus_events() {
    let dir = temp_dir("pump");
    let path = dir.join("events.jsonl");
    let bus = EventBus::new(256);
    let sink = Arc::new(JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open sink"));
    let mut pump = SinkPump::start(&bus, sink.clone());
    for at_us in 1..=10 {
        bus.emit(at_us * 1000, EventKind::RoundStarted, None, Some(at_us), Value::Null);
    }
    pump.stop();
    sink.close();
    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json line")["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, (1..=10).collect::<Vec<u64>>());
    let _ = std::fs::remove_dir_all(&dir);
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("response body is json")
    }
}

fn request(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut head = format!("{method} {target} HTTP/1.1\r\n");
    if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
        head.push_str(&format!("Host: 127.0.0.1:{}\r\n", addr.port()));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    if let Some(body) = body {
        stream.write_all(body.as_bytes())?;
    }
    stream.flush()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();
    Ok(Response {
        status,
        headers,
        body: body.to_string(),
    })
}

fn panel() -> (PanelServer, EventBus, Arc<Mutex<Vec<EstopRequest>>>) {
    let bus = EventBus::new(512);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| {
        sink.lock().expect("estop log").push(request);
    });
    let server = PanelServer::bind(bus.clone(), 0, estop).expect("bind panel");
    (server, bus, calls)
}

#[test]
fn panel_binds_loopback_only() {
    let (server, _, _) = panel();
    let addr = server.local_addr();
    assert_eq!(addr.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert!(addr.ip().is_loopback());
    assert_eq!(server.url(), format!("http://127.0.0.1:{}/", addr.port()));

    let bus = EventBus::new(8);
    let estop: EstopHandler = Arc::new(|_| {});
    let refused = PanelServer::bind_addr(bus, SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), estop.clone());
    assert!(refused.is_err());
    assert_eq!(
        refused.err().map(|error| error.kind()),
        Some(std::io::ErrorKind::InvalidInput)
    );
    let refused_v6 = PanelServer::bind_addr(
        EventBus::new(8),
        SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)),
        estop,
    );
    assert!(refused_v6.is_err());
}

#[test]
fn panel_serves_page_summary_and_incremental_events() {
    let (server, bus, _) = panel();
    let addr = server.local_addr();
    let page = request(addr, "GET", "/", &[], None).expect("get page");
    assert_eq!(page.status, 200);
    assert_eq!(page.header("content-type"), Some("text/html; charset=utf-8"));
    assert!(page.body.contains("<html"), "panel page must be html");
    assert!(page.body.contains("HRt"));
    assert_eq!(page.header("connection"), Some("close"));

    for event in fixture() {
        bus.emit_event(event);
    }
    let summary = request(addr, "GET", "/summary", &[], None).expect("get summary");
    assert_eq!(summary.status, 200);
    assert_eq!(summary.header("content-type"), Some("application/json; charset=utf-8"));
    let value = summary.json();
    assert_eq!(value["seq"], json!(59));
    assert_eq!(value["wall_us"], json!(2_000_000));
    assert_eq!(value["counts"]["rounds"], json!(4));
    assert_eq!(value["metrics"]["action_rate_per_s"], json!(1.5));
    assert_eq!(value["frames"]["actual_fps"], json!(15.0));
    assert_eq!(value["triggers"].as_array().map(Vec::len), Some(2));

    let all = request(addr, "GET", "/events", &[], None).expect("get events");
    assert_eq!(all.status, 200);
    assert_eq!(all.json()["events"].as_array().map(Vec::len), Some(59));
    assert_eq!(all.json()["latest"], json!(59));
    assert_eq!(all.json()["dropped"], json!(0));

    let tail = request(addr, "GET", "/events?since=57", &[], None).expect("get tail");
    let seqs: Vec<u64> = tail.json()["events"]
        .as_array()
        .expect("events array")
        .iter()
        .map(|event| event["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, vec![58, 59]);
    assert_eq!(tail.json()["since"], json!(57));

    let bad = request(addr, "GET", "/events?since=abc", &[], None).expect("bad since");
    assert_eq!(bad.status, 400);
}

#[test]
fn panel_estop_fires_the_callback_exactly_once_per_request() {
    let (server, _, calls) = panel();
    let addr = server.local_addr();

    let accepted = request(
        addr,
        "POST",
        "/estop",
        &[("X-HRt-Estop", "1"), ("Content-Type", "application/json")],
        Some(r#"{"reason":"operator"}"#),
    )
    .expect("post estop");
    assert_eq!(accepted.status, 200);
    assert_eq!(accepted.json()["ok"], json!(true));
    {
        let log = calls.lock().expect("estop log");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].reason, "operator");
        assert_eq!(log[0].source, "panel");
        assert!(log[0].remote.ip().is_loopback());
    }

    // A second accepted request fires once more, never twice.
    let again = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("")).expect("post estop again");
    assert_eq!(again.status, 200);
    {
        let log = calls.lock().expect("estop log");
        assert_eq!(log.len(), 2);
        assert_eq!(log[1].reason, "panel");
    }

    // Rejected requests never reach the host.
    let no_header = request(addr, "POST", "/estop", &[], Some("{}")).expect("post estop without header");
    assert_eq!(no_header.status, 403);
    let wrong_method = request(addr, "GET", "/estop", &[], None).expect("get estop");
    assert_eq!(wrong_method.status, 405);
    assert_eq!(wrong_method.header("allow"), Some("POST"));
    assert_eq!(calls.lock().expect("estop log").len(), 2);
}

#[test]
fn panel_rejects_unknown_paths_and_methods() {
    let (server, _, calls) = panel();
    let addr = server.local_addr();
    assert_eq!(request(addr, "POST", "/", &[], Some("")).expect("post page").status, 405);
    assert_eq!(request(addr, "PUT", "/summary", &[], Some("")).expect("put summary").status, 405);
    assert_eq!(request(addr, "DELETE", "/events", &[], None).expect("delete events").status, 405);
    assert_eq!(request(addr, "GET", "/nope", &[], None).expect("unknown path").status, 404);
    assert_eq!(request(addr, "POST", "/nope", &[], Some("")).expect("unknown path post").status, 404);
    assert_eq!(request(addr, "GET", "/summary/extra", &[], None).expect("nested path").status, 404);
    let method = request(addr, "PUT", "/summary", &[], Some("")).expect("put summary");
    assert_eq!(method.header("allow"), Some("GET"));
    assert_eq!(calls.lock().expect("estop log").len(), 0);
}

#[test]
fn panel_rejects_directory_traversal() {
    let (server, _, _) = panel();
    let addr = server.local_addr();
    for target in [
        "/../Cargo.toml",
        "/..%2fCargo.toml",
        "/%2e%2e/Cargo.toml",
        "/kernel/../../Cargo.toml",
        "/..\\Cargo.toml",
        "/%2e%2e%2f%2e%2e%2fCargo.toml",
    ] {
        let response = request(addr, "GET", target, &[], None).expect("traversal request");
        assert_eq!(response.status, 404, "target {target} must be rejected");
        assert!(!response.body.contains("[package]"), "target {target} leaked a file");
        assert!(!response.body.contains("hyperreactor-kernel"), "target {target} leaked a file");
    }
}

#[test]
fn panel_requires_a_loopback_host_header() {
    let (server, _, _) = panel();
    let addr = server.local_addr();
    let foreign = request(addr, "GET", "/summary", &[("Host", "evil.example")], None).expect("foreign host");
    assert_eq!(foreign.status, 403);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .write_all(b"GET /summary HTTP/1.1\r\nConnection: close\r\n\r\n")
        .expect("write");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read");
    assert!(raw.starts_with("HTTP/1.1 400"), "missing host must be rejected: {raw}");
}

#[test]
fn panel_shutdown_releases_the_port() {
    let (mut server, _, _) = panel();
    let addr = server.local_addr();
    assert_eq!(request(addr, "GET", "/summary", &[], None).expect("before shutdown").status, 200);
    server.shutdown();
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
    server.shutdown();
}

#[test]
fn projection_matches_the_hand_computed_fixture() {
    let summary = projection_of_fixture();

    assert_eq!(summary.seq, 59);
    assert_eq!(summary.at_us, 3_000_000);
    assert_eq!(summary.first_at_us, Some(1_000_000));
    assert_eq!(summary.last_at_us, 3_000_000);
    assert_eq!(summary.wall_us, 2_000_000);
    assert_eq!(summary.dropped, 0);
    assert_eq!(summary.gaps, 0);

    let counts = summary.counts;
    assert_eq!(counts.events, 59);
    assert_eq!(counts.triggers, 2);
    assert_eq!(counts.rounds, 4);
    assert_eq!(counts.effects_queued, 5);
    assert_eq!(counts.effects_dispatched, 5);
    assert_eq!(counts.effects_applied, 3);
    assert_eq!(counts.effects_rejected, 1);
    assert_eq!(counts.effects_uncertain, 1);
    assert_eq!(counts.effects_without_round, 0);
    assert_eq!(counts.actions, 3);
    assert_eq!(counts.config_changes, 1);
    assert_eq!(counts.grants, 1);
    assert_eq!(counts.admission_waits, 1);
    assert_eq!(counts.admission_denied, 1);
    assert_eq!(counts.cancellations, 2);
    assert_eq!(counts.programs_enqueued, 2);
    assert_eq!(counts.programs_started, 1);
    assert_eq!(counts.programs_finished, 0);
    assert_eq!(counts.programs_cancelled, 1);
    assert_eq!(counts.estops, 1);

    let triggers = &summary.triggers;
    assert_eq!(triggers.len(), 2);
    let t1 = &triggers[0];
    assert_eq!(t1.label, "T1");
    assert_eq!(t1.status.as_deref(), Some("exhausted"));
    assert_eq!(t1.config_version, Some(2));
    assert_eq!(t1.source.as_deref(), Some("host"));
    assert_eq!(t1.fires, 3);
    assert_eq!(t1.pre_rolls, 1);
    assert_eq!(t1.rounds, 3);
    assert_eq!(t1.inflight, 0);
    assert_eq!(t1.next_due_us, None);
    assert_eq!(t1.finish_reason.as_deref(), Some("max_fires"));
    assert_eq!(t1.created_at_us, 1_000_000);
    assert_eq!(t1.updated_at_us, 3_000_000);
    let t2 = &triggers[1];
    assert_eq!(t2.label, "T2");
    assert_eq!(t2.status.as_deref(), Some("running"));
    assert_eq!(t2.config_version, Some(1));
    assert_eq!(t2.source.as_deref(), Some("model"));
    assert_eq!(t2.fires, 0);
    assert_eq!(t2.rounds, 1);
    assert_eq!(t2.inflight, 1);
    assert_eq!(t2.next_due_us, Some(2_500_000));

    let rounds = &summary.rounds;
    assert_eq!(rounds.len(), 4);
    assert_eq!(rounds[0].round, 1);
    assert_eq!(rounds[0].trigger.as_deref(), Some("T1"));
    assert_eq!(rounds[0].target.as_deref(), Some("llm"));
    assert_eq!(rounds[0].started_us, Some(1_500_000));
    assert_eq!(rounds[0].assembled_us, Some(1_510_000));
    assert_eq!(rounds[0].first_token_us, Some(1_600_000));
    assert_eq!(rounds[0].first_action_us, Some(1_650_000));
    assert_eq!(rounds[0].committed_us, Some(1_720_000));
    assert_eq!(rounds[0].finished_us, Some(1_730_000));
    assert_eq!(rounds[0].outcome.as_deref(), Some("continued"));
    assert_eq!(rounds[0].branch.as_deref(), Some("B7"));
    assert_eq!(rounds[0].effects, 3);
    assert_eq!(rounds[1].round, 2);
    assert_eq!(rounds[1].trigger.as_deref(), Some("T2"));
    assert_eq!(rounds[1].target.as_deref(), Some("program"));
    assert_eq!(rounds[1].started_us, Some(1_900_000));
    assert_eq!(rounds[1].first_token_us, None);
    assert_eq!(rounds[1].finished_us, None);
    assert_eq!(rounds[2].round, 3);
    assert_eq!(rounds[2].first_token_us, Some(2_150_000));
    assert_eq!(rounds[2].first_action_us, Some(2_200_000));
    assert_eq!(rounds[2].aborted_us, Some(2_250_000));
    assert_eq!(rounds[2].abort_reason.as_deref(), Some("cancelled"));
    assert_eq!(rounds[2].finished_us, None);
    assert_eq!(rounds[2].effects, 2);
    assert_eq!(rounds[3].round, 4);
    assert_eq!(rounds[3].started_us, Some(2_500_000));
    assert_eq!(rounds[3].first_token_us, Some(2_900_000));
    assert_eq!(rounds[3].first_action_us, Some(2_950_000));
    assert_eq!(rounds[3].finished_us, Some(3_000_000));
    assert_eq!(rounds[3].effects, 0);

    let effects = &summary.effects;
    assert_eq!(effects.len(), 5);
    assert_eq!(effects[0].key, "1:1");
    assert_eq!(effects[0].op.as_deref(), Some("click"));
    assert_eq!(effects[0].status, "applied");
    assert_eq!(effects[0].queued_us, Some(1_650_000));
    assert_eq!(effects[0].dispatched_us, Some(1_655_000));
    assert_eq!(effects[0].settled_us, Some(1_660_000));
    assert_eq!(effects[0].trigger.as_deref(), Some("T1"));
    assert_eq!(effects[2].key, "1:3");
    assert_eq!(effects[2].op.as_deref(), Some("press"));
    assert_eq!(effects[2].status, "rejected");
    assert_eq!(effects[2].reason.as_deref(), Some("stale"));
    assert_eq!(effects[4].key, "3:2");
    assert_eq!(effects[4].op.as_deref(), Some("dblclick"));
    assert_eq!(effects[4].status, "uncertain");
    assert_eq!(effects[4].reason.as_deref(), Some("timeout"));

    assert_eq!(summary.grants.len(), 1);
    let grant = &summary.grants[0];
    assert_eq!(grant.at_us, 1_000_300);
    assert_eq!(grant.trigger.as_deref(), Some("T1"));
    assert_eq!(grant.holder.as_deref(), Some("T2"));
    assert_eq!(grant.verb.as_deref(), Some("fire"));
    assert_eq!(grant.level.as_deref(), Some("use"));
    assert_eq!(grant.action.as_deref(), Some("grant"));
    assert_eq!(grant.source.as_deref(), Some("host"));
    assert!(!grant.cascaded);

    assert_eq!(summary.config_changes.len(), 1);
    let change = &summary.config_changes[0];
    assert_eq!(change.at_us, 1_000_100);
    assert_eq!(change.trigger.as_deref(), Some("T1"));
    assert_eq!(change.version, Some(2));
    assert_eq!(change.actor.as_deref(), Some("model"));
    assert_eq!(change.changes.len(), 1);
    assert_eq!(change.changes[0].path, "source.period_ms");
    assert_eq!(change.changes[0].before, json!(1000));
    assert_eq!(change.changes[0].after, json!(500));

    let admission = &summary.admission;
    assert_eq!(admission.waits, 1);
    assert_eq!(admission.denied, 1);
    assert_eq!(admission.total_wait_us, 40_000);
    assert_eq!(admission.max_wait_us, 40_000);
    assert_eq!(admission.last_reason.as_deref(), Some("budget"));
    assert_eq!(admission.recent.len(), 2);
    assert_eq!(admission.recent[0].kind, "wait");
    assert_eq!(admission.recent[0].reason.as_deref(), Some("rpm"));
    assert_eq!(admission.recent[0].waited_us, Some(40_000));
    assert_eq!(admission.recent[1].kind, "denied");
    assert_eq!(admission.recent[1].reason.as_deref(), Some("budget"));

    let frames = &summary.frames;
    assert_eq!(frames.captured, 8);
    assert_eq!(frames.dropped, 1);
    assert_eq!(frames.selected, 2);
    assert_eq!(frames.missing, 2);
    assert_eq!(frames.actual_fps, 15.0);
    assert_eq!(frames.last_drop_reason.as_deref(), Some("budget"));
    assert_eq!(frames.feeds.len(), 2);
    assert_eq!(frames.feeds[0].feed, "cursor");
    assert_eq!(frames.feeds[0].captured, 3);
    assert_eq!(frames.feeds[0].first_us, Some(1_150_000));
    assert_eq!(frames.feeds[0].last_us, Some(1_550_000));
    assert_eq!(frames.feeds[0].actual_fps, 5.0);
    assert_eq!(frames.feeds[0].drop_reason, None);
    assert_eq!(frames.feeds[1].feed, "screen");
    assert_eq!(frames.feeds[1].captured, 5);
    assert_eq!(frames.feeds[1].dropped, 1);
    assert_eq!(frames.feeds[1].selected, 2);
    assert_eq!(frames.feeds[1].missing, 2);
    assert_eq!(frames.feeds[1].actual_fps, 10.0);
    assert_eq!(frames.feeds[1].drop_reason.as_deref(), Some("budget"));

    let programs = &summary.programs;
    assert_eq!(programs.queue_depth, 0);
    assert_eq!(programs.running, 1);
    assert_eq!(programs.active.len(), 1);
    assert_eq!(programs.active[0].key, "P17::predict#a");
    assert_eq!(programs.active[0].state, "running");
    assert_eq!(programs.active[0].enqueued_us, Some(1_800_000));
    assert_eq!(programs.active[0].started_us, Some(1_810_000));
    assert_eq!(programs.recent.len(), 1);
    assert_eq!(programs.recent[0].key, "P17::predict#b");
    assert_eq!(programs.recent[0].state, "cancelled");
    assert_eq!(programs.recent[0].reason.as_deref(), Some("revoked"));

    assert_eq!(summary.cancellations.len(), 2);
    assert_eq!(summary.cancellations[0].scope, "program");
    assert_eq!(summary.cancellations[0].id, "P17::predict#b");
    assert_eq!(summary.cancellations[0].reason.as_deref(), Some("revoked"));
    assert_eq!(summary.cancellations[1].scope, "round");
    assert_eq!(summary.cancellations[1].id, "3");
    assert_eq!(summary.cancellations[1].reason.as_deref(), Some("cancelled"));

    assert_eq!(summary.estop.count, 1);
    assert_eq!(summary.estop.last_at_us, Some(3_000_000));
    assert_eq!(summary.estop.last_reason.as_deref(), Some("panel"));
    assert_eq!(summary.estop.last_source.as_deref(), Some("panel"));
}

#[test]
fn metrics_match_the_hand_computed_fixture() {
    let summary = projection_of_fixture();
    let metrics = &summary.metrics;

    assert_eq!(metrics.actions, 3);
    assert_eq!(metrics.rounds, 4);
    assert_eq!(metrics.wall_us, 2_000_000);
    assert_eq!(metrics.action_rate_per_s, 1.5);
    assert_eq!(metrics.decision_rate_per_s, 2.0);

    let first_token = &metrics.latency_us.first_token;
    assert_eq!(first_token.count, 3);
    assert_eq!(first_token.min, Some(100_000));
    assert_eq!(first_token.p50, Some(150_000));
    assert_eq!(first_token.p90, Some(400_000));
    assert_eq!(first_token.p99, Some(400_000));
    assert_eq!(first_token.max, Some(400_000));

    let first_action = &metrics.latency_us.first_action;
    assert_eq!(first_action.count, 3);
    assert_eq!(first_action.min, Some(150_000));
    assert_eq!(first_action.p50, Some(200_000));
    assert_eq!(first_action.p90, Some(450_000));
    assert_eq!(first_action.p99, Some(450_000));
    assert_eq!(first_action.max, Some(450_000));

    let device_commit = &metrics.latency_us.device_commit;
    assert_eq!(device_commit.count, 3);
    assert_eq!(device_commit.min, Some(5_000));
    assert_eq!(device_commit.p50, Some(10_000));
    assert_eq!(device_commit.p90, Some(15_000));
    assert_eq!(device_commit.p99, Some(15_000));
    assert_eq!(device_commit.max, Some(15_000));

    // An empty projection has no samples and no rates.
    let empty = Projection::new().summary();
    assert_eq!(empty.metrics.wall_us, 0);
    assert_eq!(empty.metrics.action_rate_per_s, 0.0);
    assert_eq!(empty.metrics.decision_rate_per_s, 0.0);
    assert_eq!(empty.metrics.latency_us.first_token.count, 0);
    assert_eq!(empty.metrics.latency_us.first_token.p50, None);
}

#[test]
fn projection_records_gaps_and_keeps_counters() {
    let bus = EventBus::new(4);
    for event in fixture() {
        bus.emit_event(event);
    }
    // The ring kept only the last four events; the projection sees a gap.
    let mut projection = Projection::new();
    let mut subscription = bus.subscribe();
    let batch = subscription.poll();
    assert_eq!(batch.len(), 4);
    projection.apply_all(batch.iter());
    projection.note_gap(subscription.lagged());
    let summary = projection.summary();
    assert_eq!(summary.seq, 59);
    assert_eq!(summary.gaps, 55);
    assert_eq!(summary.counts.events, 4);
    assert_eq!(summary.counts.estops, 1);
    assert_eq!(summary.metrics.rounds, 0);
}

#[test]
fn unknown_kinds_do_not_break_the_projection() {
    let mut projection = Projection::new();
    let bus = EventBus::new(8);
    bus.emit(1, EventKind::Other("vendor.sparkle".to_string()), None, None, json!({"a": 1}));
    bus.emit(2, EventKind::Estop, None, None, json!({"reason": "adapter", "source": "adapter"}));
    projection.apply_all(bus.snapshot(0).iter());
    let summary = projection.summary();
    assert_eq!(summary.counts.events, 2);
    assert_eq!(summary.estop.count, 1);
    assert_eq!(summary.estop.last_source.as_deref(), Some("adapter"));
    assert!(summary.triggers.is_empty());
}

#[test]
fn projection_bounds_keep_the_newest_entries() {
    let bus = EventBus::new(512);
    for round in 1..=10u64 {
        bus.emit(round * 1000, EventKind::RoundStarted, None, Some(round), json!({"target": "llm"}));
        bus.emit(round * 1000 + 1, EventKind::RoundFinished, None, Some(round), json!({"outcome": "continued"}));
    }
    let mut projection = Projection::with_config(ProjectionConfig {
        max_rounds: 3,
        ..ProjectionConfig::default()
    });
    projection.apply_all(bus.snapshot(0).iter());
    let summary = projection.summary();
    assert_eq!(summary.rounds.len(), 3);
    assert_eq!(summary.rounds.iter().map(|r| r.round).collect::<Vec<_>>(), vec![8, 9, 10]);
    assert_eq!(summary.counts.rounds, 10);
    assert_eq!(summary.metrics.rounds, 10);
}

#[test]
fn projection_bounds_trigger_generations() {
    let mut projection = Projection::new();
    let mut seq = 0u64;
    let mut apply = |projection: &mut Projection,
                     kind: &str,
                     generation: u64,
                     round: Option<u64>,
                     data: Value| {
        seq += 1;
        let event: ObsEvent = serde_json::from_value(json!({
            "seq": seq,
            "at_us": seq * 10,
            "kind": kind,
            "trigger": {"kernel": 1, "slot": 0, "generation": generation},
            "round": round,
            "data": data,
        }))
        .expect("trigger event");
        projection.apply(&event);
    };
    // Generation 1 stays referenced by an open round, so it must survive
    // even after far more generations than the retained view bound arrive.
    apply(
        &mut projection,
        "trigger.created",
        1,
        None,
        json!({"config_version": 1}),
    );
    apply(
        &mut projection,
        "round.started",
        1,
        Some(1),
        json!({"target": "llm"}),
    );
    let generations = 1_000u64;
    for generation in 2..=generations {
        apply(
            &mut projection,
            "trigger.created",
            generation,
            None,
            json!({"config_version": 1}),
        );
        apply(
            &mut projection,
            "trigger.finished",
            generation,
            None,
            json!({"status": "finished", "reason": "done"}),
        );
    }
    apply(
        &mut projection,
        "trigger.finished",
        1,
        None,
        json!({"status": "finished", "reason": "done"}),
    );
    let summary = projection.summary();
    // One slot keeps its newest generation in addition to the bounded
    // history of superseded generations (the open-round generation counts
    // inside that history and is never evicted).
    let history_limit = 256usize;
    let limit = history_limit + 1;
    assert!(
        summary.triggers.len() <= limit,
        "trigger generations must stay bounded, kept {}",
        summary.triggers.len()
    );
    assert_eq!(
        summary.triggers.len(),
        limit,
        "a single slot keeps its newest generation plus the full history bound"
    );
    assert_eq!(
        summary.counts.triggers,
        summary.triggers.len() as u64,
        "counts.triggers reports retained trigger views"
    );
    let protected = summary
        .triggers
        .iter()
        .find(|view| view.generation == 1)
        .expect("the generation referenced by the open round is retained");
    assert_eq!(
        protected.inflight, 1,
        "the open round keeps its generation counted"
    );
    assert_eq!(
        protected.status.as_deref(),
        Some("finished"),
        "events for a protected older generation still update its view"
    );
    let newest = summary
        .triggers
        .iter()
        .find(|view| view.generation == generations)
        .expect("the newest generation is always retained");
    assert_eq!(newest.slot, 0);
    assert!(
        summary
            .triggers
            .iter()
            .all(|view| view.generation == 1 || view.generation >= 100),
        "old finished generations were evicted"
    );
    // Late `trigger.finished` events for already-evicted generations reinsert
    // those old views; they must not push out the newest generation or the
    // generation still referenced by the open round.
    for generation in 2..=300 {
        apply(
            &mut projection,
            "trigger.finished",
            generation,
            None,
            json!({"status": "finished", "reason": "late"}),
        );
    }
    let summary = projection.summary();
    assert_eq!(
        summary.triggers.len(),
        limit,
        "late old-generation events stay within the newest-plus-history bound"
    );
    assert_eq!(summary.counts.triggers, summary.triggers.len() as u64);
    assert!(
        summary
            .triggers
            .iter()
            .any(|view| view.generation == generations),
        "late old-generation events keep the newest generation retained"
    );
    let protected = summary
        .triggers
        .iter()
        .find(|view| view.generation == 1)
        .expect("the open-round generation survives old-generation churn");
    assert_eq!(protected.inflight, 1);
}

#[test]
fn projection_keeps_newest_generation_for_every_legal_slot() {
    let mut projection = Projection::new();
    let mut seq = 0u64;
    let mut apply = |projection: &mut Projection, slot: u64, kind: &str, data: Value| {
        seq += 1;
        let event: ObsEvent = serde_json::from_value(json!({
            "seq": seq,
            "at_us": seq * 10,
            "kind": kind,
            "trigger": {"kernel": 1, "slot": slot, "generation": 1},
            "round": null,
            "data": data,
        }))
        .expect("trigger event");
        projection.apply(&event);
    };
    let slots = 300u64;
    for slot in 0..slots {
        apply(
            &mut projection,
            slot,
            "trigger.created",
            json!({"config_version": 1}),
        );
    }
    let summary = projection.summary();
    assert_eq!(
        summary.triggers.len() as u64,
        slots,
        "every created slot keeps a view"
    );
    assert_eq!(summary.counts.triggers, slots);
    for slot in 0..slots {
        assert!(
            summary.triggers.iter().any(|view| view.kernel == 1
                && view.slot == slot
                && view.generation == 1
                && view.status.as_deref() == Some("running")),
            "slot {slot} must keep its newest-generation view"
        );
    }
    // Events for a slot beyond the old 256-view cap still update its view.
    apply(
        &mut projection,
        299,
        "trigger.fired",
        json!({"next_due_us": 100}),
    );
    apply(
        &mut projection,
        299,
        "trigger.state_changed",
        json!({"to": "paused", "error": "review"}),
    );
    apply(
        &mut projection,
        299,
        "trigger.finished",
        json!({"reason": "done"}),
    );
    let summary = projection.summary();
    let last = summary
        .triggers
        .iter()
        .find(|view| view.slot == 299)
        .expect("the newest generation of slot 299 is retained");
    assert_eq!(last.fires, 1);
    assert_eq!(last.last_error.as_deref(), Some("review"));
    assert_eq!(last.status.as_deref(), Some("finished"));
    assert_eq!(last.finish_reason.as_deref(), Some("done"));
    assert_eq!(summary.counts.triggers, summary.triggers.len() as u64);
}

#[test]
fn projection_keeps_newest_generation_for_each_kernel_slot() {
    let mut projection = Projection::new();
    let mut seq = 0u64;
    let mut apply =
        |projection: &mut Projection, kernel: u64, slot: u64, generation: u64, kind: &str| {
            seq += 1;
            let event: ObsEvent = serde_json::from_value(json!({
                "seq": seq,
                "at_us": seq * 10,
                "kind": kind,
                "trigger": {"kernel": kernel, "slot": slot, "generation": generation},
                "round": null,
                "data": {"config_version": 1},
            }))
            .expect("trigger event");
            projection.apply(&event);
        };
    for kernel in [1u64, 2] {
        for slot in 0..300u64 {
            apply(&mut projection, kernel, slot, 1, "trigger.created");
        }
    }
    let summary = projection.summary();
    assert_eq!(summary.triggers.len(), 600);
    for kernel in [1u64, 2] {
        for slot in 0..300u64 {
            assert!(
                summary
                    .triggers
                    .iter()
                    .any(|view| view.kernel == kernel && view.slot == slot && view.generation == 1),
                "kernel {kernel} slot {slot} must keep its newest-generation view"
            );
        }
    }
    let generations = 300u64;
    for generation in 2..=generations {
        apply(&mut projection, 2, 0, generation, "trigger.created");
    }
    let summary = projection.summary();
    assert_eq!(summary.triggers.len(), 600 + 256);
    assert_eq!(summary.counts.triggers, summary.triggers.len() as u64);
    assert!(
        summary
            .triggers
            .iter()
            .any(|view| view.kernel == 2 && view.slot == 0 && view.generation == generations),
        "the churned slot keeps its newest generation"
    );
    assert!(
        !summary
            .triggers
            .iter()
            .any(|view| view.kernel == 2 && view.slot == 0 && view.generation == 1),
        "old generations are evicted across kernels by the shared history bound"
    );
}

#[test]
fn projection_bounds_old_generations_without_evicting_any_slot_newest() {
    let mut projection = Projection::new();
    let mut seq = 0u64;
    let mut apply = |projection: &mut Projection,
                     slot: u64,
                     generation: u64,
                     kind: &str,
                     round: Option<u64>,
                     data: Value| {
        seq += 1;
        let event: ObsEvent = serde_json::from_value(json!({
            "seq": seq,
            "at_us": seq * 10,
            "kind": kind,
            "trigger": {"kernel": 1, "slot": slot, "generation": generation},
            "round": round,
            "data": data,
        }))
        .expect("trigger event");
        projection.apply(&event);
    };
    // Slot 0 generation 1 is kept alive by an open round while all 1024 legal
    // slots exist and slot 0 churns through many newer generations.
    apply(
        &mut projection,
        0,
        1,
        "trigger.created",
        None,
        json!({"config_version": 1}),
    );
    apply(
        &mut projection,
        0,
        1,
        "round.started",
        Some(1),
        json!({"target": "llm"}),
    );
    for slot in 0..1024u64 {
        if slot != 0 {
            apply(
                &mut projection,
                slot,
                1,
                "trigger.created",
                None,
                json!({"config_version": 1}),
            );
        }
    }
    let generations = 1_000u64;
    for generation in 2..=generations {
        apply(
            &mut projection,
            0,
            generation,
            "trigger.created",
            None,
            json!({"config_version": 1}),
        );
    }
    let summary = projection.summary();
    let newest_views = 1024usize;
    let history_views = 256usize;
    assert_eq!(summary.counts.triggers, summary.triggers.len() as u64);
    assert_eq!(
        summary.triggers.len(),
        newest_views + history_views,
        "all 1024 newest views plus the bounded old-generation history are retained"
    );
    for slot in 0..1024u64 {
        let expected_generation = if slot == 0 { generations } else { 1 };
        assert!(
            summary.triggers.iter().any(|view| view.kernel == 1
                && view.slot == slot
                && view.generation == expected_generation),
            "slot {slot} must keep its newest generation {expected_generation}"
        );
    }
    let protected = summary
        .triggers
        .iter()
        .find(|view| view.slot == 0 && view.generation == 1)
        .expect("the open-round generation survives the history bound");
    assert_eq!(protected.inflight, 1);
    assert_eq!(
        summary
            .triggers
            .iter()
            .filter(|view| view.slot == 0)
            .count(),
        history_views + 1,
        "slot 0 keeps its newest generation plus the old-generation history"
    );
    assert!(
        !summary
            .triggers
            .iter()
            .any(|view| view.slot == 0 && view.generation == 2),
        "old slot-0 generations are still evicted by the history bound"
    );
}

#[test]
fn jsonl_never_truncates_when_a_rotation_cannot_rename() {
    let dir = temp_dir("rename-blocked");
    let path = dir.join("events.jsonl");
    let blocked = dir.join("events.jsonl.1");
    let sink = JsonlSink::open(
        &path,
        JsonlSinkConfig {
            max_file_bytes: 400,
            max_backups: 64,
            queue_capacity: 64,
            flush_every: 2,
        },
    )
    .expect("open sink");
    // A directory where the first backup belongs cannot be replaced by a
    // rename, exactly like a backup file another process holds open.
    std::fs::create_dir(&blocked).expect("block the backup slot");
    let (_, events) = fixture_on_bus();
    let (first, rest) = events.split_at(30);
    for event in first {
        sink.write(event);
    }
    sink.flush();
    let during = std::fs::read_to_string(&path).expect("read during block");
    let seqs: Vec<u64> = during
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json")["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, (1..=30).collect::<Vec<u64>>(), "no line may be lost");
    let blocked_stats = sink.stats();
    assert_eq!(blocked_stats.rotations, 0);
    assert!(blocked_stats.rotation_failures >= 1);
    assert!(blocked_stats.errors >= 1);
    assert!(blocked.is_dir(), "the blocked slot is untouched");

    // Clearing the obstacle lets the next event retry and rotate.
    std::fs::remove_dir(&blocked).expect("clear the backup slot");
    for event in rest {
        sink.write(event);
    }
    sink.close();

    let stats = sink.stats();
    assert!(stats.rotations >= 1, "retry after the obstacle is gone");
    assert_eq!(stats.written, events.len() as u64);
    // Every backup is kept in this test, so the whole history is still there.
    let mut files: Vec<std::path::PathBuf> = (1..=64)
        .map(|index| dir.join(format!("events.jsonl.{index}")))
        .filter(|file| file.exists())
        .collect();
    files.reverse();
    files.push(path.clone());
    let mut seen: Vec<u64> = Vec::new();
    for file in files {
        let raw = std::fs::read_to_string(&file).expect("read rotated file");
        for line in raw.lines() {
            seen.push(serde_json::from_str::<Value>(line).expect("json")["seq"].as_u64().expect("seq"));
        }
    }
    assert_eq!(seen, (1..=events.len() as u64).collect::<Vec<u64>>());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn jsonl_keeps_every_line_when_a_backup_file_is_locked() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = temp_dir("rename-locked");
    let path = dir.join("events.jsonl");
    let locked = dir.join("events.jsonl.1");
    std::fs::write(&locked, b"previous run\n").expect("seed the backup");
    let hold = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&locked)
        .expect("lock the backup");
    let sink = JsonlSink::open(
        &path,
        JsonlSinkConfig {
            max_file_bytes: 400,
            max_backups: 1,
            queue_capacity: 64,
            flush_every: 2,
        },
    )
    .expect("open sink");
    let (_, events) = fixture_on_bus();
    for event in &events {
        sink.write(event);
    }
    sink.close();
    drop(hold);

    let stats = sink.stats();
    assert_eq!(stats.rotations, 0);
    assert!(stats.rotation_failures >= 1);
    let raw = std::fs::read_to_string(&path).expect("read current file");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json")["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<u64>>());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn jsonl_sink_recovers_after_transient_open_failure() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = temp_dir("transient-open");
    let path = dir.join("events.jsonl");
    let backup = dir.join("events.jsonl.1");
    std::fs::write(&backup, b"previous run\n").expect("seed the backup");
    let hold = std::fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&backup)
        .expect("lock the backup");
    let sink = JsonlSink::open(
        &path,
        JsonlSinkConfig {
            max_file_bytes: 300,
            max_backups: 1,
            queue_capacity: 16,
            flush_every: 1,
        },
    )
    .expect("open sink");
    let event = |seq: u64| ObsEvent {
        seq,
        at_us: seq * 10,
        kind: EventKind::FrameCaptured,
        trigger: None,
        round: None,
        data: json!({"feed": "screen"}),
    };
    let large = |seq: u64| ObsEvent {
        data: json!({"feed": "screen", "pad": "x".repeat(400)}),
        ..event(seq)
    };

    sink.write(&event(1));
    sink.flush();
    let original = std::fs::read_to_string(&path).expect("read original lines");
    assert_eq!(original.lines().count(), 1);

    // The locked backup makes the rotation's rename fail; the read-only
    // current file then makes reopening it for append fail as well.
    let original_permissions = std::fs::metadata(&path).expect("metadata").permissions();
    let mut permissions = original_permissions.clone();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).expect("mark current file read-only");
    sink.write(&large(2));
    sink.write(&large(3));
    sink.flush();
    let blocked = sink.stats();
    assert!(
        blocked.errors >= 2,
        "each failed attempt to reopen the current file is counted: {blocked:?}"
    );

    std::fs::set_permissions(&path, original_permissions)
        .expect("restore the original permissions");
    drop(hold);
    let before = sink.stats();
    assert!(sink.write(&event(4)), "the recovered event is accepted");
    sink.flush();
    let after = sink.stats();
    assert_eq!(
        after.written,
        before.written + 1,
        "the recovered write lands"
    );
    assert_eq!(
        after.dropped, before.dropped,
        "the recovered event is not dropped"
    );
    let raw = std::fs::read_to_string(&path).expect("read recovered file");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).expect("json")["seq"]
                .as_u64()
                .expect("seq")
        })
        .collect();
    assert_eq!(
        seqs,
        vec![1, 4],
        "earlier lines survive and the recovered line appends"
    );
    sink.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sink_pump_writes_everything_emitted_before_stop() {
    let dir = temp_dir("pump-stop");
    let path = dir.join("events.jsonl");
    let bus = EventBus::new(512);
    let sink = Arc::new(JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open sink"));
    let mut pump = SinkPump::start(&bus, sink.clone());
    for at_us in 1..=200 {
        bus.emit(at_us, EventKind::RoundStarted, None, Some(at_us), Value::Null);
    }
    pump.stop();
    sink.close();
    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json")["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, (1..=200).collect::<Vec<u64>>());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sink_pump_writes_every_event_across_idle_periods() {
    let dir = temp_dir("pump-idle");
    let path = dir.join("events.jsonl");
    let bus = EventBus::new(512);
    let sink = Arc::new(JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open sink"));
    let mut pump = SinkPump::start(&bus, sink.clone());
    // Each burst is followed by an idle period longer than the pump's poll
    // interval, so the pump wakes on `next_timeout` and must still write what
    // it just consumed.
    let total = 14u64;
    for round in 0..total {
        bus.emit(
            round + 1,
            EventKind::RoundStarted,
            None,
            Some(round + 1),
            json!({"target": "llm"}),
        );
        std::thread::sleep(Duration::from_millis(120));
    }
    pump.stop();
    sink.close();
    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json")["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, (1..=total).collect::<Vec<u64>>(), "every event must land");
    assert!(seqs.windows(2).all(|pair| pair[1] == pair[0] + 1));
    let stats = sink.stats();
    assert_eq!(stats.written, total);
    assert_eq!(stats.dropped, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sink_pump_writes_a_burst_that_arrives_while_it_waits() {
    let dir = temp_dir("pump-wait");
    let path = dir.join("events.jsonl");
    let bus = EventBus::new(512);
    let sink = Arc::new(JsonlSink::open(&path, JsonlSinkConfig::default()).expect("open sink"));
    let mut pump = SinkPump::start(&bus, sink.clone());
    // The pump is already parked in `next_timeout` when the first event
    // arrives; the earlier code dropped exactly that event.
    std::thread::sleep(Duration::from_millis(200));
    for at_us in 1..=5 {
        bus.emit(at_us, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    }
    std::thread::sleep(Duration::from_millis(300));
    pump.stop();
    sink.close();
    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("json")["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(seqs, vec![1, 2, 3, 4, 5]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sink_pump_stop_drains_retained_events_even_when_queue_full() {
    let dir = temp_dir("pump-stop-full");
    let path = dir.join("events.jsonl");
    let bus = EventBus::new(512);
    let queue_capacity = 16usize;
    // A long backup chain makes the first rotation slow enough to hold the
    // writer while the queue fills and `stop` runs.
    let sink = Arc::new(
        JsonlSink::open(
            &path,
            JsonlSinkConfig {
                max_file_bytes: 6000,
                max_backups: 100_000,
                queue_capacity,
                flush_every: 1,
            },
        )
        .expect("open sink"),
    );
    let fixed = |seq: u64| ObsEvent {
        seq,
        at_us: seq,
        kind: EventKind::FrameCaptured,
        trigger: None,
        round: None,
        data: json!({"feed": "screen"}),
    };
    let big = ObsEvent {
        data: json!({"feed": "screen", "pad": "x".repeat(10_000)}),
        ..fixed(900_001)
    };
    sink.write(&big);
    sink.flush();
    let mut pump = SinkPump::start(&bus, sink.clone());
    pump.stop();
    // The next event crosses `max_file_bytes` and starts the slow rotation.
    assert!(sink.write(&fixed(900_002)));
    for index in 0..queue_capacity - 1 {
        assert!(sink.write(&fixed(900_100 + index as u64)));
    }
    let total = 24u64;
    for at_us in 1..=total {
        bus.emit(
            at_us,
            EventKind::FrameCaptured,
            None,
            None,
            json!({"feed": "screen"}),
        );
    }
    // This stop has no pump thread left; it only drains the retained cursor
    // while the sink queue is full behind the blocked writer.
    pump.stop();
    sink.close();
    let stats = sink.stats();
    assert_eq!(
        stats.dropped, 0,
        "the stopping drain must wait for queue space instead of dropping"
    );
    assert_eq!(stats.written, 1 + 1 + (queue_capacity as u64 - 1) + total);
    let raw = std::fs::read_to_string(&path).expect("read jsonl");
    let seqs: Vec<u64> = raw
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).expect("json")["seq"]
                .as_u64()
                .expect("seq")
        })
        .collect();
    assert_eq!(
        seqs[seqs.len() - total as usize..],
        (1..=total).collect::<Vec<u64>>(),
        "every event retained before stop must land"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_program_entries_of_one_function_stay_separate() {
    let (t1, _) = handles();
    let bus = EventBus::new(64);
    let enqueue = |at_us: u64| {
        bus.emit(
            at_us,
            EventKind::ProgramEnqueued,
            Some(t1),
            Some(7),
            json!({"program": "P17", "function": "predict"}),
        )
    };
    enqueue(10);
    enqueue(11);
    bus.emit(
        12,
        EventKind::ProgramStarted,
        Some(t1),
        Some(7),
        json!({"program": "P17", "function": "predict"}),
    );
    let mut projection = Projection::new();
    projection.apply_all(bus.snapshot(0).iter());
    let summary = projection.summary();
    let programs = &summary.programs;
    assert_eq!(programs.active.len(), 2, "two queue items, not one");
    assert_eq!(programs.queue_depth, 1);
    assert_eq!(programs.running, 1);
    assert!(programs.active.iter().all(|view| view.key == "P17::predict@7"));
    let running = programs
        .active
        .iter()
        .find(|view| view.state == "running")
        .expect("one running entry");
    assert_eq!(running.enqueued_us, Some(10));
    assert_eq!(running.started_us, Some(12));
    let waiting = programs
        .active
        .iter()
        .find(|view| view.state == "enqueued")
        .expect("one waiting entry");
    assert_eq!(waiting.enqueued_us, Some(11));

    bus.emit(
        13,
        EventKind::ProgramFinished,
        Some(t1),
        Some(7),
        json!({"program": "P17", "function": "predict", "status": "ok"}),
    );
    projection.apply_all(bus.snapshot(3).iter());
    let after = projection.summary();
    assert_eq!(after.programs.active.len(), 1);
    assert_eq!(after.programs.active[0].state, "enqueued");
    assert_eq!(after.programs.recent.len(), 1);
    assert_eq!(after.programs.recent[0].status.as_deref(), Some("ok"));
    assert_eq!(after.programs.recent[0].started_us, Some(12));
}

#[test]
fn effects_without_a_round_are_counted_and_never_merged() {
    let (t1, _) = handles();
    let bus = EventBus::new(16);
    for at_us in 1..=2 {
        bus.emit(
            at_us,
            EventKind::EffectQueued,
            Some(t1),
            None,
            json!({"effect_id": 1, "op": "click"}),
        );
    }
    let mut projection = Projection::new();
    projection.apply_all(bus.snapshot(0).iter());
    let summary = projection.summary();
    assert_eq!(summary.counts.effects_without_round, 2);
    assert_eq!(summary.effects.len(), 2);
    assert_eq!(summary.effects[0].key, "anon:1");
    assert_eq!(summary.effects[1].key, "anon:2");
    assert_eq!(summary.effects[0].round, None);
}

#[test]
fn panel_rejects_an_oversized_request_line() {
    let (server, _, _) = panel();
    let addr = server.local_addr();
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let target = "/".to_string() + &"a".repeat(9 * 1024);
    let _ = stream.write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n", addr.port()).as_bytes());
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    assert!(raw.starts_with("HTTP/1.1 414"), "expected 414, got {raw}");
}

#[test]
fn panel_answers_early_rejections_instead_of_resetting() {
    let (server, _, calls) = panel();
    let addr = server.local_addr();
    // A body over the limit is refused; the client must still read the
    // response instead of seeing a reset.
    let big = "x".repeat(70 * 1024);
    let refused = request(
        addr,
        "POST",
        "/estop",
        &[("X-HRt-Estop", "1")],
        Some(&big),
    )
    .expect("oversized body still answers");
    assert_eq!(refused.status, 413);
    assert_eq!(calls.lock().expect("estop log").len(), 0);

    let long = "/".to_string() + &"b".repeat(9 * 1024);
    let too_long = request(addr, "GET", &long, &[], None).expect("long target still answers");
    assert_eq!(too_long.status, 414);

    let foreign = request(addr, "GET", "/summary", &[("Host", "evil.example")], None)
        .expect("foreign host still answers");
    assert_eq!(foreign.status, 403);
}

/// The early 413 is written before the oversize body has been consumed. A
/// client that is slow to read its answer (or slow to finish sending the body)
/// must still receive 413 rather than a Windows loopback reset while the
/// server drains bounded input before closing.
#[test]
fn panel_early_rejection_survives_slow_clients_without_resetting() {
    for slow_sender in [false, true] {
        let (server, _, calls) = panel();
        let addr = server.local_addr();
        let body = "x".repeat(70 * 1024);
        let mut client = TcpStream::connect(addr).expect("connect slow client");
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "POST /estop HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-HRt-Estop: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            addr.port(),
            body.len()
        );
        client.write_all(head.as_bytes()).expect("write headers");
        if slow_sender {
            // Exceed the old 200ms trailing-drain budget between chunks; the
            // repaired bounded drain (1s) still accepts the remaining body.
            let split = 32 * 1024;
            client.write_all(&body.as_bytes()[..split]).expect("write first body chunk");
            client.flush().expect("flush first chunk");
            std::thread::sleep(Duration::from_millis(300));
            let second = client.write_all(&body.as_bytes()[split..]);
            let _ = client.flush();
            let mut raw = String::new();
            let read = client.read_to_string(&mut raw);
            if let Err(error) = second {
                panic!("slow sender lost the connection before sending the body: {error}");
            }
            read.expect("slow sender still receives the early rejection");
            assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
        } else {
            // Send all 70KiB immediately, then delay reading longer than the
            // old drain timeout; the old 64KiB cap left bytes unread and reset
            // the socket before this read. The fixed drain waits for the client
            // to read its 413 and close, without unbounded waiting.
            client.write_all(body.as_bytes()).expect("write body");
            client.flush().expect("flush body");
            std::thread::sleep(Duration::from_millis(300));
            let mut raw = String::new();
            client
                .read_to_string(&mut raw)
                .expect("slow reader still receives the early rejection");
            assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
        }
        assert!(calls.lock().expect("estop log").is_empty(), "a rejected body never invokes estop");
    }
}

/// A client that sends a small body chunk every 100ms keeps each individual
/// read below any per-read timeout. The drain budget must nevertheless be a
/// single absolute wall-clock deadline: the connection must be closed by the
/// 400ms connection deadline even when the configured drain timeout is 1s.
#[test]
fn panel_early_rejection_trickle_cannot_extend_the_absolute_drain_deadline() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| sink.lock().expect("estop log").push(request));
    let server = PanelServer::bind_with(
        EventBus::new(64),
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 4,
            max_control_connections: 1,
            connection_deadline: Duration::from_millis(400),
            drain_timeout: Duration::from_millis(1_000),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();
    let mut client = TcpStream::connect(addr).expect("connect trickle client");
    client.set_write_timeout(Some(Duration::from_millis(250))).unwrap();
    client
        .write_all(
            format!(
                "POST /estop HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-HRt-Estop: 1\r\nContent-Length: {}\r\n\r\n",
                addr.port(),
                64 * 4096
            )
            .as_bytes(),
        )
        .expect("write headers");
    let chunk = [b'x'; 4096];
    let started = Instant::now();
    let mut chunks = 0;
    while chunks < 64 && started.elapsed() < Duration::from_millis(900) {
        std::thread::sleep(Duration::from_millis(100));
        if client.write_all(&chunk).is_err() {
            break;
        }
        chunks += 1;
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(900),
        "trickled early rejection held the draining worker beyond its absolute deadline: wrote {chunks} chunks in {elapsed:?}"
    );
    assert!(chunks < 10, "a closed/reset socket stops trickling early, wrote {chunks} chunks");
    assert!(calls.lock().expect("estop log").is_empty(), "the rejected trickle never invokes estop");
}

/// A pool-refused ordinary connection is answered on the accept loop. A
/// trickle body must not reset its bounded 200ms absolute drain budget and
/// delay a following emergency stop.
#[test]
fn panel_refusal_trickle_cannot_hold_the_accept_loop_or_delay_estop() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| sink.lock().expect("estop log").push(request));
    let server = PanelServer::bind_with(
        EventBus::new(64),
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 1,
            max_control_connections: 1,
            connection_deadline: Duration::from_secs(5),
            drain_timeout: Duration::from_millis(1_000),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();
    // Hold the only ordinary slot open with an incomplete body.
    let mut idle = TcpStream::connect(addr).expect("open idle ordinary connection");
    idle.write_all(
        format!(
            "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 100\r\n\r\n",
            addr.port()
        )
        .as_bytes(),
    )
    .expect("write idle headers");
    std::thread::sleep(Duration::from_millis(50));
    let trickle = std::thread::spawn(move || {
        let mut client = TcpStream::connect(addr).expect("connect refused trickler");
        client.set_write_timeout(Some(Duration::from_millis(250))).unwrap();
        client
            .write_all(
                format!(
                    "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\n\r\n",
                    addr.port(),
                    64 * 4096
                )
                .as_bytes(),
            )
            .expect("write trickle headers");
        let chunk = [b'y'; 4096];
        let started = Instant::now();
        let mut chunks = 0;
        while chunks < 64 && started.elapsed() < Duration::from_millis(900) {
            std::thread::sleep(Duration::from_millis(100));
            if client.write_all(&chunk).is_err() {
                break;
            }
            chunks += 1;
        }
    });
    std::thread::sleep(Duration::from_millis(120));
    let started = Instant::now();
    let stop = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
        .expect("a refused trickler must not starve the following emergency stop");
    let elapsed = started.elapsed();
    assert_eq!(stop.status, 200);
    assert!(
        elapsed < Duration::from_millis(900),
        "refused-connection drain held the accept loop too long before estop: {elapsed:?}"
    );
    trickle.join().expect("join trickle client");
    assert_eq!(calls.lock().expect("estop log").len(), 1, "the genuine stop ran");
}

#[test]
fn panel_silent_connections_cannot_delay_estop_on_full_ordinary_pool() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| {
        sink.lock().expect("estop log").push(request);
    });
    let server = PanelServer::bind_with(
        EventBus::new(64),
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 1,
            max_control_connections: 1,
            connection_deadline: Duration::from_secs(5),
            drain_timeout: Duration::from_millis(1_000),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();
    // Hold the only ordinary slot with a request whose body never arrives.
    let mut idle = TcpStream::connect(addr).expect("open idle ordinary connection");
    idle.write_all(
        format!(
            "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 100\r\n\r\n",
            addr.port()
        )
        .as_bytes(),
    )
    .expect("write idle headers");
    std::thread::sleep(Duration::from_millis(50));

    // Silent connections must not park the accept loop while it guesses
    // whether each one might be an emergency stop.
    let mut silent = Vec::new();
    for _ in 0..4 {
        silent.push(TcpStream::connect(addr).expect("open silent connection"));
    }
    std::thread::sleep(Duration::from_millis(20));

    let started = Instant::now();
    let stop = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
        .expect("a silent backlog must not delay the emergency stop");
    let elapsed = started.elapsed();
    assert_eq!(stop.status, 200);
    assert!(
        elapsed < Duration::from_millis(300),
        "silent connections held the accept loop for {elapsed:?}"
    );
    assert_eq!(
        calls.lock().expect("estop log").len(),
        1,
        "the genuine stop ran"
    );
    drop(silent);
    drop(idle);
}

#[test]
fn panel_slow_lane_full_answers_unclassified_connections_with_immediate_503() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| {
        sink.lock().expect("estop log").push(request);
    });
    let server = PanelServer::bind_with(
        EventBus::new(64),
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 1,
            max_control_connections: 1,
            connection_deadline: Duration::from_secs(5),
            drain_timeout: Duration::from_millis(1_000),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();
    let mut idle = TcpStream::connect(addr).expect("open idle ordinary connection");
    idle.write_all(
        format!(
            "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 100\r\n\r\n",
            addr.port()
        )
        .as_bytes(),
    )
    .expect("write idle headers");
    std::thread::sleep(Duration::from_millis(50));

    // Eight silent connections occupy every bounded slow-lane slot.
    let mut silent = Vec::new();
    for _ in 0..8 {
        silent.push(TcpStream::connect(addr).expect("open silent connection"));
    }
    std::thread::sleep(Duration::from_millis(50));

    let started = Instant::now();
    let mut overflow = TcpStream::connect(addr).expect("open overflow connection");
    overflow
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("read timeout");
    let mut raw = String::new();
    overflow
        .read_to_string(&mut raw)
        .expect("overflow gets a quick answer");
    let elapsed = started.elapsed();
    assert!(
        raw.starts_with("HTTP/1.1 503"),
        "expected a quick 503, got {raw}"
    );
    assert!(
        elapsed < Duration::from_millis(400),
        "slow-lane saturation must answer unclassified connections immediately: {elapsed:?}"
    );
    assert!(
        calls.lock().expect("estop log").is_empty(),
        "a refusal never invokes estop"
    );
    drop(overflow);
    drop(silent);
    drop(idle);
}

#[test]
fn panel_keeps_emergency_stop_slots_separate_and_bounds_a_connection() {
    let bus = EventBus::new(64);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| {
        sink.lock().expect("estop log").push(request);
    });
    let server = PanelServer::bind_with(
        bus,
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 1,
            max_control_connections: 1,
            connection_deadline: Duration::from_millis(1500),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();

    // One ordinary request is complete except for its body and never sends
    // it, so it keeps the only ordinary slot busy.
    let mut idle = TcpStream::connect(addr).expect("open idle connection");
    idle.write_all(
        format!(
            "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 100\r\n\r\n",
            addr.port()
        )
        .as_bytes(),
    )
    .expect("partial request");
    std::thread::sleep(Duration::from_millis(50));
    let ordinary = request(addr, "GET", "/summary", &[], None).expect("ordinary answer");
    assert_eq!(ordinary.status, 503, "the ordinary slot is taken");

    // The emergency stop has its own slot and still goes through.
    let stop = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
        .expect("estop still answered");
    assert_eq!(stop.status, 200);
    assert_eq!(calls.lock().expect("estop log").len(), 1);

    // The idle connection is cut off by the connection deadline.
    let mut raw = String::new();
    let _ = idle.read_to_string(&mut raw);
    assert!(
        raw.starts_with("HTTP/1.1 408") || raw.is_empty(),
        "expected a timeout or a close, got {raw}"
    );
}

#[test]
fn panel_events_hide_raw_payloads_unless_asked() {
    let (server, bus, _) = panel();
    let addr = server.local_addr();
    let (t1, _) = handles();
    bus.emit(
        10,
        EventKind::EffectQueued,
        Some(t1),
        Some(1),
        json!({"effect_id": 1, "op": "click", "text": "private page text"}),
    );
    bus.emit(
        11,
        EventKind::TriggerConfigChanged,
        Some(t1),
        None,
        json!({
            "version": 2,
            "actor": "model",
            "from": "host",
            "changes": [{"path": "input.blocks[0].text", "before": "secret before", "after": "secret after"}],
        }),
    );

    let plain = request(addr, "GET", "/events", &[], None).expect("events");
    assert_eq!(plain.status, 200);
    assert!(!plain.body.contains("private page text"), "raw text must not be sent");
    assert!(!plain.body.contains("secret before"), "raw diff must not be sent");
    assert_eq!(plain.json()["raw"], json!(false));
    assert_eq!(plain.json()["events"][0]["data"]["op"], json!("click"));
    assert_eq!(plain.json()["events"][1]["data"]["changes"][0]["path"], json!("input.blocks[0].text"));
    assert_eq!(
        plain.json()["events"][1]["data"]["from"],
        json!("host"),
        "the operator stays visible in the default view"
    );

    let raw = request(addr, "GET", "/events?raw=1", &[], None).expect("raw events");
    assert_eq!(raw.json()["raw"], json!(true));
    assert!(raw.body.contains("private page text"));
    assert!(raw.body.contains("secret before"));

    let summary = request(addr, "GET", "/summary", &[], None).expect("summary");
    assert!(!summary.body.contains("secret before"));
    assert!(!summary.body.contains("secret after"));
    let raw_summary = request(addr, "GET", "/summary?raw=1", &[], None).expect("raw summary");
    assert!(raw_summary.body.contains("secret before"));
    assert!(raw_summary.body.contains("secret after"));
}

#[test]
fn panel_http_contract_pins_security_headers_header_bounds_and_expect_continue() {
    let (server, _bus, calls) = panel();
    let addr = server.local_addr();

    let responses = [
        ("GET", "/", &[][..], 200),
        ("GET", "/summary", &[][..], 200),
        ("GET", "/events?since=abc", &[][..], 400),
        ("GET", "/summary", &[("Host", "evil.example")][..], 403),
        ("GET", "/nope", &[][..], 404),
        ("POST", "/", &[][..], 405),
    ];
    for (method, target, headers, status) in responses {
        let response = request(addr, method, target, headers, None).expect("panel response");
        let case = format!("{method} {target}");
        assert_eq!(response.status, status, "{case}");
        assert_eq!(response.header("connection"), Some("close"), "{case}");
        assert_eq!(response.header("cache-control"), Some("no-store"), "{case}");
        assert_eq!(
            response.header("x-content-type-options"),
            Some("nosniff"),
            "{case}"
        );
        let csp = response
            .header("content-security-policy")
            .expect("strict CSP header");
        assert!(csp.starts_with("default-src 'none'"), "{case}: {csp}");
        assert!(
            csp.contains("form-action 'none'") && csp.contains("frame-ancestors 'none'"),
            "{case}: {csp}"
        );
        assert!(
            !response
                .headers
                .iter()
                .any(|(name, _)| name.starts_with("access-control-")),
            "{case} must not return CORS headers"
        );
        if status == 405 {
            assert_eq!(response.header("allow"), Some("GET"), "{case}");
        }
    }

    fn raw_request(addr: SocketAddr, head: &str) -> String {
        let mut stream = TcpStream::connect(addr).expect("connect raw client");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        stream
            .write_all(head.as_bytes())
            .expect("write raw request");
        stream.flush().expect("flush raw request");
        let mut raw = String::new();
        stream.read_to_string(&mut raw).expect("read raw response");
        raw
    }

    let mut at_limit = format!(
        "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
        addr.port()
    );
    for index in 0..63 {
        at_limit.push_str(&format!("X-Pad-{index}: 1\r\n"));
    }
    at_limit.push_str("\r\n");
    let accepted = raw_request(addr, &at_limit);
    assert!(
        accepted.starts_with("HTTP/1.1 200"),
        "64 headers accepted: {accepted}"
    );

    let mut too_many = format!(
        "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
        addr.port()
    );
    for index in 0..64 {
        too_many.push_str(&format!("X-Pad-{index}: 1\r\n"));
    }
    too_many.push_str("\r\n");
    let rejected = raw_request(addr, &too_many);
    assert!(rejected.starts_with("HTTP/1.1 400"), "{rejected}");
    assert!(rejected.contains("too many headers"), "{rejected}");

    let mut oversized = format!(
        "GET /summary HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
        addr.port()
    );
    for index in 0..3 {
        oversized.push_str(&format!("X-Pad-{index}: {}\r\n", "a".repeat(6000)));
    }
    oversized.push_str("\r\n");
    let rejected = raw_request(addr, &oversized);
    assert!(rejected.starts_with("HTTP/1.1 400"), "{rejected}");
    assert!(rejected.contains("headers too large"), "{rejected}");

    let mut stream = TcpStream::connect(addr).expect("connect expect client");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    let head = format!(
        "POST /estop HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-HRt-Estop: 1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n",
        addr.port()
    );
    stream
        .write_all(head.as_bytes())
        .expect("write expect head");
    stream.flush().expect("flush expect head");
    let mut interim = [0u8; 25];
    stream
        .read_exact(&mut interim)
        .expect("interim 100 Continue");
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    stream.write_all(b"{}").expect("write body after 100");
    stream.flush().expect("flush body after 100");
    let mut final_response = String::new();
    stream
        .read_to_string(&mut final_response)
        .expect("read final response");
    assert!(
        final_response.starts_with("HTTP/1.1 200"),
        "{final_response}"
    );
    let log = calls.lock().expect("estop log");
    assert_eq!(
        log.len(),
        1,
        "the body sent after 100 Continue reaches estop"
    );
    assert_eq!(
        log[0].reason, "panel",
        "an empty JSON object falls back to panel"
    );
    assert_eq!(log[0].source, "panel");
}

#[test]
fn panel_events_preserve_macro_attribution_and_capability_scope_without_raw() {
    let (server, bus, _) = panel();
    let addr = server.local_addr();
    let (t1, _) = handles();
    bus.emit(
        10,
        EventKind::EffectQueued,
        Some(t1),
        None,
        json!({
            "effect_id": 1,
            "op": "click",
            "origin": "macro_step",
            "root_round": 3,
            "parent_round": 4,
            "invocation": 7,
            "step": "click_ok",
            "step_ticket": 42,
            "stream": [2, 5],
            "text": "private page text",
        }),
    );
    bus.emit(
        11,
        EventKind::RoundStarted,
        Some(t1),
        Some(5),
        json!({
            "target": "program",
            "origin": "macro_step",
            "root_round": 3,
            "parent_round": 4,
            "invocation": 7,
            "step": "run_helper",
            "via": "program",
        }),
    );
    bus.emit(
        12,
        EventKind::TriggerStateChanged,
        Some(t1),
        None,
        json!({
            "to": "revoked",
            "scope": "capabilities",
            "note": "private revocation note",
        }),
    );

    let plain = request(addr, "GET", "/events", &[], None).expect("events");
    assert_eq!(plain.status, 200);
    assert!(!plain.body.contains("private page text"));
    assert!(!plain.body.contains("private revocation note"));
    let body = plain.json();
    assert_eq!(body["raw"], json!(false));

    let effect = &body["events"][0]["data"];
    assert_eq!(effect["origin"], json!("macro_step"));
    assert_eq!(effect["root_round"], json!(3));
    assert_eq!(effect["parent_round"], json!(4));
    assert_eq!(effect["invocation"], json!(7));
    assert_eq!(effect["step"], json!("click_ok"));
    assert_eq!(effect["step_ticket"], json!(42));
    assert_eq!(effect["stream"], json!([2, 5]));
    assert!(effect.get("text").is_none());

    let sub_round = &body["events"][1]["data"];
    assert_eq!(sub_round["origin"], json!("macro_step"));
    assert_eq!(sub_round["via"], json!("program"));
    assert_eq!(sub_round["step"], json!("run_helper"));

    let state = &body["events"][2]["data"];
    assert_eq!(state["to"], json!("revoked"));
    assert_eq!(state["scope"], json!("capabilities"));
    assert!(state.get("note").is_none());
}

#[test]
fn panel_treats_an_empty_since_as_zero() {
    let (server, bus, _) = panel();
    let addr = server.local_addr();
    for event in fixture() {
        bus.emit_event(event);
    }
    let empty = request(addr, "GET", "/events?since=", &[], None).expect("empty since");
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json()["since"], json!(0));
    assert_eq!(empty.json()["events"].as_array().map(Vec::len), Some(59));
    for bad in ["since=1.5", "since=-1", "since=99999999999999999999999"] {
        let response = request(addr, "GET", &format!("/events?{bad}"), &[], None).expect("bad since");
        assert_eq!(response.status, 400, "{bad} must be refused");
    }
}

#[test]
fn emergency_stop_is_never_blocked_by_ordinary_connections() {
    let bus = EventBus::new(64);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| {
        sink.lock().expect("estop log").push(request);
    });
    let server = PanelServer::bind_with(
        bus,
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 4,
            max_control_connections: 1,
            connection_deadline: Duration::from_secs(5),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();

    // Fill the ordinary pool with connections that send nothing at all, which
    // is what used to make the stop fail with 503.
    let mut idle = Vec::new();
    for _ in 0..4 {
        idle.push(TcpStream::connect(addr).expect("open idle connection"));
    }
    std::thread::sleep(Duration::from_millis(50));

    // One more ordinary connection is refused, the stop still goes through.
    let ordinary = request(addr, "GET", "/summary", &[], None).expect("ordinary answer");
    assert_eq!(ordinary.status, 503, "the ordinary pool is full");
    let stop = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
        .expect("estop still answered");
    assert_eq!(stop.status, 200, "the control pool is separate");
    assert_eq!(calls.lock().expect("estop log").len(), 1);

    // A second stop in flight is refused by its own pool, not by the ordinary one.
    let mut held = TcpStream::connect(addr).expect("open control connection");
    held.write_all(
        format!(
            "POST /estop HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-HRt-Estop: 1\r\nContent-Length: 2\r\n\r\n",
            addr.port()
        )
        .as_bytes(),
    )
    .expect("hold the control slot");
    std::thread::sleep(Duration::from_millis(50));
    let second = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
        .expect("second stop answered");
    assert_eq!(second.status, 503, "the control pool has one slot");
    assert_eq!(calls.lock().expect("estop log").len(), 1);
    drop(idle);
    drop(held);
}

#[test]
fn config_change_operator_is_read_from_actor_or_from() {
    let (t1, _) = handles();
    let bus = EventBus::new(16);
    bus.emit(
        10,
        EventKind::TriggerConfigChanged,
        Some(t1),
        None,
        json!({"version": 2, "actor": "model", "changes": [{"path": "source.period_ms", "before": 1000, "after": 500}]}),
    );
    bus.emit(
        11,
        EventKind::TriggerConfigChanged,
        Some(t1),
        None,
        json!({"version": 3, "from": "host", "changes": [{"path": "source.period_ms", "before": 500, "after": 250}]}),
    );
    let mut projection = Projection::new();
    projection.apply_all(bus.snapshot(0).iter());
    let summary = projection.summary();
    assert_eq!(summary.config_changes.len(), 2);
    assert_eq!(summary.config_changes[0].actor.as_deref(), Some("model"));
    assert_eq!(summary.config_changes[1].actor.as_deref(), Some("host"));
}

#[test]
fn jsonl_sink_reports_dropped_events_when_the_queue_is_full() {
    let dir = temp_dir("full");
    let path = dir.join("events.jsonl");
    let sink = JsonlSink::open(
        &path,
        JsonlSinkConfig {
            queue_capacity: 1,
            flush_every: 1,
            ..JsonlSinkConfig::default()
        },
    )
    .expect("open sink");
    let bus = EventBus::new(64);
    for at_us in 1..=64 {
        bus.emit(at_us, EventKind::FrameCaptured, None, None, json!({"feed": "screen"}));
    }
    let events = bus.snapshot(0);
    let mut accepted = 0;
    for event in &events {
        if sink.write(event) {
            accepted += 1;
        }
    }
    sink.close();
    let stats = sink.stats();
    assert_eq!(stats.written + stats.dropped, events.len() as u64);
    assert_eq!(stats.written, accepted as u64);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn panel_estop_counter_survives_concurrent_requests() {
    let (server, _, calls) = panel();
    let addr = server.local_addr();
    let counter = Arc::new(AtomicUsize::new(0));
    let mut threads = Vec::new();
    for _ in 0..4 {
        let counter = counter.clone();
        threads.push(std::thread::spawn(move || {
            for _ in 0..5 {
                let response = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
                    .expect("post estop");
                assert_eq!(response.status, 200);
                counter.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }
    for thread in threads {
        thread.join().expect("join client");
    }
    assert_eq!(counter.load(Ordering::SeqCst), 20);
    assert_eq!(calls.lock().expect("estop log").len(), 20);
}

#[test]
fn panel_frees_the_estop_slot_before_the_trailing_drain() {
    let bus = EventBus::new(64);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sink = calls.clone();
    let estop: EstopHandler = Arc::new(move |request| {
        sink.lock().expect("estop log").push(request);
    });
    let server = PanelServer::bind_with(
        bus,
        PanelServerConfig {
            addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            max_connections: 1,
            max_control_connections: 1,
            connection_deadline: Duration::from_secs(5),
            // A long drain makes the regression visible: a slot held during
            // the drain would outlast the control wait and refuse the stop.
            drain_timeout: Duration::from_secs(2),
            ..PanelServerConfig::default()
        },
        estop,
    )
    .expect("bind panel");
    let addr = server.local_addr();

    // The first stop is answered, but its client keeps the socket open, so the
    // server stays in the trailing drain. The slot must already be free by then.
    let mut first = TcpStream::connect(addr).expect("connect first");
    first
        .write_all(
            format!(
                "POST /estop HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-HRt-Estop: 1\r\nContent-Length: 2\r\n\r\n{{}}",
                addr.port()
            )
            .as_bytes(),
        )
        .expect("write first");
    let mut raw = String::new();
    first.read_to_string(&mut raw).expect("read first");
    assert!(raw.starts_with("HTTP/1.1 200"), "first stop answered: {raw}");

    let second = request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
        .expect("second stop answered");
    assert_eq!(
        second.status, 200,
        "the slot is released once the response is sent"
    );
    assert_eq!(calls.lock().expect("estop log").len(), 2);
    drop(first);
}

#[test]
fn panel_estop_concurrency_survives_repetition() {
    // The flaky scenario, repeated in one process: four sequential clients, one
    // control slot each at most, so a lingering connection must never make a
    // later stop fail.
    for round in 0..200u32 {
        let (server, _, calls) = panel();
        let addr = server.local_addr();
        let mut threads = Vec::new();
        for _ in 0..4 {
            threads.push(std::thread::spawn(move || {
                for _ in 0..5 {
                    let response =
                        request(addr, "POST", "/estop", &[("X-HRt-Estop", "1")], Some("{}"))
                            .expect("post estop");
                    assert_eq!(response.status, 200, "round {round}");
                }
            }));
        }
        for thread in threads {
            thread.join().expect("join client");
        }
        assert_eq!(calls.lock().expect("estop log").len(), 20, "round {round}");
    }
}

#[test]
fn trigger_groups_and_labels_follow_edits_only_on_raw_panel_routes() {
    let (server, bus, _) = panel();
    let addr = server.local_addr();
    let (trigger, _) = handles();
    bus.emit(10, EventKind::TriggerCreated, Some(trigger), None,
        json!({"group":"private-group","labels":["private-tag"]}));
    let initial = request(addr, "GET", "/summary?raw=1", &[], None).unwrap().json();
    assert_eq!(initial["triggers"][0]["group"], "private-group");
    assert_eq!(initial["triggers"][0]["labels"], json!(["private-tag"]));
    bus.emit(11, EventKind::TriggerConfigChanged, Some(trigger), None,
        json!({"changes":[
            {"path":"identity.group","after":null},
            {"path":"identity.labels","after":["private-new"]}
        ]}));
    for route in ["/summary", "/events"] {
        assert!(!request(addr, "GET", route, &[], None).unwrap().body.contains("private-"));
    }
    let edited = request(addr, "GET", "/summary?raw=1", &[], None).unwrap().json();
    assert_eq!(edited["triggers"][0]["group"], Value::Null);
    assert_eq!(edited["triggers"][0]["labels"], json!(["private-new"]));
}

#[test]
fn projection_preserves_macro_round_attribution_when_later_events_omit_it() {
    let (t1, _) = handles();
    let mut projection = Projection::new();
    projection.apply(&ObsEvent {
        seq: 1,
        at_us: 100,
        kind: EventKind::EffectQueued,
        trigger: Some(t1),
        round: None,
        data: json!({
            "effect_id": 1,
            "op": "click",
            "origin": "macro_step",
            "root_round": 3,
            "parent_round": 4,
            "invocation": 7,
            "step": "click_ok",
        }),
    });
    projection.apply(&ObsEvent {
        seq: 2,
        at_us: 200,
        kind: EventKind::EffectApplied,
        trigger: Some(t1),
        round: None,
        data: json!({
            "effect_id": 1,
            "op": "click",
            "invocation": 7,
            "step": "click_ok",
            "ticket": 12,
        }),
    });
    let summary = projection.summary();
    assert_eq!(summary.effects.len(), 1);
    let effect = &summary.effects[0];
    assert_eq!(effect.root_round, Some(3));
    assert_eq!(effect.parent_round, Some(4));
    assert_eq!(effect.invocation, Some(7));
    assert_eq!(effect.ticket, Some(12));
    assert_eq!(effect.status, "applied");
}

#[test]
fn observability_config_defaults_bounds_and_conflicts_match_the_documented_contract() {
    use hyperreactor_kernel::host::config::{ConfigError, HostConfig, MIN_ROTATE_BYTES};

    let check_obs = |obs: Value| {
        HostConfig::check(
            &json!({"device": {"url": "about:blank"}, "obs": obs}).to_string(),
            0,
        )
    };
    let (defaults, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .expect("an omitted obs section uses documented defaults");
    let obs = &defaults.observability;
    assert_eq!(obs.bus_capacity, 4096);
    assert_eq!(obs.dir, None);
    assert_eq!(obs.file, "events.jsonl");
    assert_eq!(obs.jsonl, None);
    assert_eq!(obs.rotate_bytes, 8 * 1024 * 1024);
    assert_eq!(obs.max_backups, 4);
    assert_eq!(obs.latency_samples, 64);

    // jsonl and dir are mutually exclusive, while either one alone is accepted.
    let (by_dir, _) = check_obs(json!({"dir": "events"})).expect("dir alone");
    assert_eq!(by_dir.observability.dir.as_deref(), Some("events"));
    assert_eq!(by_dir.observability.jsonl, None);
    let (by_file, _) = check_obs(json!({"jsonl": "events/all.jsonl"})).expect("jsonl alone");
    assert_eq!(
        by_file.observability.jsonl.as_deref(),
        Some("events/all.jsonl")
    );
    assert_eq!(by_file.observability.dir, None);
    let errors = match check_obs(json!({"dir": "events", "jsonl": "events/all.jsonl"})) {
        Ok(_) => panic!("jsonl together with dir must be rejected"),
        Err(errors) => errors,
    };
    assert_eq!(
        errors,
        [ConfigError::new(
            "obs.jsonl",
            "give either `jsonl` or `dir`, not both"
        )]
    );

    // The rotation minimum is the exported 4096-byte boundary, inclusive.
    assert_eq!(MIN_ROTATE_BYTES, 4096);
    let (at_minimum, _) =
        check_obs(json!({"rotate_bytes": MIN_ROTATE_BYTES})).expect("4096 bytes accepted");
    assert_eq!(at_minimum.observability.rotate_bytes, 4096);
    let errors = match check_obs(json!({"rotate_bytes": MIN_ROTATE_BYTES - 1})) {
        Ok(_) => panic!("4095 bytes must be rejected"),
        Err(errors) => errors,
    };
    assert_eq!(
        errors,
        [ConfigError::new(
            "obs.rotate_bytes",
            "the rotation size must be at least 4096 bytes"
        )]
    );

    // obs.file is one plain file name inside obs.dir.
    let (named, _) = check_obs(json!({"dir": "events", "file": "custom.jsonl"}))
        .expect("a plain file name is accepted");
    assert_eq!(named.observability.file, "custom.jsonl");
    for bad in ["", ".", "..", "a/b", "a\\b", "a:b"] {
        let errors = match check_obs(json!({"file": bad})) {
            Ok(_) => panic!("{bad:?} must be rejected as an obs.file name"),
            Err(errors) => errors,
        };
        assert_eq!(
            errors,
            [ConfigError::new(
                "obs.file",
                "the file name must be a plain name inside `obs.dir`"
            )],
            "obs.file={bad:?}"
        );
    }
}
