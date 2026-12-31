//! Integration tests for the stdio device adapter.
//!
//! The device is a fake adapter process (`tests/fixtures/adapter-echo.mjs`)
//! that speaks the NDJSON protocol and can pause, stall or exit on demand.
//! Nothing here starts a browser or touches the network.

use hyperreactor_kernel::adapter::*;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Host clock origin. The host clock is injected, so the tests pick their own.
const ORIGIN_US: u64 = 1_000_000;
const PATIENCE: Duration = Duration::from_secs(30);
/// Requests large enough to fill the pipe, so the writer has to wait.
const BIG_TEXT: usize = 32 * 1024;
const BIG_REQUESTS: usize = 40;

fn fixture() -> String {
    format!("{}/tests/fixtures/adapter-echo.mjs", env!("CARGO_MANIFEST_DIR"))
}

fn node() -> String {
    std::env::var("HR_ADAPTER_TEST_NODE").unwrap_or_else(|_| "node".to_owned())
}

struct Harness {
    adapter: StdioAdapter,
    started: Instant,
    /// Every message polled since the adapter started, in order.
    seen: Mutex<Vec<DeviceMessage>>,
}

impl Harness {
    fn start(extra: &[&str]) -> Self {
        Self::start_with(extra, StdioOptions::default())
    }

    fn start_with(extra: &[&str], options: StdioOptions) -> Self {
        let started = Instant::now();
        let mut args = vec![fixture()];
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        let adapter = StdioAdapter::spawn_with(
            node(),
            &args,
            options,
            ORIGIN_US + started.elapsed().as_micros() as u64,
        )
        .expect("the fake adapter starts");
        Self {
            adapter,
            started,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn now(&self) -> u64 {
        ORIGIN_US + self.started.elapsed().as_micros() as u64
    }

    fn send(&self, request: DeviceRequest) -> Ticket {
        self.adapter.send(request, self.now())
    }

    fn send_at(&self, request: DeviceRequest, now_us: u64) -> Ticket {
        self.adapter.send(request, now_us)
    }

    fn eval(&self, expr: &str, args: Vec<Value>) -> Ticket {
        self.send(DeviceRequest::Eval {
            expr: expr.to_owned(),
            args,
        })
    }

    /// Polls until `done` accepts what has arrived, then returns everything
    /// received since the adapter started.
    fn wait(&self, mut done: impl FnMut(&[DeviceMessage]) -> bool) -> Vec<DeviceMessage> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let fresh = self.adapter.poll();
            let mut seen = self.seen.lock().unwrap();
            seen.extend(fresh);
            if done(&seen) {
                return seen.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out; received {seen:#?}"
            );
            drop(seen);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Polls once and returns everything received since the adapter started.
    fn drain(&self) -> Vec<DeviceMessage> {
        let fresh = self.adapter.poll();
        let mut seen = self.seen.lock().unwrap();
        seen.extend(fresh);
        seen.clone()
    }

    /// Requests that cannot be written while the device is not reading.
    fn flood(&self) -> Vec<Ticket> {
        (0..BIG_REQUESTS)
            .map(|i| {
                self.send(DeviceRequest::Act(
                    ActRequest::new(ActOp::Fill, 1)
                        .with_object(i as u64)
                        .with_text("x".repeat(BIG_TEXT))
                        .with_ttl_ms(60_000),
                ))
            })
            .collect()
    }
}

fn response(seen: &[DeviceMessage], ticket: Ticket) -> &Response {
    seen.iter()
        .find_map(|message| match message {
            DeviceMessage::Response(response) if response.ticket == ticket => Some(response),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no response for {ticket} in {seen:#?}"))
}

fn answered(seen: &[DeviceMessage], ticket: Ticket) -> bool {
    seen.iter().any(|message| {
        matches!(message, DeviceMessage::Response(response) if response.ticket == ticket)
    })
}

fn all_answered(seen: &[DeviceMessage], tickets: &[Ticket]) -> bool {
    tickets.iter().all(|ticket| answered(seen, *ticket))
}

fn act(seen: &[DeviceMessage], ticket: Ticket) -> &ActReply {
    match &response(seen, ticket).body {
        ResponseBody::Act(reply) => reply,
        other => panic!("expected an act receipt for {ticket}, got {other:?}"),
    }
}

fn has_log(seen: &[DeviceMessage], needle: &str) -> bool {
    seen.iter().any(|message| {
        matches!(message, DeviceMessage::Log(log) if log.message.contains(needle))
    })
}

fn stderr_logs(seen: &[DeviceMessage]) -> Vec<&str> {
    seen.iter()
        .filter_map(|message| match message {
            DeviceMessage::Log(log)
                if log.origin == LogOrigin::Adapter
                    && log.message.starts_with("[stderr] ") =>
            {
                Some(log.message.as_str())
            }
            _ => None,
        })
        .collect()
}

fn receipts(seen: &[DeviceMessage]) -> Vec<u64> {
    seen.iter()
        .filter_map(|message| match message {
            DeviceMessage::Response(response) => Some(response.ticket.get()),
            _ => None,
        })
        .collect()
}

fn position(seen: &[DeviceMessage], needle: &str) -> usize {
    seen.iter()
        .position(|message| {
            matches!(message, DeviceMessage::Log(log) if log.message.contains(needle))
        })
        .unwrap_or_else(|| panic!("no log containing {needle:?} in {seen:#?}"))
}

#[test]
fn hello_reports_capabilities() {
    let h = Harness::start(&[]);
    let caps = h.adapter.caps();
    assert_eq!(caps.device, "echo");
    assert_eq!(caps.version, "1.0.0");
    assert!(ActOp::ALL.iter().all(|op| caps.supports_op(*op)));
    assert_eq!(caps.formats, ["jpeg"]);
    assert_eq!(caps.scales, ["css", "device"]);
    assert_eq!(caps.raw["max_candidates"], json!(128));
    assert!(!h.adapter.is_closed());
    assert_eq!(h.adapter.pending(), 0);
    h.adapter.shutdown();
}

#[test]
fn the_adapter_is_usable_as_a_trait_object() {
    let h = Harness::start(&[]);
    let device: &dyn Device = &h.adapter;
    assert_eq!(device.caps().device, "echo");
    let ticket = device.send(DeviceRequest::Scene, 5);
    let seen = h.wait(|seen| answered(seen, ticket));
    assert_eq!(response(&seen, ticket).sent_us, 5);
    device.cancel(&[ticket]);
    device.estop("done");
    h.adapter.shutdown();
}

#[test]
fn responses_are_correlated_by_ticket_even_out_of_order() {
    let h = Harness::start(&[]);
    let slow = h.eval("sleep", vec![json!(250)]);
    let scene = h.send(DeviceRequest::Scene);
    let candidates = h.send(DeviceRequest::Candidates { roi: None });
    let release = h.send(DeviceRequest::Release(ReleaseRequest::keys(&["Shift"])));
    let seen = h.wait(|seen| {
        all_answered(seen, &[slow, scene, candidates, release])
    });

    // The slow request was sent first and answered last.
    let order: Vec<u64> = seen
        .iter()
        .filter_map(|message| match message {
            DeviceMessage::Response(response) => Some(response.ticket.get()),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        vec![scene.get(), candidates.get(), release.get(), slow.get()]
    );

    let ResponseBody::Scene(info) = &response(&seen, scene).body else {
        panic!("scene body");
    };
    assert_eq!(info.url, "http://fixture.invalid/");
    assert_eq!(info.title, "Echo fixture");
    assert!(info.foreground && info.visible);
    assert_eq!(
        info.viewport,
        Viewport {
            w: 1280,
            h: 720,
            dpr: 1.0
        }
    );
    assert_eq!((info.epoch, info.revision), (1, 1));

    let ResponseBody::Candidates(reply) = &response(&seen, candidates).body else {
        panic!("candidates body");
    };
    let items = &reply.items;
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, "button");
    assert_eq!(
        (items[1].object_id, items[1].x, items[1].w, items[1].selected),
        (2, 50, 70, true)
    );
    assert!(items.iter().all(|item| item.generation == 1));

    assert_eq!(
        response(&seen, release).body,
        ResponseBody::Release(Vec::new())
    );
    assert_eq!(response(&seen, slow).body, ResponseBody::Eval(Value::Null));

    // Frame bytes cross the wire as base64 and come back verbatim.
    let sent = h.now();
    let capture = h.send_at(
        DeviceRequest::Capture(CaptureRequest {
            roi: Some(Rect {
                x: 4,
                y: 8,
                width: 320,
                height: 240,
            }),
            scale: Scale::Device,
            format: "jpeg".to_owned(),
            quality: 55,
            ..CaptureRequest::default()
        }),
        sent,
    );
    let seen = h.wait(|seen| answered(seen, capture));
    let reply = &response(&seen, capture);
    assert_eq!(reply.sent_us, sent);
    let ResponseBody::Capture(reply) = &reply.body else {
        panic!("capture body");
    };
    let expected = r#"{"roi":{"height":240,"width":320,"x":4,"y":8},"scale":"device","format":"jpeg","quality":55}"#;
    assert_eq!(reply.frame.bytes, expected.as_bytes());
    assert_eq!(
        base64_encode(&reply.frame.bytes),
        "eyJyb2kiOnsiaGVpZ2h0IjoyNDAsIndpZHRoIjozMjAsIngiOjQsInkiOjh9LCJzY2FsZSI6ImRldmljZSIsImZvcm1hdCI6ImpwZWciLCJxdWFsaXR5Ijo1NX0="
    );
    assert_eq!((reply.frame.w, reply.frame.h), (320, 240));
    assert_eq!(reply.frame.format, "jpeg");
    assert!(reply.finished_us >= reply.started_us);
    h.adapter.shutdown();
}

#[test]
fn device_timestamps_are_mapped_onto_the_host_clock() {
    let h = Harness::start(&[]);
    let clock = h.adapter.clock();
    assert!(clock.offset_ns() > 0);
    // The adapter read its clock when it answered `hello`; the host read its
    // own when that answer arrived. Every mapped reading is later than the
    // true instant by that delay, which is at most the round trip. Under CPU
    // contention the delay reaches tens of milliseconds, so the bound is
    // measured rather than assumed.
    let late_us = clock.round_trip_ns() / 1000 + 2;
    assert!(clock.round_trip_ns() > 0);

    let before = h.now();
    let ticket = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 1)
            .with_text("a")
            .with_hold_ms(80),
    ));
    let seen = h.wait(|seen| answered(seen, ticket));
    let after = h.now();
    let reply = act(&seen, ticket);
    assert_eq!(reply.status, ActStatus::Applied);
    // Durations survive the mapping: the fake held for 80 ms between its two
    // readings, and the mapped span fits inside the host's own window.
    assert!(reply.finished_us - reply.started_us >= 70_000);
    assert!(reply.finished_us - reply.started_us <= after - before + 2);
    // The readings are not later than the host saw them plus the hello delay,
    // and not earlier than the host's send time. The only slack below is the
    // gap between the reading passed to `spawn` and the adapter's own epoch,
    // normally under a microsecond.
    assert!(reply.started_us + 5_000 >= before);
    assert!(reply.finished_us <= after + late_us);
    let act_finished = reply.finished_us;

    let before = h.now();
    let capture = h.send(DeviceRequest::Capture(CaptureRequest::default()));
    let seen = h.wait(|seen| answered(seen, capture));
    let after = h.now();
    let ResponseBody::Capture(reply) = &response(&seen, capture).body else {
        panic!("capture body");
    };
    assert!(reply.finished_us >= reply.started_us);
    assert!(reply.finished_us - reply.started_us <= after - before + 2);
    assert!(reply.started_us + 5_000 >= before);
    assert!(reply.finished_us <= after + late_us);
    // One timeline: the capture began after the act had ended.
    assert!(reply.started_us >= act_finished);
    h.adapter.shutdown();
}

#[test]
fn events_and_estop_are_delivered_before_earlier_responses() {
    let h = Harness::start(&[]);
    let first = h.eval("sleep", vec![json!(100)]);
    let second = h.eval(
        "sleep-emit",
        vec![
            json!(200),
            json!({"kind": "console", "level": "warn", "text": "late"}),
        ],
    );
    let deadline = Instant::now() + PATIENCE;
    while h.adapter.pending() > 0 {
        assert!(Instant::now() < deadline, "the fake adapter did not answer");
        std::thread::sleep(Duration::from_millis(2));
    }
    // One batch holds all three: the first response was written before the
    // event, yet the event comes first.
    let batch = h.adapter.poll();
    assert!(matches!(&batch[0], DeviceMessage::Event(event) if event.kind == EventKind::Console));
    assert_eq!(event_text(&batch[0]), "late");
    assert!(matches!(&batch[1], DeviceMessage::Response(r) if r.ticket == first));
    assert!(matches!(&batch[2], DeviceMessage::Response(r) if r.ticket == second));

    // A device that stops itself reports it on the priority channel.
    let panic = h.eval("estop", vec![json!("device panic")]);
    let seen = h.wait(|seen| answered(seen, panic));
    let estop_at = seen
        .iter()
        .position(|message| {
            matches!(message, DeviceMessage::Estop { reason } if reason == "device panic")
        })
        .expect("estop message");
    let reply_at = seen
        .iter()
        .position(|message| {
            matches!(message, DeviceMessage::Response(r) if r.ticket == panic)
        })
        .expect("eval response");
    assert!(estop_at < reply_at);
    h.adapter.shutdown();
}

fn event_text(message: &DeviceMessage) -> &str {
    match message {
        DeviceMessage::Event(event) => event.data["text"].as_str().unwrap_or_default(),
        other => panic!("expected an event, got {other:?}"),
    }
}

#[test]
fn scene_events_epoch_checks_and_ttl() {
    let h = Harness::start(&[]);
    let stale = h.send(DeviceRequest::Act(ActRequest::new(ActOp::Click, 1)));
    let bump = h.eval("bump-epoch", vec![]);
    let seen = h.wait(|seen| answered(seen, stale) && answered(seen, bump));
    assert_eq!(act(&seen, stale).status, ActStatus::Applied);
    let event = seen
        .iter()
        .find_map(|message| match message {
            DeviceMessage::Event(event) if event.kind == EventKind::Scene => Some(event),
            _ => None,
        })
        .expect("scene event");
    assert_eq!((event.epoch, event.revision), (Some(2), Some(2)));
    assert_eq!(event.data["title"], json!("Echo fixture"));

    // The scene changed: an action that carries the old epoch is refused.
    let old = h.send(DeviceRequest::Act(ActRequest::new(ActOp::Click, 1)));
    let new = h.send(DeviceRequest::Act(ActRequest::new(ActOp::Click, 2)));
    let seen = h.wait(|seen| answered(seen, old) && answered(seen, new));
    assert_eq!(act(&seen, old).status, ActStatus::Rejected);
    assert_eq!(act(&seen, old).code.as_deref(), Some("epoch_mismatch"));
    assert_eq!(act(&seen, new).status, ActStatus::Applied);

    // A request that waits longer than its ttl never starts.
    let blocker = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 2)
            .with_text("a")
            .with_hold_ms(300)
            .with_ttl_ms(60_000),
    ));
    let impatient = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Click, 2).with_ttl_ms(50),
    ));
    let seen = h.wait(|seen| answered(seen, blocker) && answered(seen, impatient));
    assert_eq!(act(&seen, blocker).status, ActStatus::Applied);
    assert_eq!(act(&seen, impatient).status, ActStatus::Rejected);
    assert_eq!(act(&seen, impatient).code.as_deref(), Some("expired"));
    assert!(act(&seen, impatient).finished_us >= act(&seen, impatient).started_us);

    // An event kind this version does not know is kept as it is.
    let odd = h.eval("emit", vec![json!({"kind": "telemetry", "value": 1})]);
    let seen = h.wait(|seen| answered(seen, odd));
    let event = seen
        .iter()
        .find_map(|message| match message {
            DeviceMessage::Event(event)
                if event.kind == EventKind::Other("telemetry".to_owned()) =>
            {
                Some(event)
            }
            _ => None,
        })
        .expect("telemetry event");
    assert_eq!(event.kind, EventKind::Other("telemetry".to_owned()));
    assert_eq!(event.data["value"], json!(1));
    h.adapter.shutdown();
}

#[test]
fn acts_carry_window_and_restore() {
    let h = Harness::start(&[]);
    let focus = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Focus, 1)
            .with_window(42)
            .with_restore(true),
    ));
    let hold = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::HoldKey, 1).with_text("Shift"),
    ));
    let button = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::HoldButton, 1).with_text("left"),
    ));
    let virtual_click = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::VirtualClick, 1).with_at(Point { x: 3.0, y: 4.0 }),
    ));
    let seen = h.wait(|seen| all_answered(seen, &[focus, hold, button, virtual_click]));
    // The device echoes the optional fields back in the receipt detail.
    assert_eq!(act(&seen, focus).detail, r#"{"window":42,"restore":true}"#);
    assert_eq!(act(&seen, hold).detail, r#"{"window":null,"restore":false}"#);
    assert_eq!(act(&seen, button).detail, r#"{"window":null,"restore":false}"#);
    assert_eq!(
        act(&seen, virtual_click).detail,
        r#"{"window":null,"restore":false}"#
    );
    for ticket in [focus, hold, button, virtual_click] {
        assert_eq!(act(&seen, ticket).status, ActStatus::Applied);
        assert!(act(&seen, ticket).finished_us >= act(&seen, ticket).started_us);
    }
    h.adapter.shutdown();
}

#[test]
fn a_drag_carries_its_origin_to_the_device() {
    let h = Harness::start(&[]);
    let to = Point { x: 300.0, y: 40.0 };
    // A coordinate drag: `from` is the origin, `at` the destination.
    let coordinate = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Drag, 1)
            .with_from(Point { x: 12.0, y: 34.0 })
            .with_at(to),
    ));
    // An object drag, exactly as it was sent before `from` existed.
    let object = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Drag, 1).with_object(7).with_at(to),
    ));
    // Both origins: the device is told about each and decides.
    let both = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Drag, 1)
            .with_object(7)
            .with_from(Point { x: 12.0, y: 34.0 })
            .with_at(to),
    ));
    // An act of another kind does not carry the field at all.
    let click = h.send(DeviceRequest::Act(ActRequest::new(ActOp::Click, 1).with_at(to)));
    let seen = h.wait(|seen| all_answered(seen, &[coordinate, object, both, click]));
    // The device echoes the origin it decoded back in the receipt detail.
    assert_eq!(
        act(&seen, coordinate).detail,
        r#"{"window":null,"restore":false,"from":{"x":12,"y":34},"object_id":null}"#
    );
    assert_eq!(
        act(&seen, object).detail,
        r#"{"window":null,"restore":false,"from":null,"object_id":7}"#
    );
    assert_eq!(
        act(&seen, both).detail,
        r#"{"window":null,"restore":false,"from":{"x":12,"y":34},"object_id":7}"#
    );
    assert_eq!(act(&seen, click).detail, r#"{"window":null,"restore":false}"#);
    for ticket in [coordinate, object, both, click] {
        assert_eq!(act(&seen, ticket).status, ActStatus::Applied);
        assert!(act(&seen, ticket).finished_us >= act(&seen, ticket).started_us);
    }
    h.adapter.shutdown();
}

#[test]
fn estop_overtakes_queued_requests_and_rejects_acts_that_have_not_started() {
    // The device reads both hellos and the first act, then stops reading for
    // a while.
    let h = Harness::start(&["--pause-after", "3", "--pause-ms", "600"]);
    let first = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 1)
            .with_text("a")
            .with_hold_ms(1_500),
    ));
    h.wait(|seen| {
        has_log(seen, &format!("act {} started", first.get()))
            && has_log(seen, "paused reading after 3 lines")
    });
    let big = h.flood();
    std::thread::sleep(Duration::from_millis(150));
    h.adapter.estop("host stop");
    let seen = h.wait(|seen| {
        all_answered(seen, &big) && answered(seen, first) && has_log(seen, "estop after")
    });

    // The act that was already running finishes; none of the others starts.
    assert_eq!(act(&seen, first).status, ActStatus::Applied);
    for ticket in &big {
        let reply = act(&seen, *ticket);
        assert_eq!(reply.status, ActStatus::Rejected, "{ticket}");
        assert_eq!(reply.code.as_deref(), Some("estop"), "{ticket}");
    }
    // The device had read only what was already in the pipe when estop arrived.
    let line = &seen[position(&seen, "estop after")];
    let DeviceMessage::Log(log) = line else {
        unreachable!()
    };
    let read: usize = log
        .message
        .trim_start_matches("estop after ")
        .split(' ')
        .next()
        .and_then(|count| count.parse().ok())
        .expect("line count");
    assert!(
        // Two hellos, the first act, the estop itself, and what was already
        // in the pipe.
        read <= 4 + 8,
        "estop must overtake queued requests, the device had read {read} lines"
    );
    // estop was handled while the first act was still in flight.
    let first_receipt = seen
        .iter()
        .position(|message| matches!(message, DeviceMessage::Response(r) if r.ticket == first))
        .expect("receipt of the running act");
    assert!(
        position(&seen, "estop after") < first_receipt,
        "estop must not wait for the running act"
    );
    h.adapter.shutdown();
}

#[test]
fn cancel_withdraws_queued_requests_and_leaves_started_ones_alone() {
    let h = Harness::start(&["--pause-after", "3", "--pause-ms", "600"]);
    let first = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 1)
            .with_text("a")
            .with_hold_ms(1_200),
    ));
    h.wait(|seen| has_log(seen, "paused reading after 3 lines"));
    let big = h.flood();
    std::thread::sleep(Duration::from_millis(150));
    let mut targets = big.clone();
    targets.push(first);
    h.adapter.cancel(&targets);

    // What is still waiting to be written is settled here, at once.
    let local = h.drain();
    let settled = big
        .iter()
        .filter(|ticket| answered(&local, **ticket))
        .count();
    assert!(
        settled >= BIG_REQUESTS / 2,
        "requests in the outbox must be withdrawn locally, settled {settled}"
    );
    for ticket in &big {
        if answered(&local, *ticket) {
            assert_eq!(act(&local, *ticket).status, ActStatus::Rejected);
            assert_eq!(act(&local, *ticket).code.as_deref(), Some("cancelled"));
        }
    }

    // The rest is cancelled by the device, ahead of the requests behind it.
    let seen = h.wait(|seen| all_answered(seen, &big) && answered(seen, first));
    for ticket in &big {
        let reply = act(&seen, *ticket);
        assert_eq!(reply.status, ActStatus::Rejected, "{ticket}");
        assert_eq!(reply.code.as_deref(), Some("cancelled"), "{ticket}");
    }
    // An act that already started cannot be taken back.
    assert_eq!(act(&seen, first).status, ActStatus::Applied);
    // One receipt per request, never two.
    for ticket in &big {
        assert_eq!(
            seen.iter()
                .filter(|message| {
                    matches!(message, DeviceMessage::Response(r) if r.ticket == *ticket)
                })
                .count(),
            1
        );
    }
    h.adapter.shutdown();
}

#[test]
fn stream_loss_settles_every_request_once_without_replay() {
    // The device reads both hellos and the first act, then stops reading and
    // exits.
    let h = Harness::start(&["--stall-after", "3", "--exit-after-ms", "500"]);
    let first = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 1)
            .with_text("a")
            .with_hold_ms(5_000),
    ));
    h.wait(|seen| {
        has_log(seen, &format!("act {} started", first.get()))
            && has_log(seen, "stalled after 3 lines")
    });
    let big = h.flood();
    let scene = h.send(DeviceRequest::Scene);
    let seen = h.wait(|seen| {
        seen.iter()
            .any(|message| matches!(message, DeviceMessage::Closed { .. }))
    });

    // Closed is the last message and every request has exactly one receipt.
    assert!(matches!(seen.last(), Some(DeviceMessage::Closed { .. })));
    // The settled receipts come in ticket order, whatever the device did.
    let settled = receipts(&seen);
    assert!(
        settled.windows(2).all(|pair| pair[0] < pair[1]),
        "settled out of order: {settled:?}"
    );
    let mut tickets = vec![first, scene];
    tickets.extend(big.iter().copied());
    for ticket in &tickets {
        assert_eq!(
            seen.iter()
                .filter(|message| {
                    matches!(message, DeviceMessage::Response(r) if r.ticket == *ticket)
                })
                .count(),
            1,
            "{ticket}"
        );
    }

    // Sent and unanswered: the effect may have happened, so it is uncertain.
    let reply = act(&seen, first);
    assert_eq!(reply.status, ActStatus::Uncertain);
    assert_eq!(reply.code.as_deref(), Some("device_closed"));
    assert!(reply.detail.contains("not replayed"));

    // The flood: what reached the pipe is uncertain, the rest was never sent.
    let (mut rejected, mut uncertain) = (0, 0);
    for ticket in &big {
        match act(&seen, *ticket) {
            reply if reply.status == ActStatus::Rejected => {
                rejected += 1;
                assert!(reply.detail.contains("never sent"), "{ticket}");
            }
            reply if reply.status == ActStatus::Uncertain => {
                uncertain += 1;
                assert!(reply.detail.contains("not replayed"), "{ticket}");
            }
            other => panic!("{ticket} must be settled, got {other:?}"),
        }
    }
    assert_eq!(rejected + uncertain, BIG_REQUESTS);
    assert!(
        rejected >= BIG_REQUESTS / 2,
        "requests still in the outbox are rejected, got {rejected} of {BIG_REQUESTS}"
    );

    let ResponseBody::Failed(failure) = &response(&seen, scene).body else {
        panic!("the scene request must have failed");
    };
    assert_eq!(failure.code, "device_closed");
    assert!(failure.message.contains("never sent"));

    // Nothing was written again: the device had read exactly three lines.
    assert!(has_log(&seen, "exiting after 3 lines"));

    // The session stays closed.
    assert!(h.adapter.is_closed());
    assert_eq!(h.adapter.pending(), 0);
    let late = h.send(DeviceRequest::Act(ActRequest::new(ActOp::Click, 1)));
    let later = h.send(DeviceRequest::Scene);
    let latest = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 1).with_text("a"),
    ));
    h.adapter.estop("ignored");
    h.adapter.cancel(&[late, later, latest]);
    // Requests made after the close are refused at once, after `Closed`, in
    // the order they were sent.
    let after = h.adapter.poll();
    assert_eq!(
        receipts(&after),
        vec![late.get(), later.get(), latest.get()]
    );
    assert_eq!(act(&after, late).status, ActStatus::Rejected);
    assert_eq!(act(&after, late).code.as_deref(), Some("device_closed"));
    assert!(matches!(
        &response(&after, later).body,
        ResponseBody::Failed(failure) if failure.code == "device_closed"
    ));
    assert_eq!(act(&after, latest).status, ActStatus::Rejected);
    assert!(h.adapter.poll().is_empty());
    h.adapter.shutdown();
}

#[test]
fn protocol_noise_is_logged_and_never_fatal() {
    let h = Harness::start(&[]);
    let unknown = h.eval("raw", vec![json!(r#"{"type":"telemetry","id":1,"x":true}"#)]);
    let stray = h.eval("raw", vec![json!(r#"{"id":4242,"type":"scene","url":"u"}"#)]);
    let junk = h.eval("raw", vec![json!("not json at all")]);
    let array = h.eval("raw", vec![json!("[1,2,3]")]);
    let typeless = h.eval("raw", vec![json!(r#"{"id":9}"#)]);
    let bad_type = h.eval("raw", vec![json!(r#"{"id":9001,"type":"capture"}"#)]);
    let no_id = h.eval("raw", vec![json!(r#"{"type":"scene"}"#)]);
    let after = h.send(DeviceRequest::Scene);
    let seen = h.wait(|seen| {
        all_answered(
            seen,
            &[unknown, stray, junk, array, typeless, bad_type, no_id, after],
        )
    });

    let transport: Vec<&Log> = seen
        .iter()
        .filter_map(|message| match message {
            DeviceMessage::Log(log) if log.origin == LogOrigin::Transport => Some(log),
            _ => None,
        })
        .collect();
    assert!(transport.iter().all(|log| log.level == LogLevel::Warn));
    assert!(
        transport
            .iter()
            .any(|log| log.message.contains("unknown message type `telemetry`"))
    );
    assert!(
        transport
            .iter()
            .any(|log| log.message.contains("unknown or already settled request 9001"))
    );
    assert!(
        transport
            .iter()
            .any(|log| log.message.contains("malformed JSON"))
    );
    assert!(
        transport
            .iter()
            .any(|log| log.message.contains("not a JSON object"))
    );
    assert!(
        transport
            .iter()
            .any(|log| log.message.contains("no string `type`"))
    );
    assert!(
        transport
            .iter()
            .any(|log| log.message.contains("response without id"))
    );

    // Unknown fields in a response are ignored.
    assert!(matches!(&response(&seen, after).body, ResponseBody::Scene(_)));
    h.adapter.shutdown();
}

#[test]
fn requests_beyond_the_limit_are_refused_without_reaching_the_device() {
    let options = StdioOptions {
        max_pending: 2,
        shutdown_timeout: Duration::from_millis(300),
        ..StdioOptions::default()
    };
    // The device reads both hellos and then stops reading.
    let h = Harness::start_with(&["--stall-after", "2"], options);
    let first = h.send(DeviceRequest::Scene);
    let second = h.send(DeviceRequest::Scene);
    let third = h.send(DeviceRequest::Scene);
    let seen = h.drain();
    let ResponseBody::Failed(failure) = &response(&seen, third).body else {
        panic!("the third request must be refused");
    };
    assert_eq!(failure.code, "overloaded");
    assert_eq!(h.adapter.pending(), 2);

    h.adapter.shutdown();
    let seen = h.drain();
    assert!(matches!(seen.last(), Some(DeviceMessage::Closed { .. })));
    for ticket in [first, second] {
        let ResponseBody::Failed(failure) = &response(&seen, ticket).body else {
            panic!("{ticket} must be settled by the shutdown");
        };
        assert_eq!(failure.code, "device_closed");
    }
}

#[test]
fn shutdown_says_bye_and_settles_the_rest() {
    let h = Harness::start(&[]);
    let slow = h.eval("sleep", vec![json!(30_000)]);
    let held = h.send(DeviceRequest::Act(
        ActRequest::new(ActOp::Press, 1)
            .with_text("a")
            .with_hold_ms(30_000),
    ));
    h.wait(|seen| has_log(seen, &format!("act {} started", held.get())));
    h.adapter.shutdown();
    let seen = h.drain();
    assert!(h.adapter.is_closed());
    assert!(matches!(seen.last(), Some(DeviceMessage::Closed { .. })));
    let ResponseBody::Failed(failure) = &response(&seen, slow).body else {
        panic!("the pending request must be settled");
    };
    assert_eq!(failure.code, "device_closed");
    assert!(matches!(act(&seen, held).status, ActStatus::Uncertain));
}

#[test]
fn spawn_fails_when_the_device_never_answers_hello() {
    let options = StdioOptions {
        hello_timeout: Duration::from_secs(20),
        shutdown_timeout: Duration::from_millis(500),
        ..StdioOptions::default()
    };
    let refused = StdioAdapter::spawn_with(
        node(),
        &[fixture(), "--refuse-hello".to_owned()],
        options.clone(),
        0,
    );
    assert!(matches!(refused, Err(SpawnError::Closed(_))), "{refused:?}");

    let silent = StdioAdapter::spawn_with(
        node(),
        &[fixture(), "--ignore-hello".to_owned()],
        options,
        0,
    );
    assert!(
        matches!(silent, Err(SpawnError::HelloTimeout(_))),
        "{silent:?}"
    );

    let missing = StdioAdapter::spawn("hyperreactor-no-such-device", &[] as &[String], 0);
    assert!(matches!(missing, Err(SpawnError::Io(_))), "{missing:?}");
}

#[test]
fn a_failed_start_reports_the_estop_reason_and_the_diagnostics() {
    let options = StdioOptions {
        hello_timeout: Duration::from_secs(20),
        ..StdioOptions::default()
    };
    let error = StdioAdapter::spawn_with(
        node(),
        &[fixture(), "--fail-start".to_owned()],
        options,
        0,
    )
    .expect_err("the device refuses to start");
    let SpawnError::Closed(detail) = error else {
        panic!("expected a closed device, got {error:?}");
    };
    assert!(detail.contains("exited with code 1"), "{detail}");
    assert!(
        detail.contains("estop: startup failed: no page"),
        "{detail}"
    );
    assert!(detail.contains("stderr: fatal: cannot open page"), "{detail}");
}

#[test]
fn a_device_that_never_answers_hello_is_gone_when_spawn_returns() {
    let heartbeat = std::env::temp_dir().join(format!(
        "hr-adapter-heartbeat-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    ));
    let _ = std::fs::remove_file(&heartbeat);
    let options = StdioOptions {
        hello_timeout: Duration::from_secs(5),
        ..StdioOptions::default()
    };
    let started = Instant::now();
    let silent = StdioAdapter::spawn_with(
        node(),
        &[
            fixture(),
            "--ignore-hello".to_owned(),
            "--heartbeat".to_owned(),
            heartbeat.to_string_lossy().into_owned(),
        ],
        options,
        0,
    );
    assert!(
        matches!(silent, Err(SpawnError::HelloTimeout(_))),
        "{silent:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "spawn waited {:?}",
        started.elapsed()
    );
    // The failed start killed the device: its heartbeat no longer moves.
    let first = std::fs::read_to_string(&heartbeat).expect("the device ran");
    std::thread::sleep(Duration::from_millis(300));
    let second = std::fs::read_to_string(&heartbeat).expect("the heartbeat file stays");
    assert_eq!(first, second, "the device is still running");
    let _ = std::fs::remove_file(&heartbeat);
}

/// Whether a helper that was given `marker` is gone. On Windows the helper
/// holds the marker without sharing it, so opening it again only succeeds
/// after the helper is gone. On Unix no process carries the marker path in
/// its command line anymore.
#[cfg(windows)]
fn helper_released(marker: &std::path::Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(marker)
        .is_ok()
}

/// Linux: look for the marker path as an argument in the process table.
/// Zombies have an empty command line and do not match.
#[cfg(target_os = "linux")]
fn helper_alive(marker: &std::path::Path) -> bool {
    let path = marker.to_string_lossy();
    let table = std::fs::read_dir("/proc").expect("the process table is readable");
    for entry in table.flatten() {
        let name = entry.file_name();
        if !name
            .to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit())
        {
            continue;
        }
        if let Ok(cmdline) = std::fs::read(entry.path().join("cmdline"))
            && cmdline
                .split(|&byte| byte == 0)
                .any(|arg| arg == path.as_bytes())
        {
            return true;
        }
    }
    false
}

/// Other Unix (macOS): `pgrep -f` matches the full command line of every
/// process. Exit 0 means one still carries the marker path; exit 1 (no
/// match) means it is released. Any other status, or a missing `pgrep`, is
/// a failed observation and must not read as released.
#[cfg(all(unix, not(target_os = "linux")))]
fn helper_alive(marker: &std::path::Path) -> bool {
    let path = marker.to_string_lossy();
    let mut pattern = String::with_capacity(path.len() + 8);
    for ch in path.chars() {
        if matches!(
            ch,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    let status = std::process::Command::new("pgrep")
        .arg("-f")
        .arg(&pattern)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("pgrep is available on this Unix");
    match status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!("pgrep could not check the helper process: {status:?}"),
    }
}

#[cfg(unix)]
fn helper_released(marker: &std::path::Path) -> bool {
    !helper_alive(marker)
}

#[cfg(any(windows, unix))]
#[test]
fn descendants_started_before_hello_leave_with_the_device() {
    use std::fs;
    // The helper keeps the marker and both output pipes open. It never reads
    // the adapter's stdin, so closing that pipe cannot make this test pass.
    let peer = Harness::start(&[]);
    for mode in ["shutdown", "exit", "fail"] {
        let marker = std::env::temp_dir().join(format!(
            "hr-echo-helper-{}-{}-{mode}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let mut args = vec![fixture(), "--linger-file".into(), marker.to_string_lossy().into_owned()];
        if mode == "fail" { args.push("--fail-start".into()); }
        let result = StdioAdapter::spawn(node(), &args, 0);
        if mode == "fail" {
            assert!(matches!(result, Err(SpawnError::Closed(_))), "{result:?}");
        } else {
            let adapter = result.unwrap();
            assert!(
                marker.is_file() && !helper_released(&marker),
                "helper did not retain the marker"
            );
            if mode == "exit" {
                // The reader must drain the last response before publishing
                // Closed, without requiring an explicit shutdown from us.
                let scene = adapter.send(DeviceRequest::Scene, 0);
                let exit = adapter.send(DeviceRequest::Eval {
                    expr: "exit-after-flush".into(), args: vec![],
                }, 1);
                let limit = Instant::now() + Duration::from_secs(3);
                while !adapter.is_closed() && Instant::now() < limit {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(adapter.is_closed(), "helper kept the dead device session open");
                let messages = adapter.poll();
                assert!(matches!(response(&messages, scene).body, ResponseBody::Scene(_)));
                assert!(matches!(response(&messages, exit).body, ResponseBody::Failed(_)));
                let terminal: Vec<_> = messages.iter().filter_map(|message| match message {
                    DeviceMessage::Response(r) => Some(Some(r.ticket)),
                    DeviceMessage::Closed { .. } => Some(None),
                    _ => None,
                }).collect();
                assert_eq!(terminal, [Some(scene), Some(exit), None]);
            }
            adapter.shutdown();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !helper_released(&marker) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let released = helper_released(&marker);
        let contents = fs::read_to_string(&marker).unwrap();
        let _ = fs::remove_file(&marker);
        assert!(released, "helper still owns its marker after device exit, mode={mode}");
        assert_eq!(contents, "ready", "helper survived until its own timer, mode={mode}");
        // This independent session has the very same executable name.
        let scene = peer.send(DeviceRequest::Scene);
        let seen = peer.wait(|messages| answered(messages, scene));
        assert!(matches!(response(&seen, scene).body, ResponseBody::Scene(_)));
    }
    peer.adapter.shutdown();
}

#[cfg(any(windows, unix))]
#[test]
fn shutdown_timeout_kills_the_device_group_and_its_helpers() {
    use std::fs;
    // A device that ignores the goodbye stays alive with its pipes and its
    // helper. Only shutdown_timeout ends it, and that must take the helper
    // with it.
    let marker = std::env::temp_dir().join(format!(
        "hr-echo-stall-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let options = StdioOptions {
        shutdown_timeout: Duration::from_millis(300),
        ..StdioOptions::default()
    };
    let args = vec![
        fixture(),
        "--linger-file".into(),
        marker.to_string_lossy().into_owned(),
        "--ignore-bye".into(),
    ];
    let adapter =
        StdioAdapter::spawn_with(node(), &args, options, 0).expect("the fake adapter starts");
    assert!(
        marker.is_file() && !helper_released(&marker),
        "helper did not retain the marker"
    );
    let started = Instant::now();
    adapter.shutdown();
    let waited = started.elapsed();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !helper_released(&marker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let released = helper_released(&marker);
    let contents = fs::read_to_string(&marker).unwrap();
    let _ = fs::remove_file(&marker);
    assert!(
        waited >= Duration::from_millis(250),
        "shutdown did not wait for the device: {waited:?}"
    );
    assert!(released, "helper survived the shutdown timeout");
    assert_eq!(contents, "ready", "helper survived until its own timer");
    assert!(adapter.is_closed());
}

#[cfg(any(windows, unix))]
#[test]
fn a_hello_timeout_takes_the_device_group_and_its_helpers_with_it() {
    use std::fs;
    // The device starts a helper and then never answers hello. The failed
    // start must not leave the helper, which holds the pipes, behind.
    let marker = std::env::temp_dir().join(format!(
        "hr-echo-hello-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let options = StdioOptions {
        hello_timeout: Duration::from_millis(400),
        ..StdioOptions::default()
    };
    let args = vec![
        fixture(),
        "--linger-file".into(),
        marker.to_string_lossy().into_owned(),
        "--ignore-hello".into(),
    ];
    let started = Instant::now();
    let result = StdioAdapter::spawn_with(node(), &args, options, 0);
    assert!(
        matches!(result, Err(SpawnError::HelloTimeout(_))),
        "{result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "spawn waited {:?}",
        started.elapsed()
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !helper_released(&marker) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let released = helper_released(&marker);
    let contents = fs::read_to_string(&marker).unwrap();
    let _ = fs::remove_file(&marker);
    assert!(released, "helper survived the hello timeout");
    assert_eq!(contents, "ready", "helper survived until its own timer");
}

#[test]
fn stderr_is_forwarded_across_invalid_utf8_and_long_lines() {
    let h = Harness::start(&[]);
    let lines: Vec<Vec<u8>> = vec![
        b"first plain".to_vec(),
        vec![0xff, 0xfe, b'b', b'a', b'd'],
        b"third plain".to_vec(),
        vec![b'x'; 20_000],
        vec![0x80, b'l', b'a', b's', b't'],
    ];
    let ticket = h.eval("stderr", vec![json!(lines)]);
    let seen = h.wait(|seen| answered(seen, ticket) && stderr_logs(seen).len() >= 5);
    let logs = stderr_logs(&seen);
    assert_eq!(logs.len(), 5, "{logs:?}");
    assert_eq!(logs[0], "[stderr] first plain");
    // Bytes that are not UTF-8 become replacement characters; the line is
    // still forwarded.
    assert_eq!(logs[1], "[stderr] \u{fffd}\u{fffd}bad");
    assert_eq!(logs[2], "[stderr] third plain");
    assert!(logs[3].starts_with(&format!("[stderr] {}", "x".repeat(16 * 1024))));
    assert!(logs[3].ends_with("[truncated to 16384 bytes]"));
    assert_eq!(logs[4], "[stderr] \u{fffd}last");
    assert_eq!(h.adapter.stderr_truncated(), 1);

    // The forwarding thread is still alive.
    let again = h.eval("stderr", vec![json!(vec![b"after the bad line".to_vec()])]);
    let seen = h.wait(|seen| answered(seen, again) && stderr_logs(seen).len() >= 6);
    assert_eq!(stderr_logs(&seen)[5], "[stderr] after the bad line");
    assert_eq!(h.adapter.stderr_truncated(), 1);
    h.adapter.shutdown();
}
