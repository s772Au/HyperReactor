//! Synthetic playback subtraction through a real, advisory-only Trigger.
//! No sound device, remote provider or voice-control command is involved.
//! Append "--latest" to drive a slow model with cumulative audio.
mod latest;
mod probe;

use hyperreactor_kernel::{
    Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, Protocol, RenewMode, SourceKind, TargetKind,
            ToolSearch,
        },
    },
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::RecordingDevice},
    media::audio::CapturedAudio,
    obs::EventKind,
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::json;
use std::{
    sync::{Arc, mpsc::TryRecvError},
    time::{Duration, Instant},
};

const FEED: u32 = 0;
const MAX_AGE_MS: u64 = 800;
const CHANNEL: &str = "residual";

struct Sink<T>(T);
impl<T: ModelTransport> ModelTransport for Sink<T> {
    fn capabilities(&self, _: &str, _: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities {
            audio: true,
            ..ModelCapabilities::text_only()
        })
    }

    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.0.stream_into(req, cancel, sink);
    }
}

fn trigger() -> TriggerConfig {
    let mut t = TriggerConfig::default();
    t.source.kind = SourceKind::External;
    t.source.external = Some(ExternalSpec {
        channel: CHANNEL.into(),
    });
    t.target.kind = TargetKind::Llm;
    t.inference.protocol = Protocol::Functions;
    t.inference.provider = Some("local".into());
    t.inference.model = Some("recording-sink".into());
    t.inference.tool_search = ToolSearch::Off;
    t.input.tools.core = false;
    t.input.blocks = vec![BlockSpec {
        kind: BlockKind::Audio,
        source: Some("program:17.residual".into()),
        params: [("min_media_items".into(), json!(1))].into_iter().collect(),
        max_age_ms: Some(MAX_AGE_MS),
        ..Default::default()
    }];
    t.limits.max_fires = Some(8);
    t.limits.expires_at_us = Some(60_000_000);
    t.lifecycle.renew_mode = RenewMode::Auto;
    t.context.follow = false;
    t
}

fn main() {
    if std::env::args_os().skip(1).any(|v| v == "--latest") {
        latest::run();
        return;
    }
    let clock = Arc::new(ManualClock::new(1_000_000));
    let device = Arc::new(RecordingDevice::default());
    let log = ScriptedTransport::repeating(vec![
        Step::Event(TransportEvent::TextDelta("received".into())),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]);
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    deps.model = Some(Arc::new(Sink(log.clone())));
    let mut host = Host::new(HostConfig::default(), deps);
    host.step(clock.now());
    let rights = Rights::FIRE | Rights::INFERENCE | Rights::COMMIT;
    let owner = host
        .register(0, Ring::Reactor, rights, Arc::new(trigger()), clock.now())
        .unwrap();

    // "overlap" and "late" control the fixture only. The producer sees
    // residual samples and a capture timestamp, never the expected decision.
    for (overlap, late) in [
        (true, false),
        (false, false),
        (false, false),
        (true, true),
        (true, false),
    ] {
        let start = clock.now();
        let samples = probe::replay(overlap);
        let audio = CapturedAudio::from_f32(16000, 1, &samples).unwrap();
        clock.advance(audio.duration_us());
        // Exact silence is useful for this idealized fixture only. Real
        // residuals may include the speaker even with no near talker.
        if audio.samples().iter().any(|&s| s != 0) {
            host.stage_captured_audio_for(owner, &audio, FEED, start)
                .unwrap();
        } else {
            host.staged_for_mut(owner).unwrap().remove(FEED);
        }
        if late {
            clock.set(start + MAX_AGE_MS * 1000 + 1);
        }
        let before = log.requests().len();
        let (fired, receipts) = host.deliver_with_model_text(
            Event::ExternalChannel {
                channel: CHANNEL.into(),
            },
            clock.now(),
        );
        assert_eq!((fired, receipts.len()), (1, 1));
        let receipt = &receipts[0];
        assert_eq!(receipt.source, owner);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.rounds().is_empty() {
            host.step(clock.advance(100));
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_micros(100));
        }

        let requests = log.requests();
        if overlap && !late {
            assert_eq!(requests.len(), before + 1);
            let content = requests[before].input.last().unwrap()["content"]
                .as_array()
                .unwrap();
            let clips: Vec<_> = content
                .iter()
                .filter(|part| part["type"] == "input_audio")
                .map(|part| part["audio_url"].as_str().unwrap())
                .collect();
            assert_eq!(clips, [audio.data_url()]);
            assert_eq!(
                receipt.result.try_recv().unwrap().as_deref(),
                Ok("received")
            );
        } else {
            assert_eq!(requests.len(), before);
            assert_eq!(receipt.result.try_recv(), Err(TryRecvError::Disconnected));
            assert!(
                host.bus()
                    .snapshot(0)
                    .iter()
                    .any(|e| e.round == Some(receipt.round.get())
                        && e.kind == EventKind::RoundAborted)
            );
        }
    }
    host.shutdown();
    assert!(device.acts().is_empty());
    println!("2 received, 2 missing, 1 stale, 0 device actions");
}

#[test]
fn residual_rounds() {
    main();
}
