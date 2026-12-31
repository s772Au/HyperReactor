//! Application-side backpressure for one short utterance. The Host targets
//! one subscription even on a shared channel. A busy sender only updates a
//! local tail, and a refused offer never becomes a deferred broadcast.
use super::*;
use hyperreactor_kernel::{Handle, contract::Status, host::ModelTextReceipt};
use std::sync::mpsc::{self, Receiver, SyncSender};

const RATE: u32 = 16_000;
const LIMIT: usize = (MAX_AGE_MS * RATE as u64 / 1_000) as usize;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Prefix {
    end: usize,
    final_chunk: bool,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Superseded(Prefix),
    Answer(Prefix, String),
}

// The active round owns a snapshot in its request. All later observations
// share one bounded PCM buffer and one pending cursor. A final marker may
// arrive without additional samples and must outrank a partial at that offset.
struct Utterance {
    owner: Handle,
    version: u64,
    scene: u64,
    start: u64,
    samples: Vec<f32>,
    active: Option<(Prefix, ModelTextReceipt)>,
    next: Option<Prefix>,
    closed: bool,
}

impl Utterance {
    fn new(host: &Host, owner: Handle, start: u64) -> Self {
        Self {
            owner,
            version: host.kernel().config_version(owner).unwrap(),
            scene: host.scene().generation,
            start,
            samples: vec![],
            active: None,
            next: None,
            closed: false,
        }
    }

    fn append(&mut self, block: &[f32], final_chunk: bool) -> Result<Option<Prefix>, &'static str> {
        if self.closed {
            return Err("already finalized");
        }
        if (block.is_empty() && (!final_chunk || self.samples.is_empty()))
            || block.len() > LIMIT - self.samples.len()
            || !block.iter().all(|v| v.is_finite())
        {
            return Err("invalid block");
        }
        self.samples.extend_from_slice(block);
        self.closed = final_chunk;
        Ok(self.next.replace(Prefix {
            end: self.samples.len(),
            final_chunk,
        }))
    }

    // Poll after stepping this dedicated host. An error ends this utterance.
    // Ignoring an old reply never rewinds a commit or cancels another round.
    fn poll(&mut self, host: &mut Host, now: u64) -> Result<Option<Outcome>, &'static str> {
        let k = host.kernel();
        if host.is_estopped()
            || host.scene().generation != self.scene
            || k.config_version(self.owner) != Some(self.version)
            || k.state(self.owner)
                .is_none_or(|v| v.status() != Status::Running)
            || !k.permits(
                self.owner,
                Rights::FIRE | Rights::INFERENCE | Rights::COMMIT,
            )
        {
            return Err("scope changed");
        }
        let age = now.checked_sub(self.start).ok_or("future capture")?;
        if age > MAX_AGE_MS * 1_000 {
            return Err("expired");
        }
        let mut ready = None;
        if let Some((prefix, receipt)) = &self.active {
            let result = match receipt.result.try_recv() {
                Err(TryRecvError::Empty) => return Ok(None),
                other => other,
            };
            ready = Some(if self.next.is_some() {
                Outcome::Superseded(*prefix)
            } else {
                Outcome::Answer(
                    *prefix,
                    result
                        .map_err(|_| "no commit")?
                        .map_err(|_| "no plain answer")?,
                )
            });
            self.active = None;
        }
        if let Some(prefix) = self.next.take() {
            let audio = CapturedAudio::from_f32(RATE, 1, &self.samples[..prefix.end])
                .map_err(|_| "invalid audio")?;
            if audio.duration_us() > age {
                return Err("future samples");
            }
            let block = audio.prepared_block(FEED, self.scene, self.start);
            let receipt = host
                .try_deliver_prepared_model_text(self.owner, self.version, CHANNEL, block, now)
                .ok_or("missing direct receipt")?;
            self.active = Some((prefix, receipt));
        }
        Ok(ready)
    }
}

// This transport withholds the committed text until the fixture explicitly
// releases a request. The app owns the timing, never the worker thread.
struct Gate(SyncSender<(ModelRequest, EventSink)>);
impl ModelTransport for Gate {
    fn stream_into(&self, request: ModelRequest, _: CancelToken, sink: EventSink) {
        if let Err(e) = self.0.try_send((request, sink)) {
            let (_, sink) = match e {
                mpsc::TrySendError::Full(v) | mpsc::TrySendError::Disconnected(v) => v,
            };
            sink.send(TransportEvent::Failed {
                error: "no free receiver".into(),
            });
        }
    }
}

struct Rig {
    host: Host,
    clock: Arc<ManualClock>,
    device: Arc<RecordingDevice>,
    wire: Receiver<(ModelRequest, EventSink)>,
    turn: Utterance,
}

impl Rig {
    fn new() -> Self {
        Self::with_config(HostConfig::default())
    }

    fn with_config(config: HostConfig) -> Self {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let device = Arc::new(RecordingDevice::default());
        let (tx, wire) = mpsc::sync_channel(1);
        let mut deps = HostDeps::new(device.clone());
        deps.clock = clock.clone();
        deps.model = Some(Arc::new(Sink(Gate(tx))));
        let mut host = Host::new(config, deps);
        let until = Instant::now() + Duration::from_secs(5);
        while !host.scene().observed {
            host.step(clock.now());
            assert!(Instant::now() < until, "no initial scene");
            std::thread::yield_now();
        }
        let owner = host
            .register(
                0,
                Ring::Reactor,
                Rights::FIRE | Rights::INFERENCE | Rights::COMMIT,
                Arc::new(trigger()),
                clock.now(),
            )
            .unwrap();
        let turn = Utterance::new(&host, owner, clock.now());
        Self {
            host,
            clock,
            device,
            wire,
            turn,
        }
    }

    fn poll(&mut self) -> Result<Option<Outcome>, &'static str> {
        self.turn.poll(&mut self.host, self.clock.now())
    }

    fn respond(&mut self, expected: &[f32], reply: Option<&str>) {
        let until = Instant::now() + Duration::from_secs(5);
        let (req, sink) = loop {
            self.host.step(self.clock.now());
            if let Ok(item) = self.wire.try_recv() {
                break item;
            }
            assert!(Instant::now() < until, "missing model request");
            std::thread::yield_now();
        };
        let urls = req
            .input
            .iter()
            .flat_map(|item| item["content"].as_array().unwrap())
            .filter(|p| p["type"] == "input_audio")
            .map(|p| p["audio_url"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            urls,
            [CapturedAudio::from_f32(RATE, 1, expected)
                .unwrap()
                .data_url()]
        );
        let kind = if let Some(answer) = reply {
            assert!(sink.send(TransportEvent::TextDelta(answer.into())));
            assert!(sink.send(TransportEvent::Completed { usage: None }));
            EventKind::RoundCommitted
        } else {
            assert!(sink.send(TransportEvent::Failed {
                error: "offline test".into()
            }));
            EventKind::RoundAborted
        };
        while !self.host.rounds().is_empty() {
            self.host.step(self.clock.now());
            assert!(Instant::now() < until, "unsettled model receipt");
            std::thread::yield_now();
        }
        let round = self.turn.active.as_ref().unwrap().1.round.get();
        assert!(self.host.bus().snapshot(0).iter().any(|e| e.kind == kind
            && e.round == Some(round)
            && e.trigger == Some(self.turn.owner)));
    }

    fn finish(mut self, rounds: usize) {
        assert_eq!(
            self.host
                .bus()
                .snapshot(0)
                .iter()
                .filter(|e| e.kind == EventKind::RoundCommitted)
                .count(),
            rounds
        );
        assert!(self.wire.try_recv().is_err());
        self.host.shutdown();
        assert!(self.device.acts().is_empty());
    }
}

pub(super) fn run() {
    let mut r = Rig::new();
    let audio = probe::replay(true);
    let block = audio.len() / 4;
    assert_eq!(block, 1280);
    let first = Prefix {
        end: block,
        final_chunk: false,
    };
    let last = Prefix {
        end: audio.len(),
        final_chunk: true,
    };
    for (i, samples) in audio.chunks_exact(block).enumerate() {
        r.clock.advance(80_000);
        let replaced = r.turn.append(samples, false).unwrap();
        assert_eq!(
            replaced,
            (i >= 2).then_some(Prefix {
                end: i * block,
                final_chunk: false
            })
        );
        assert_eq!(r.poll(), Ok(None));
    }
    assert_eq!(
        r.turn.append(&[], true),
        Ok(Some(Prefix {
            final_chunk: false,
            ..last
        }))
    );
    assert!(r.turn.append(&[0.], false).is_err());
    assert_eq!(r.poll(), Ok(None));
    r.respond(&audio[..block], Some("tentative"));
    assert_eq!(r.poll(), Ok(Some(Outcome::Superseded(first))));
    r.respond(&audio, Some("complete"));
    assert_eq!(r.poll(), Ok(Some(Outcome::Answer(last, "complete".into()))));
    assert_eq!(r.poll(), Ok(None));
    r.finish(2);
    println!("5 updates, 3 pending replacements, 1 superseded reply, 1 final answer");
}

#[test]
fn final_outranks_even_a_partial_at_the_same_offset() {
    run();
}

#[test]
fn a_shared_channel_does_not_fan_out_an_utterance() {
    for channel in [CHANNEL, "*"] {
        let mut r = Rig::new();
        let mut other = trigger();
        other.source.external.as_mut().unwrap().channel = channel.into();
        let peer = r
            .host
            .register(
                1,
                Ring::Reactor,
                Rights::FIRE | Rights::INFERENCE | Rights::COMMIT,
                Arc::new(other),
                r.clock.now(),
            )
            .unwrap();
        let samples = probe::replay(true);
        r.clock.advance(320_000);
        r.turn.append(&samples, true).unwrap();
        let outcome = r.poll();
        assert_eq!(r.host.kernel().state(peer).unwrap().fires(), 0);
        assert_eq!(outcome, Ok(None));
        r.respond(&samples, Some("complete"));
        assert_eq!(
            r.poll(),
            Ok(Some(Outcome::Answer(
                Prefix {
                    end: samples.len(),
                    final_chunk: true,
                },
                "complete".into()
            )))
        );
        assert_eq!(r.host.kernel().state(peer).unwrap().fires(), 0);
        r.finish(1);
    }
}

#[test]
fn a_busy_offer_neither_replaces_the_feed_nor_leaves_a_retry() {
    let mut r = Rig::new();
    let samples = probe::replay(true);
    let first = &samples[..1280];
    r.clock.advance(80_000);
    r.turn.append(first, false).unwrap();
    assert_eq!(r.poll(), Ok(None));
    let owner = r.turn.owner;
    let staged = |samples| {
        CapturedAudio::from_f32(RATE, 1, samples)
            .unwrap()
            .prepared_block(FEED, r.turn.scene, r.turn.start)
    };
    r.clock.advance(240_000);
    assert!(
        r.host
            .try_deliver_prepared_model_text(
                owner,
                r.turn.version,
                CHANNEL,
                staged(&samples),
                r.clock.now(),
            )
            .is_none()
    );
    assert!(!r.host.kernel().has_pending_event(owner));
    assert_eq!(
        r.host.staged_for_mut(owner).unwrap().get(FEED),
        Some(&staged(first))
    );
    r.respond(first, Some("partial"));
    r.host.step(r.clock.now());
    assert_eq!(r.host.kernel().state(owner).unwrap().fires(), 1);
    r.finish(1);
}

#[test]
fn a_waiting_stop_preempts_the_direct_offer_before_staging() {
    let mut cfg = HostConfig::default();
    cfg.voice.enabled = true;
    let mut r = Rig::with_config(cfg);
    let owner = r.turn.owner;
    r.clock.advance(320_000);
    r.turn.append(&probe::replay(true), true).unwrap();
    assert!(r.host.voice_control_handle().request_stop());
    assert!(!r.host.is_estopped());
    assert_eq!(r.poll(), Err("missing direct receipt"));
    assert!(r.host.is_estopped());
    assert_eq!(r.host.model_counters(), (0, 0));
    assert!(
        r.host
            .staged_for_mut(owner)
            .is_none_or(|inputs| inputs.get(FEED).is_none())
    );
    assert!(r.wire.try_recv().is_err());
    r.host.shutdown();
}

#[test]
fn a_stale_or_misdirected_offer_cannot_install_a_block() {
    let mut r = Rig::new();
    r.clock.advance(320_000);
    let now = r.clock.now();
    let owner = r.turn.owner;
    let version = r.turn.version;
    let scene = r.turn.scene;
    let audio = CapturedAudio::from_f32(RATE, 1, &probe::replay(true)).unwrap();
    for (expected, channel, generation, at) in [
        (version + 1, CHANNEL, scene, r.turn.start),
        (version, "not-subscribed", scene, r.turn.start),
        (version, CHANNEL, scene + 1, r.turn.start),
        (version, CHANNEL, scene, now + 1),
    ] {
        let block = audio.prepared_block(FEED, generation, at);
        assert!(
            r.host
                .try_deliver_prepared_model_text(owner, expected, channel, block, now)
                .is_none()
        );
        assert!(r.host.staged_for_mut(owner).unwrap().get(FEED).is_none());
        assert!(!r.host.kernel().has_pending_event(owner));
        assert_eq!(r.host.kernel().state(owner).unwrap().fires(), 0);
    }
    r.finish(0);
}

#[test]
fn age_includes_the_wait_for_a_busy_model() {
    let mut r = Rig::new();
    let audio = probe::replay(true);
    r.clock.advance(80_000);
    r.turn.append(&audio[..1280], false).unwrap();
    assert_eq!(r.poll(), Ok(None));
    r.clock.advance(240_000);
    r.turn.append(&audio[1280..], true).unwrap();
    r.respond(&audio[..1280], Some("old"));
    r.clock.set(r.turn.start + MAX_AGE_MS * 1000 + 1);
    assert_eq!(r.poll(), Err("expired"));
    r.finish(1);
}

#[test]
fn no_delivery_after_the_trigger_changes() {
    use hyperreactor_kernel::contract::ConfigVersion;
    let mut r = Rig::new();
    r.clock.advance(320_000);
    r.turn.append(&probe::replay(true), true).unwrap();
    let owner = r.turn.owner;
    let mut cfg = (**r.host.kernel().config(owner).unwrap()).clone();
    cfg.schedule.priority += 1;
    r.host
        .kernel_mut()
        .replace_config(
            owner,
            Arc::new(cfg),
            ConfigVersion::FIRST.next().unwrap(),
            r.clock.now(),
        )
        .unwrap();
    assert_eq!(r.poll(), Err("scope changed"));
    r.finish(0);
}

#[test]
fn a_failed_partial_cannot_starve_the_final_or_hide_its_failure() {
    let audio = probe::replay(true);
    for success in [true, false] {
        let mut r = Rig::new();
        r.clock.advance(320_000);
        r.turn.append(&audio, false).unwrap();
        assert_eq!(r.poll(), Ok(None));
        r.turn.append(&[], true).unwrap();
        r.respond(&audio, None);
        let prefix = Prefix {
            end: audio.len(),
            final_chunk: false,
        };
        assert_eq!(r.poll(), Ok(Some(Outcome::Superseded(prefix))));
        r.respond(&audio, success.then_some("final"));
        if success {
            assert_eq!(
                r.poll(),
                Ok(Some(Outcome::Answer(
                    Prefix {
                        final_chunk: true,
                        ..prefix
                    },
                    "final".into()
                )))
            );
        } else {
            assert_eq!(r.poll(), Err("no commit"));
        }
        r.finish(usize::from(success));
    }
}

#[test]
fn a_committed_reply_stays_with_its_original_scene() {
    use hyperreactor_kernel::adapter;
    let mut r = Rig::new();
    let audio = probe::replay(true);
    r.clock.advance(320_000);
    r.turn.append(&audio, true).unwrap();
    assert_eq!(r.poll(), Ok(None));
    r.respond(&audio, Some("old scene"));
    r.device
        .set_scene(hyperreactor_kernel::host::testing::scene(
            "https://example.com/next",
            2,
            1,
        ));
    r.device.push(adapter::DeviceMessage::Event(adapter::Event {
        kind: adapter::EventKind::Other("navigation".into()),
        epoch: Some(2),
        revision: Some(1),
        data: json!({"kind":"navigation"}),
    }));
    let until = Instant::now() + Duration::from_secs(5);
    while r.host.scene().generation == r.turn.scene {
        r.host.step(r.clock.now());
        assert!(Instant::now() < until, "expected a new scene");
        std::thread::yield_now();
    }
    assert_eq!(r.poll(), Err("scope changed"));
    r.finish(1);
}

#[test]
fn invalid_input_cannot_replace_the_last_complete_block() {
    let mut r = Rig::new();
    assert!(r.turn.append(&[], true).is_err());
    assert!(r.turn.append(&[f32::NAN], false).is_err());
    let audio = probe::replay(true);
    r.clock.advance(320_000);
    r.turn.append(&audio, false).unwrap();
    assert!(r.turn.append(&vec![0.; LIMIT], true).is_err());
    assert!(r.turn.append(&[], false).is_err());
    assert_eq!(r.poll(), Ok(None));
    r.respond(&audio, Some("partial"));
    assert_eq!(
        r.poll(),
        Ok(Some(Outcome::Answer(
            Prefix {
                end: audio.len(),
                final_chunk: false
            },
            "partial".into()
        )))
    );
    r.finish(1);
}
