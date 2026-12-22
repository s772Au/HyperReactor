//! Integration check for late image encoding, independent of external APIs.
//! Gate the first HTTP lane before serialization, replace the live feed, then
//! inspect both real HTTP request bodies, including the committed prefix.
use hyperreactor_kernel::{
    Rights, Ring,
    contract::config::Protocol,
    host::{
        Host, HostDeps, ManualClock,
        assembly::PreparedImage,
        config::HostConfig,
        testing::{RecordingDevice, perf},
    },
    media::frame::Annotation,
    transport::{
        HttpBackend, HttpFailure, HttpRequest, HttpTransport, ModelCapabilities, ModelRoute,
        ModelRouter, ProviderConfig,
    },
    triggers::Event,
};
use serde_json::Value;
use std::{
    io::{Cursor, Read},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(15);
const NOW: u64 = 1_000_000;
const OLD: &str = "data:image/jpeg;base64,AQIDBAUG";
const NEW: &str = "url:新图/\"quoted\"\\end";

struct Recorder(mpsc::Sender<Value>);
impl HttpBackend for Recorder {
    fn open(&self, request: &HttpRequest) -> Result<Box<dyn Read + 'static>, HttpFailure> {
        self.0
            .send(serde_json::from_str(&request.body).unwrap())
            .unwrap();
        let done = b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n";
        Ok(Box::new(Cursor::new(done)))
    }
    fn direct_connect_us(&self) -> Option<u64> {
        Some(18_000)
    }
    fn interrupt(&self) {}
}

fn image(url: &str, label: &str) -> PreparedImage {
    PreparedImage {
        url: url.into(),
        width: 32,
        height: 32,
        captured_us: NOW,
        pinned: false,
        annotations: vec![Annotation {
            kind: "overlay".into(),
            label: label.into(),
            bbox: None,
            clickable: false,
        }],
    }
}

fn drive_until(host: &mut Host, ready: impl Fn(&Host) -> bool) {
    let deadline = Instant::now() + WAIT;
    let stop = host.stop_handle();
    while !ready(host) {
        let seen = stop.generation();
        host.step(NOW);
        if ready(host) {
            break;
        }
        assert!(Instant::now() < deadline, "host did not settle");
        stop.wait(Some(Duration::from_millis(2)), seen);
    }
}

fn urls_and_labels(request: &Value) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    for item in request["input"].as_array().unwrap() {
        let Some(parts) = item["content"].as_array() else {
            continue;
        };
        for (i, part) in parts.iter().enumerate() {
            if part["type"] == "input_image" {
                let note = parts[i + 1]["text"].as_str().expect("annotation");
                found.push((part["image_url"].as_str().unwrap(), note));
            }
        }
    }
    found
}

#[test]
fn http_round_keeps_surviving_snapshot_and_commits_annotations_in_order() {
    let (posts, bodies) = mpsc::channel();
    let (go, gate) = mpsc::channel();
    let gate = Mutex::new(Some(gate));
    let provider = ProviderConfig {
        name: "record".into(),
        endpoint: "offline".into(),
        ..ProviderConfig::deepseek_official()
    };
    let http = HttpTransport::with_backend(
        provider.clone(),
        "offline",
        Arc::new(move || {
            if let Some(first) = gate.lock().unwrap().take() {
                first
                    .recv_timeout(WAIT)
                    .expect("the host must return before HTTP encoding");
            }
            Box::new(Recorder(posts.clone()))
        }),
    );
    let router = ModelRouter::new(vec![ModelRoute::new(
        provider,
        ModelCapabilities::all(),
        Arc::new(http),
    )]);
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(router));
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let mut trigger = perf::model_trigger(
        None,
        "test",
        Protocol::Functions,
        "model",
        vec![perf::latest_feed(0)],
        1,
        "look",
    );
    trigger.inference.provider = Some("record".into());
    trigger.context.follow = true;
    trigger.capture.budget.max_bytes = Some((2 * OLD.len()) as u64);
    let handle = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW)
        .unwrap();
    let event = || Event::ExternalChannel {
        channel: "test".into(),
    };
    let settled = |h: &Host| h.rounds().is_empty() && h.llm_rounds().is_empty();

    host.staged_for_mut(handle)
        .unwrap()
        .install(perf::staged_block(
            vec![
                image("drop-me", "discarded"),
                image(OLD, "first-copy"),
                image(OLD, "second-copy"),
            ],
            NOW,
        ));
    assert_eq!(host.deliver(event(), NOW), 1);
    host.staged_for_mut(handle)
        .unwrap()
        .install(perf::staged_block(vec![image(NEW, "replacement")], NOW));
    go.send(()).unwrap();
    drive_until(&mut host, settled);
    let first = bodies.recv_timeout(WAIT).unwrap();
    let before = urls_and_labels(&first);
    assert_eq!(before.len(), 2);
    assert_eq!([before[0].0, before[1].0], [OLD, OLD]);
    assert!(before[0].1.contains("first-copy"));
    assert!(before[1].1.contains("second-copy"));
    assert!(!first.to_string().contains("discarded"));

    assert_eq!(host.deliver(event(), NOW), 1);
    drive_until(&mut host, settled);
    let second = bodies.recv_timeout(WAIT).unwrap();
    let after = urls_and_labels(&second);
    assert_eq!(after.len(), 3);
    assert_eq!(&after[..2], before.as_slice());
    assert_eq!(after[2].0, NEW);
    assert!(after[2].1.contains("replacement"));
    assert!(bodies.try_recv().is_err());
    host.shutdown();
}

#[test]
fn direct_handshake_estimate_reaches_the_next_timing_block_only_after_warming() {
    use hyperreactor_kernel::contract::config::{BlockKind, BlockSpec};
    let (posts, bodies) = mpsc::channel();
    let provider = ProviderConfig {
        name: "record".into(),
        endpoint: "https://offline.invalid/".into(),
        ..ProviderConfig::deepseek_official()
    };
    let http = HttpTransport::with_backend(
        provider, "offline", Arc::new(move || Box::new(Recorder(posts.clone()))),
    );
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.model = Some(Arc::new(http));
    deps.clock = Arc::new(ManualClock::new(NOW));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive_until(&mut host, |h| h.scene().observed);
    let mut trigger = perf::model_trigger(None, "test", Protocol::Functions, "model", vec![], 1, "look");
    trigger.inference.provider = Some("record".into());
    trigger.input.blocks.push(BlockSpec { kind: BlockKind::Timing, ..Default::default() });
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(trigger), NOW).unwrap();
    for n in 0..=20 {
        assert_eq!(host.deliver(Event::ExternalChannel { channel: "test".into() }, NOW), 1);
        drive_until(&mut host, |h| h.rounds().is_empty() && h.llm_rounds().is_empty());
        let body = bodies.recv_timeout(WAIT).unwrap();
        assert_eq!(body["input"].to_string().contains("net_rtt_est=9000/9000us"), n == 20);
    }
    let events = host.bus().snapshot(0);
    let timeline = events.iter().find(|event|
        event.kind == hyperreactor_kernel::obs::EventKind::Other("round.timeline".to_owned())
    ).unwrap();
    assert_eq!(timeline.data["direct_connect_us"], 18_000);
    assert_eq!(timeline.data["assumed_handshake_rtts"], 2);
    assert_eq!(timeline.data["net_rtt_estimate_us"], 9_000);
    host.shutdown();
}
