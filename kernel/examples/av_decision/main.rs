//! Exercise a local policy through formal Trigger assembly and device receipts.
//! Run with --scripted for a self-contained lifecycle check or --stdio for the
//! synthetic audiovisual judge in research/duplex. No desktop device is opened.

mod sensor;

use hyperreactor_kernel::{
    Rights, Ring,
    adapter::ActOp,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, FeedSpec, FeedWindow, LatestWindow, Protocol,
            RenewMode, SourceKind, TargetKind, ToolSearch,
        },
    },
    host::{Host, HostDeps, ManualClock, config::HostConfig, testing::RecordingDevice},
    obs::EventKind,
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport, TransportEvent,
    },
    triggers::Event,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    io::{self, BufRead, Read, Write},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(5);
const AUDIO_AGE_MS: u64 = 160;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Hold,
    Left,
    Right,
}

impl Decision {
    fn x(self) -> Option<u32> {
        match self {
            Self::Hold => None,
            Self::Left => Some(10),
            Self::Right => Some(22),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Finish {
    OnTime,
    Late,
    Cancel,
}

struct Request {
    model: ModelRequest,
    cancel: CancelToken,
    sink: EventSink,
}

struct PolicyTransport(mpsc::SyncSender<Request>);

impl ModelTransport for PolicyTransport {
    fn capabilities(&self, _: &str, _: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities::all())
    }

    fn stream_into(&self, model: ModelRequest, cancel: CancelToken, sink: EventSink) {
        // The judge owns the waiting side. Never block the Host on input.
        if let Err(error) = self.0.try_send(Request {
            model,
            cancel,
            sink,
        }) {
            let req = match error {
                mpsc::TrySendError::Full(req) | mpsc::TrySendError::Disconnected(req) => req,
            };
            req.sink.send(TransportEvent::Failed {
                error: "judge unavailable".into(),
            });
        }
    }
}

fn trigger() -> TriggerConfig {
    let mut t = TriggerConfig::default();
    t.source.kind = SourceKind::External;
    t.source.external = Some(ExternalSpec {
        channel: "window".into(),
    });
    t.target.kind = TargetKind::Llm;
    t.inference.protocol = Protocol::Functions;
    t.inference.provider = Some("local".into());
    t.inference.model = Some("motion-cue".into());
    t.inference.tool_search = ToolSearch::Off;
    t.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Video,
            source: Some("feed:11".into()),
            params: [("min_media_items".into(), json!(1))].into_iter().collect(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Audio,
            source: Some("program:17.cue".into()),
            params: [("min_media_items".into(), json!(1))].into_iter().collect(),
            max_age_ms: Some(AUDIO_AGE_MS),
            ..Default::default()
        },
    ];
    t.capture.feeds = vec![FeedSpec {
        id: 11,
        window: FeedWindow {
            latest: Some(LatestWindow {
                count: 6,
                max_age_ms: 250,
            }),
            ..Default::default()
        },
        ..Default::default()
    }];
    t.input.tools.core = false;
    t.input.tools.tail = vec!["move".into()];
    t.limits.max_fires = Some(32);
    t.limits.expires_at_us = Some(60_000_000);
    t.lifecycle.renew_mode = RenewMode::Auto;
    t.context.follow = false;
    t
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    id: usize,
    action: Decision,
}

fn exchange(id: usize, frames: &[&str], sound: &str) -> Decision {
    println!("{}", json!({"id": id, "frames": frames, "audio": sound}));
    io::stdout().flush().unwrap();
    let mut line = String::new();
    io::stdin()
        .lock()
        .take(256)
        .read_line(&mut line)
        .expect("judge input");
    assert!(line.ends_with('\n'), "missing or oversized judge response");
    let reply: Reply = serde_json::from_str(&line).expect("one decision");
    assert_eq!(id, reply.id, "response for another request");
    reply.action
}

fn drive(host: &mut Host, clock: &ManualClock, ready: impl Fn(&Host) -> bool) {
    let end = Instant::now() + LIMIT;
    loop {
        host.step(clock.now());
        if ready(host) {
            return;
        }
        assert!(Instant::now() < end, "disposable Host stalled");
        clock.set(clock.now() + 100);
        std::thread::sleep(Duration::from_micros(100));
    }
}

struct Rig {
    host: Host,
    clock: Arc<ManualClock>,
    device: Arc<RecordingDevice>,
    owner: hyperreactor_kernel::Handle,
    receive: mpsc::Receiver<Request>,
}

fn base_rights() -> Rights {
    Rights::FIRE | Rights::CAPTURE | Rights::INFERENCE | Rights::HID | Rights::COMMIT
}

impl Rig {
    fn new(rights: Rights) -> Self {
        Self::with_trigger(rights, trigger())
    }

    fn with_trigger(rights: Rights, config: TriggerConfig) -> Self {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let device = Arc::new(RecordingDevice::default());
        let (send, receive) = mpsc::sync_channel(1);
        let mut deps = HostDeps::new(device.clone());
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(PolicyTransport(send)));
        let mut host = Host::new(HostConfig::default(), deps);
        drive(&mut host, &clock, |h| h.scene().observed);
        let owner = host
            .register(0, Ring::Reactor, rights, Arc::new(config), clock.now())
            .unwrap();
        Self {
            host,
            clock,
            device,
            owner,
            receive,
        }
    }

    fn fire(&mut self, samples: &[(i32, u32)]) -> u64 {
        self.fire_with(samples, [true, true])
    }

    fn fire_with(&mut self, samples: &[(i32, u32)], present: [bool; 2]) -> u64 {
        let start = self.clock.now() + 1_000_000;
        let now = start + samples.len() as u64 * sensor::STEP_US;
        self.clock.set(now);
        let generation = self.host.scene().generation;
        let staged = self.host.staged_for_mut(self.owner).unwrap();
        for (block, include) in sensor::window(samples, generation, start)
            .into_iter()
            .zip(present)
        {
            if include {
                staged.install(block);
            } else {
                staged.remove(block.feed);
            }
        }
        assert_eq!(
            self.host.deliver(
                Event::ExternalChannel {
                    channel: "window".into()
                },
                now
            ),
            1
        );
        start
    }
}

fn check(external: bool) {
    use Decision::*;
    use Finish::*;

    // Cases and labels stay with the judge. Only the final media is shown.
    let cases: &[(&[(i32, u32)], Decision, Finish)] = &[
        (&[(15, 500)], Hold, OnTime),
        (&[(15, 500), (17, 0)], Right, OnTime),
        (&[(15, 1000), (17, 0)], Left, OnTime),
        (&[(12, 500), (14, 0), (13, 0)], Left, OnTime),
        (&[(12, 500), (14, 0), (13, 1500)], Hold, OnTime),
        (&[(15, 500), (17, 1500), (16, 0), (14, 0)], Hold, OnTime),
        (
            &[(14, 500), (15, 0), (13, 1000), (11, 0), (12, 0)],
            Left,
            OnTime,
        ),
        (
            &[(10, 0), (11, 0), (13, 1000), (15, 0), (13, 0), (11, 0)],
            Right,
            OnTime,
        ),
        (&[(15, 500), (14, 0), (14, 0)], Hold, OnTime),
        (&[(15, 500), (17, 0)], Right, Late),
        (&[(15, 500), (17, 0)], Right, Cancel),
    ];

    let mut rig = Rig::new(base_rights() | Rights::VIEW);
    let mut applied = 0;

    for (id, &(samples, expected, finish)) in cases.iter().enumerate() {
        let start = rig.fire(samples);
        let Rig {
            host,
            device,
            clock,
            owner,
            receive,
        } = &mut rig;
        let request = receive.recv_timeout(LIMIT).expect("assembled model window");
        let round = host
            .rounds()
            .iter()
            .find(|round| round.source == *owner)
            .unwrap();
        let deadline = start + AUDIO_AGE_MS * 1000;
        let round_id = round.id.get();
        assert_eq!(round.evidence_deadline_us, Some(deadline));
        let parts = request.model.input.last().unwrap()["content"]
            .as_array()
            .unwrap();
        let urls = |field: &str| {
            parts
                .iter()
                .filter_map(|part| part[field].as_str())
                .collect::<Vec<_>>()
        };
        let frames = urls("image_url");
        let audio = urls("audio_url");
        assert_eq!((frames.len(), audio.len()), (samples.len(), 1));
        let decision = if external {
            exchange(id, &frames, audio[0])
        } else {
            expected
        };
        assert_eq!(decision, expected, "motion cue {id}");

        if finish == Late {
            // The audio has expired, although every screen is still valid.
            clock.set(deadline + 1);
        } else if finish == Cancel {
            host.estop("synthetic interruption");
            assert!(request.cancel.is_cancelled());
        }
        if let Some(x) = decision.x() {
            let sent = request.sink.send(TransportEvent::FunctionArgsDone {
                call_id: format!("move-{id}"),
                name: "move".into(),
                arguments: json!({"x": x, "y": 8, "restore": false}).to_string(),
            });
            assert!(sent || finish == Cancel);
        }
        request.sink.send(TransportEvent::Completed { usage: None });
        drive(host, clock, |h| {
            h.rounds().is_empty() && h.llm_rounds().is_empty()
        });
        let events = host.bus().snapshot(0);
        let observed = |kind| {
            events.iter().find(|event| {
                event.round == Some(round_id) && event.trigger == Some(*owner) && event.kind == kind
            })
        };
        if finish == Late {
            let rejected = observed(EventKind::EffectRejected).expect("late move refused");
            assert!(
                rejected.data["reason"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("stale before dispatch"))
            );
        }
        if finish == Cancel {
            assert!(observed(EventKind::RoundAborted).is_some());
            assert_eq!(host.estop_reason(), Some("synthetic interruption"));
        } else {
            assert!(observed(EventKind::RoundCommitted).is_some());
        }
        if let Some(x) = expected.x().filter(|_| finish == OnTime) {
            applied += 1;
            assert!(observed(EventKind::EffectApplied).is_some());
            let actions = device.acts();
            let action = actions.last().expect("motion delivered");
            assert_eq!(action.op, ActOp::Move);
            let point = action.at.unwrap();
            assert_eq!((point.x, point.y), (f64::from(x), 8.0));
        }
        assert_eq!(
            device.acts().len(),
            applied,
            "unexpected dispatch in case {id}"
        );
        assert_eq!(host.bridge().stats().applied, applied as u64);
    }

    let host = &mut rig.host;
    let events = host.bus().snapshot(0);
    let count = |kind| events.iter().filter(|event| event.kind == kind).count();
    assert_eq!(count(EventKind::EffectApplied), applied);
    assert_eq!(count(EventKind::EffectRejected), 1);
    assert_eq!(count(EventKind::RoundAborted), 1);
    assert!(host.is_estopped());
    host.shutdown();
    eprintln!(
        "{} windows, {applied} applied, one expired and one interrupted",
        cases.len()
    );
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--scripted") => check(false),
        Some("--stdio") => check(true),
        _ => panic!("expected --scripted or --stdio"),
    }
}

#[test]
fn synthetic_windows_respect_deadlines_and_interruption() {
    check(false);
}

#[test]
fn incomplete_windows_never_reach_the_policy() {
    for (present, block) in [([true, false], 1), ([false, true], 0)] {
        let mut rig = Rig::new(base_rights() | Rights::VIEW);
        // Even a fresh sample from a previous window must not fill a gap.
        let generation = rig.host.scene().generation;
        let start = rig.clock.now() + 1_000_000;
        let [image, audio] = sensor::window(&[(12, 750)], generation, start);
        let missing = if present[0] { audio.feed } else { image.feed };
        let mut sibling = audio.clone();
        sibling.feed = 47;
        let staged = rig.host.staged_for_mut(rig.owner).unwrap();
        staged.install(image);
        staged.install(audio);
        staged.install(sibling.clone());
        rig.fire_with(&[(15, 500), (17, 0)], present);
        let staged = rig.host.staged_for_mut(rig.owner).unwrap();
        assert!(staged.get(missing).is_none());
        assert_eq!(staged.get(sibling.feed), Some(&sibling));
        assert!(
            rig.receive.try_recv().is_err(),
            "sent incomplete window {present:?}"
        );
        drive(&mut rig.host, &rig.clock, |h| h.rounds().is_empty());
        assert!(rig.receive.try_recv().is_err());
        assert!(rig.device.acts().is_empty());
        let events = rig.host.bus().snapshot(0);
        assert!(
            events.iter().any(|event| {
                event.kind == EventKind::FrameMissing
                    && event.data["block"] == block
                    && event.data["required"] == 1
                    && event.data["available"] == 0
            }),
            "missing diagnostic for block {block}"
        );
        assert!(events.iter().any(|e| e.kind == EventKind::RoundAborted));
        // This refusal is local to one round. A complete window can still proceed.
        rig.fire(&[(15, 500), (17, 0)]);
        let next = rig
            .receive
            .recv_timeout(LIMIT)
            .expect("next complete window");
        let staged = rig.host.staged_for_mut(rig.owner).unwrap();
        assert_eq!(staged.get(sibling.feed), Some(&sibling));
        assert!(next.sink.send(TransportEvent::Completed { usage: None }));
        drive(&mut rig.host, &rig.clock, |h| h.rounds().is_empty());
        rig.host.shutdown();
    }
}

#[test]
fn repeated_video_references_cannot_inflate_a_frame_minimum() {
    let mut config = trigger();
    let mut second = config.input.blocks[0].clone();
    second.params.insert("min_media_items".into(), json!(2));
    config.input.blocks.push(second);
    let mut rig = Rig::with_trigger(base_rights() | Rights::VIEW, config);
    rig.fire(&[(15, 500)]);
    assert!(rig.receive.try_recv().is_err());
    assert!(rig.host.bus().snapshot(0).iter().any(|event| {
        event.kind == EventKind::FrameMissing
            && event.data["feed"] == 11
            && event.data["block"] == 2
            && event.data["required"] == 2
            && event.data["available"] == 1
    }));
    rig.fire(&[(15, 500), (15, 0)]);
    let request = rig.receive.recv_timeout(LIMIT).expect("two frame slots");
    assert!(request.sink.send(TransportEvent::Completed { usage: None }));
    drive(&mut rig.host, &rig.clock, |h| h.rounds().is_empty());
    assert!(rig.device.acts().is_empty());
    rig.host.shutdown();
}

#[test]
fn invalid_media_minima_are_configuration_errors() {
    use hyperreactor_kernel::contract::validate;
    for block in [0, 1] {
        for value in [
            json!(0),
            json!(-1),
            json!(4294967296_u64),
            json!("1"),
            json!(1.5),
            json!(true),
            json!(null),
        ] {
            let mut config = trigger();
            config.input.blocks[block]
                .params
                .insert("min_media_items".into(), value);
            let errors = validate(&config).unwrap_err();
            assert!(
                errors
                    .iter()
                    .any(|e| e.path == format!("input.blocks[{block}].params.min_media_items"))
            );
        }
    }
}

#[test]
fn a_view_grant_is_required_even_for_staged_pictures() {
    let mut rig = Rig::new(base_rights());
    rig.fire(&[(15, 500), (17, 0)]);
    drive(&mut rig.host, &rig.clock, |h| h.rounds().is_empty());
    assert!(rig.receive.try_recv().is_err());
    assert!(rig.device.acts().is_empty());
    let events = rig.host.bus().snapshot(0);
    assert!(events.iter().any(
        |event| event.kind == EventKind::FrameMissing && event.data["reason"] == "view revoked"
    ));
    assert!(
        events
            .iter()
            .any(|event| event.kind == EventKind::RoundAborted)
    );
    rig.host.shutdown();
}
