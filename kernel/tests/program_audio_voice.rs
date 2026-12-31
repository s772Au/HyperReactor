//! Integration regressions for `ProgramCtx::stage_audio` and
//! `ProgramCtx::voice_indication` (trusted local ASR / audio-filter seam).

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, ProgramRef, RenewMode, SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramError, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    media::audio::{CapturedAudio, decode_wav},
    obs::EventKind,
    programs::{Limits, Policy},
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport, TransportEvent,
    },
    triggers::Event,
    voice::{VoiceAckKind, VoiceGate},
};
use serde_json::json;
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_000_000;

fn sample_audio() -> CapturedAudio {
    let samples: [i16; 4] = [120, -240, 360, -480];
    let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    decode_wav(&wav).expect("valid canonical pcm16 wav")
}

#[derive(Default)]
struct CapturingAudioTransport {
    requests: Mutex<Vec<ModelRequest>>,
}

impl ModelTransport for CapturingAudioTransport {
    fn route_ok(&self, _provider: &str, _model: &str) -> Result<(), String> {
        Ok(())
    }

    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities::all())
    }

    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        self.requests.lock().unwrap().push(req);
        let _ = sink.send(TransportEvent::TextDelta("ok".to_owned()));
        let _ = sink.send(TransportEvent::Completed { usage: None });
        cancel.acknowledge();
    }
}

fn audio_llm_config(channel: &str, audio_source: &str) -> TriggerConfig {
    let mut cfg = TriggerConfig::default();
    cfg.source.kind = SourceKind::External;
    cfg.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    cfg.target.kind = TargetKind::Llm;
    cfg.lifecycle.renew_mode = RenewMode::Auto;
    cfg.limits.expires_at_us = Some(u64::MAX / 2);
    cfg.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: "transcribe audio".to_owned(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Audio,
            source: Some(audio_source.to_owned()),
            ..Default::default()
        },
    ];
    cfg
}

fn register_program_trigger(
    host: &mut Host,
    slot: usize,
    program_id: u64,
    function: &str,
    channel: &str,
    rights: Rights,
) -> Handle {
    let mut cfg = TriggerConfig::default();
    cfg.source.kind = SourceKind::External;
    cfg.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    cfg.target.kind = TargetKind::Program;
    cfg.target.program = Some(ProgramRef {
        id: program_id,
        version: None,
        function: function.to_owned(),
    });
    cfg.target.policy = hyperreactor_kernel::contract::config::Policy::Ordered;
    cfg.lifecycle.renew_mode = RenewMode::Auto;
    cfg.limits.expires_at_us = Some(u64::MAX / 2);
    host.register(slot, Ring::Reactor, rights, Arc::new(cfg), NOW)
        .expect("program trigger registers")
}

fn make_host(
    voice_enabled: bool,
    registry: ProgramRegistry,
) -> (Host, Arc<ManualClock>, Arc<CapturingAudioTransport>) {
    let transport = Arc::new(CapturingAudioTransport::default());
    let mut config = HostConfig::from_json_str(
        &json!({
            "model": {"kind": "script", "path": "unused.json", "model": "audio-model", "provider": "audio-local"},
            "kernel": {"slots": 16, "admission": {"base_rpm": 60, "hard_rpm": 120, "voice_rpm": 30, "concurrency": 16, "voice_slots": 4}},
            "voice": {"enabled": voice_enabled, "channel": "voice-in"},
            "tools": {"enabled": false}
        })
        .to_string(),
    )
    .expect("valid HostConfig");
    config.tools.enabled = false;
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut deps = HostDeps::new(device);
    deps.programs = registry;
    deps.model = Some(transport.clone() as Arc<dyn ModelTransport + Send + Sync>);
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let host = Host::new(config, deps);
    (host, clock, transport)
}

#[test]
fn program_stage_audio_scopes_by_declared_source_and_harness_read_acl() {
    let stage_result = Arc::new(Mutex::new(None));
    let log = stage_result.clone();
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            17,
            Limits {
                concurrency: 2.try_into().unwrap(),
                pending_per_trigger: 4.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "filter".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                // Bad timestamps fail closed before staging anything.
                let bad_zero = ctx.stage_audio(sample_audio(), 1, 0);
                let bad_future = ctx.stage_audio(sample_audio(), 1, NOW + 90_000_000);
                let ok = ctx.stage_audio(sample_audio(), 1, NOW + 500);
                *log.lock().unwrap() = Some((bad_zero, bad_future, ok));
                ctx.reply(json!({"ok": true}));
                Ok(())
            })),
        }),
    );

    let (mut host, clock, _transport) = make_host(false, registry);
    host.step(clock.advance(1_000));

    let producer = register_program_trigger(&mut host, 0, 17, "filter", "audio-prod", Rights::ALL);
    let granted_sub = host
        .register(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(audio_llm_config("sub-ok", "program:17.filter")),
            NOW,
        )
        .unwrap();
    let denied_sub = host
        .register(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(audio_llm_config("sub-denied", "program:17.filter")),
            NOW,
        )
        .unwrap();
    let other_source_sub = host
        .register(
            3,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(audio_llm_config("sub-other", "program:99.other")),
            NOW,
        )
        .unwrap();

    // Explicit Harness read grant on producer for `granted_sub` and `other_source_sub`.
    // `denied_sub` lacks read permission even though its block names `program:17.filter`.
    host.allow_root(granted_sub, producer, "read")
        .expect("grant read for granted_sub");
    host.allow_root(other_source_sub, producer, "read")
        .expect("grant read for other_source_sub");

    host.deliver(
        Event::ExternalChannel {
            channel: "audio-prod".to_owned(),
        },
        clock.advance(1_000),
    );
    let outcome = {
        let mut res = None;
        for _ in 0..400 {
            host.step(clock.advance(1_000));
            if let Some(val) = stage_result.lock().unwrap().take() {
                res = Some(val);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        res.expect("producer program ran")
    };
    assert!(matches!(outcome.0, Err(ProgramError::Refused(_))), "zero timestamp refused");
    assert!(matches!(outcome.1, Err(ProgramError::Refused(_))), "future timestamp refused");
    assert_eq!(outcome.2, Ok(1), "only the one authorized matching Audio block receives the chunk");

    let expected_url = sample_audio().data_url();
    let granted_staged = host.staged_for_mut(granted_sub).unwrap().get(1).unwrap().clone();
    assert_eq!(
        granted_staged.sample,
        hyperreactor_kernel::host::assembly::PreparedSample::Audio(vec![expected_url.clone()])
    );
    assert_eq!(granted_staged.prepared_us, NOW + 500);
    assert!(host.staged_for_mut(denied_sub).unwrap().get(1).is_none());
    assert!(host.staged_for_mut(other_source_sub).unwrap().get(1).is_none());
    assert!(
        host.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.kind == EventKind::Other("program.audio_staged".to_owned()) && e.data["staged"] == json!(1))
    );

    // Triggering `sub-ok` delivers the canonical WAVE audio to the model transport.
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "sub-ok".to_owned(),
            },
            clock.advance(1_000),
        ),
        1
    );
    for _ in 0..50 {
        host.step(clock.advance(1_000));
        if !_transport.requests.lock().unwrap().is_empty() && host.rounds().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let requests = _transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let body = serde_json::to_value(&requests[0].input).unwrap().to_string();
    assert!(body.contains(&expected_url), "model input must include program-staged canonical WAVE");

    // Without Rights::SIGNAL, staging audio is refused cleanly.
    let mut reg2 = ProgramRegistry::new();
    let log2 = Arc::new(Mutex::new(None));
    let log2_inner = log2.clone();
    reg2.install(
        ProgramSpec::new(
            18,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "filter".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                *log2_inner.lock().unwrap() = Some(ctx.stage_audio(sample_audio(), 1, NOW + 10));
                Ok(())
            })),
        }),
    );
    let (mut host2, clock2, _) = make_host(false, reg2);
    host2.step(clock2.advance(1_000));
    let _no_sig = register_program_trigger(
        &mut host2,
        0,
        18,
        "filter",
        "no-sig",
        Rights::RUN | Rights::RENEW | Rights::FIRE | Rights::COMMIT,
    );
    host2.deliver(
        Event::ExternalChannel {
            channel: "no-sig".to_owned(),
        },
        clock2.advance(1_000),
    );
    let res = {
        let mut r = None;
        for _ in 0..400 {
            host2.step(clock2.advance(1_000));
            if let Some(v) = log2.lock().unwrap().take() {
                r = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        r.expect("no-sig program ran")
    };
    assert!(matches!(res, Err(ProgramError::Refused(_))), "missing SIGNAL must refuse stage_audio: {res:?}");
}

#[test]
fn program_voice_indication_drives_voice_rounds_and_requires_signal() {
    let acks = Arc::new(Mutex::new(None));
    let log = acks.clone();
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            21,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "asr".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let gate = VoiceGate::local();
                let q = gate.query(1, 100, "open settings", Some(0.95), NOW + 500).unwrap();
                let q_ack = ctx.voice_indication(q);
                let stop = gate.stop(2, 101, Some("user_abort"), NOW + 600).unwrap();
                let stop_ack = ctx.voice_indication(stop);
                *log.lock().unwrap() = Some((q_ack, stop_ack));
                Ok(())
            })),
        }),
    );

    let (mut host, clock, _transport) = make_host(true, registry);
    // Register voice consumer Trigger matching host config.voice.channel = "voice-in"
    let mut voice_cfg = TriggerConfig::default();
    voice_cfg.source.kind = SourceKind::External;
    voice_cfg.source.external = Some(ExternalSpec {
        channel: "voice-in".to_owned(),
    });
    voice_cfg.target.kind = TargetKind::Llm;
    voice_cfg.lifecycle.renew_mode = RenewMode::Auto;
    voice_cfg.limits.expires_at_us = Some(u64::MAX / 2);
    voice_cfg.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Voice;
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(voice_cfg), NOW)
        .expect("voice trigger registers");

    let _asr = register_program_trigger(&mut host, 1, 21, "asr", "asr-in", Rights::ALL);
    host.deliver(
        Event::ExternalChannel {
            channel: "asr-in".to_owned(),
        },
        clock.advance(1_000),
    );
    let (q_ack, stop_ack) = {
        let mut out = None;
        for _ in 0..400 {
            host.step(clock.advance(1_000));
            if let Some(v) = acks.lock().unwrap().take() {
                out = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        out.expect("ASR program ran")
    };
    let q_ack = q_ack.expect("query voice indication accepted");
    assert_eq!(q_ack.kind, VoiceAckKind::Accepted);
    assert!(q_ack.round.is_some());
    let stop_ack = stop_ack.expect("stop voice indication accepted");
    assert_eq!(stop_ack.kind, VoiceAckKind::Stopped);
    assert!(host.is_estopped());

    // Without Rights::SIGNAL, voice_indication refuses query and stop without estopping.
    let no_sig_ack = Arc::new(Mutex::new(None));
    let no_sig_log = no_sig_ack.clone();
    let mut reg2 = ProgramRegistry::new();
    reg2.install(
        ProgramSpec::new(
            22,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "asr".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let gate = VoiceGate::local();
                let q = ctx.voice_indication(gate.query(1, 1, "denied", None, NOW).unwrap());
                let s = ctx.voice_indication(gate.stop(2, 2, None, NOW).unwrap());
                *no_sig_log.lock().unwrap() = Some((q, s));
                Ok(())
            })),
        }),
    );
    let (mut host2, clock2, _) = make_host(true, reg2);
    let _no_sig = register_program_trigger(
        &mut host2,
        0,
        22,
        "asr",
        "asr-denied",
        Rights::RUN | Rights::RENEW | Rights::FIRE | Rights::COMMIT,
    );
    host2.deliver(
        Event::ExternalChannel {
            channel: "asr-denied".to_owned(),
        },
        clock2.advance(1_000),
    );
    let (q_res, s_res) = {
        let mut out = None;
        for _ in 0..400 {
            host2.step(clock2.advance(1_000));
            if let Some(v) = no_sig_ack.lock().unwrap().take() {
                out = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        out.expect("no-signal ASR program ran")
    };
    assert!(matches!(q_res, Err(ProgramError::Refused(_))));
    assert!(matches!(s_res, Err(ProgramError::Refused(_))));
    assert!(!host2.is_estopped());
}

#[test]
fn program_audio_and_final_voice_share_one_formal_model_request() {
    let result = Arc::new(Mutex::new(None));
    let log = result.clone();
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            40,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "filter".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let staged = ctx.stage_audio(sample_audio(), 1, NOW + 500);
                let gate = VoiceGate::local();
                let voice = gate
                    .query_final(1, 400, "打开设置", Some(0.95), NOW + 600)
                    .unwrap();
                let ack = ctx.voice_indication(voice);
                *log.lock().unwrap() = Some((staged, ack));
                Ok(())
            })),
        }),
    );

    let (mut host, clock, transport) = make_host(true, registry);
    host.step(clock.advance(1_000));

    let mut voice_cfg = audio_llm_config("voice-in", "program:40.filter");
    voice_cfg.limits.budget.rpm_class =
        hyperreactor_kernel::contract::config::RpmClass::Voice;
    let voice = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(voice_cfg), NOW)
        .expect("voice/audio trigger registers");
    let producer = register_program_trigger(&mut host, 1, 40, "filter", "audio-prod", Rights::ALL);
    host.allow_root(voice, producer, "read")
        .expect("voice trigger can read the program audio feed");
    host.deliver(
        Event::ExternalChannel {
            channel: "audio-prod".to_owned(),
        },
        clock.advance(1_000),
    );

    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while result.lock().unwrap().is_none() || host.rounds().len() != 0 {
        host.step(clock.advance(1_000));
        assert!(std::time::Instant::now() < until, "cross-modal program did not settle");
        std::thread::yield_now();
    }
    let (staged, ack) = result.lock().unwrap().take().expect("program completed");
    assert_eq!(staged, Ok(1), "audio must reach the voice trigger before Query");
    let ack = ack.expect("voice indication must return an authoritative ack");
    assert_eq!(ack.kind, VoiceAckKind::Accepted);
    assert!(!host.is_estopped());

    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "one voice Query produces one model request");
    let content: Vec<_> = requests[0]
        .input
        .iter()
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .collect();
    let audio_urls: Vec<_> = content
        .iter()
        .filter(|part| part["type"] == "input_audio")
        .filter_map(|part| part["audio_url"].as_str())
        .collect();
    let expected_url = sample_audio().data_url();
    assert_eq!(audio_urls, [expected_url.as_str()], "request retained staged audio");
    let voice_payload = content
        .iter()
        .filter(|part| part["type"] == "input_text")
        .filter_map(|part| part["text"].as_str())
        .find_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .expect("voice query data item is present");
    assert_eq!(voice_payload["voice_query"]["text"], "打开设置");
    assert_eq!(voice_payload["voice_query"]["utterance_id"], 400);
    host.shutdown();
}

fn fresh_frame(captured_us: u64, scene_epoch: u64) -> hyperreactor_kernel::media::frame::StoredFrame {
    let (width, height) = (32u32, 32u32);
    hyperreactor_kernel::media::frame::StoredFrame {
        id: 1,
        width,
        height,
        pixels: vec![128u8; width as usize * height as usize * 4],
        encoded: false,
        captured_us,
        sequence: 1,
        scene: scene_epoch,
        geometry: hyperreactor_kernel::roi::Roi::new(0, 0, width, height).unwrap(),
    }
}

fn voice_llm_config(channel: &str) -> TriggerConfig {
    let mut cfg = TriggerConfig::default();
    cfg.source.kind = SourceKind::External;
    cfg.source.external = Some(ExternalSpec {
        channel: channel.to_owned(),
    });
    cfg.target.kind = TargetKind::Llm;
    cfg.lifecycle.renew_mode = RenewMode::Auto;
    cfg.limits.expires_at_us = Some(u64::MAX / 2);
    cfg.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Voice;
    cfg
}

#[test]
fn program_voice_indication_blocks_stale_scene_without_consuming_seq_and_keeps_stop_failsafe() {
    use std::sync::mpsc;

    let (read_tx, read_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);
    let results = Arc::new(Mutex::new(None));
    let log = results.clone();

    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            31,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "asr".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                // Taint this round by reading a live frame from scene epoch 1.
                assert!(ctx.latest_frame().is_some(), "program reads initial frame");
                let _ = read_tx.send(());
                resume_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("host advances scene and resumes program");

                let gate = VoiceGate::local();
                let q = ctx.voice_indication(
                    gate.query(1, 200, "SECRET_STALE_QUERY", Some(0.9), NOW + 2_000)
                        .unwrap(),
                );
                let qf = ctx.voice_indication(
                    gate.query_final(1, 201, "SECRET_STALE_FINAL", Some(0.9), NOW + 2_100)
                        .unwrap(),
                );
                let redir = ctx.voice_indication(
                    gate.redirect(1, 202, &[999], NOW + 2_200).unwrap(),
                );
                let stop = ctx.voice_indication(
                    gate.stop(1, 203, Some("emergency_after_scene_move"), NOW + 2_300)
                        .unwrap(),
                );
                *log.lock().unwrap() = Some((q, qf, redir, stop));
                Ok(())
            })),
        }),
    );

    let transport = Arc::new(CapturingAudioTransport::default());
    let mut config = HostConfig::from_json_str(
        &json!({
            "model": {"kind": "script", "path": "unused.json", "model": "audio-model", "provider": "audio-local"},
            "kernel": {"slots": 16, "admission": {"base_rpm": 60, "hard_rpm": 120, "voice_rpm": 30, "concurrency": 16, "voice_slots": 4}},
            "voice": {"enabled": true, "channel": "voice-in"},
            "tools": {"enabled": false}
        })
        .to_string(),
    )
    .expect("valid HostConfig");
    config.tools.enabled = false;
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/scene-1", 1, 1)));
    let mut deps = HostDeps::new(device.clone());
    deps.programs = registry;
    deps.model = Some(transport.clone() as Arc<dyn ModelTransport + Send + Sync>);
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    host.step(clock.advance(1_000));
    host.frames().publish(Arc::new(fresh_frame(NOW + 1_000, 1)));

    let _voice = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(voice_llm_config("voice-in")), NOW)
        .expect("voice trigger registers");
    let _asr = register_program_trigger(&mut host, 1, 31, "asr", "asr-in", Rights::ALL);
    host.deliver(
        Event::ExternalChannel {
            channel: "asr-in".to_owned(),
        },
        clock.advance(1_000),
    );

    // Wait until the program has read the scene-1 frame, then move to scene 2.
    let mut seen_read = false;
    for _ in 0..400 {
        host.step(clock.advance(1_000));
        if read_rx.try_recv().is_ok() {
            seen_read = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(seen_read, "program read frame before scene change");
    device.set_scene(scene("https://example.com/scene-2", 2, 1));
    device.push(hyperreactor_kernel::adapter::DeviceMessage::Event(
        hyperreactor_kernel::adapter::Event {
            kind: hyperreactor_kernel::adapter::EventKind::Scene,
            epoch: Some(2),
            revision: Some(1),
            data: json!({
                "type": "event",
                "kind": "scene",
                "epoch": 2,
                "revision": 1,
                "url": "https://example.com/scene-2",
                "title": "Scene 2",
                "foreground": true,
                "visible": true,
                "viewport": {"w": 800, "h": 600, "dpr": 1.0}
            }),
        },
    ));
    for _ in 0..100 {
        host.step(clock.advance(1_000));
        if host.scene().epoch == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(host.scene().epoch, 2);

    // Before releasing the program, confirm direct seq 1 is still free.
    resume_tx.send(()).unwrap();
    let (q, qf, redir, stop) = {
        let mut out = None;
        for _ in 0..400 {
            host.step(clock.advance(1_000));
            if let Some(v) = results.lock().unwrap().take() {
                out = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        out.expect("ASR program completed")
    };
    assert_eq!(q, Err(ProgramError::Refused("stale_frame_evidence".to_owned())));
    assert_eq!(qf, Err(ProgramError::Refused("stale_frame_evidence".to_owned())));
    assert_eq!(redir, Err(ProgramError::Refused("stale_frame_evidence".to_owned())));
    let stop_ack = stop.expect("fail-safe Stop still succeeds on stale frame evidence");
    assert_eq!(stop_ack.kind, VoiceAckKind::Stopped);
    assert!(host.is_estopped());
    assert!(transport.requests.lock().unwrap().is_empty(), "stale voice query never reaches model");

    let events = host.bus().snapshot(0);
    let refusals: Vec<_> = events
        .iter()
        .filter(|e| {
            e.kind == EventKind::Other("intent.refused".to_owned())
                && e.data["op"] == json!("voice_indication")
                && e.data["reason"] == json!("stale_frame_evidence")
        })
        .collect();
    assert_eq!(refusals.len(), 3, "Query, QueryFinal, and Redirect each emit intent.refused");
    let bus_dump = serde_json::to_string(&events).unwrap();
    assert!(!bus_dump.contains("SECRET_STALE_QUERY"));
    assert!(!bus_dump.contains("SECRET_STALE_FINAL"));
}

#[test]
fn program_voice_indication_expired_frame_evidence_does_not_consume_seq() {
    use std::sync::mpsc;

    let (read_tx, read_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let resume_rx = Mutex::new(resume_rx);
    let result = Arc::new(Mutex::new(None));
    let log = result.clone();

    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            32,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "asr".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                assert!(ctx.latest_frame().is_some());
                let _ = read_tx.send(());
                resume_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("host expires frame evidence and resumes program");
                let gate = VoiceGate::local();
                let res = ctx.voice_indication(
                    gate.query(1, 300, "expired frame query", Some(0.8), NOW + 2_000_000)
                        .unwrap(),
                );
                *log.lock().unwrap() = Some(res);
                Ok(())
            })),
        }),
    );

    let (mut host, clock, transport) = make_host(true, registry);
    host.step(clock.advance(1_000));
    host.frames().publish(Arc::new(fresh_frame(NOW + 1_000, 1)));
    let _voice = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(voice_llm_config("voice-in")), NOW)
        .unwrap();
    let _asr = register_program_trigger(&mut host, 1, 32, "asr", "asr-in", Rights::ALL);
    host.deliver(
        Event::ExternalChannel {
            channel: "asr-in".to_owned(),
        },
        clock.advance(1_000),
    );
    let mut seen_read = false;
    for _ in 0..400 {
        host.step(clock.advance(1_000));
        if read_rx.try_recv().is_ok() {
            seen_read = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(seen_read);
    // Advance past the default 1000ms latest-frame evidence window.
    host.step(clock.advance(2_000_000));
    resume_tx.send(()).unwrap();
    let res = {
        let mut out = None;
        for _ in 0..400 {
            host.step(clock.advance(1_000));
            if let Some(v) = result.lock().unwrap().take() {
                out = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        out.expect("ASR program completed")
    };
    assert_eq!(res, Err(ProgramError::Refused("stale_frame_evidence".to_owned())));
    assert!(transport.requests.lock().unwrap().is_empty());

    // Confirm seq 1 was never consumed by the refused call.
    let gate = VoiceGate::local();
    let fresh_ack = host.voice_indication(
        gate.query(1, 301, "fresh query", Some(0.95), clock.advance(1_000))
            .unwrap(),
        clock.advance(0),
    );
    assert_eq!(fresh_ack.kind, VoiceAckKind::Accepted, "seq 1 remains usable after refusal");
}

#[test]
fn program_stage_audio_respects_stop_latch_stopped_readers_and_stale_evidence() {
    use std::sync::mpsc;

    // 1. Stopped subscriber is excluded while live authorized subscriber still receives audio.
    let stage_out = Arc::new(Mutex::new(None));
    let log = stage_out.clone();
    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            33,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "filter".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                *log.lock().unwrap() = Some(ctx.stage_audio(sample_audio(), 1, NOW + 500));
                Ok(())
            })),
        }),
    );
    let (mut host, clock, _) = make_host(true, registry);
    host.step(clock.advance(1_000));
    let producer = register_program_trigger(&mut host, 0, 33, "filter", "audio-prod", Rights::ALL);
    let live_sub = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(audio_llm_config("sub-live", "program:33.filter")), NOW)
        .unwrap();
    let stopped_sub = host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(audio_llm_config("sub-stopped", "program:33.filter")), NOW)
        .unwrap();
    host.allow_root(live_sub, producer, "read").unwrap();
    host.allow_root(stopped_sub, producer, "read").unwrap();
    host.retire_group(&[stopped_sub]).unwrap();

    host.deliver(Event::ExternalChannel { channel: "audio-prod".to_owned() }, clock.advance(1_000));
    let res = {
        let mut out = None;
        for _ in 0..400 {
            host.step(clock.advance(1_000));
            if let Some(v) = stage_out.lock().unwrap().take() {
                out = Some(v);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        out.expect("filter ran")
    };
    assert_eq!(res, Ok(1), "stopped subscriber must not receive fresh staged audio");
    assert!(host.staged_for_mut(live_sub).unwrap().get(1).is_some());
    assert!(host.staged_for_mut(stopped_sub).is_none_or(|s| s.get(1).is_none()));

    // 2. Pending voice_stop latch refuses stage_audio even before Host::step consumes it.
    let (ready_tx, ready_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let go_rx = Mutex::new(go_rx);
    let latch_out = Arc::new(Mutex::new(None));
    let latch_log = latch_out.clone();
    let mut reg2 = ProgramRegistry::new();
    reg2.install(
        ProgramSpec::new(
            34,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "filter".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let _ = ready_tx.send(());
                go_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("host latches stop and resumes filter");
                *latch_log.lock().unwrap() = Some(ctx.stage_audio(sample_audio(), 1, NOW + 500));
                Ok(())
            })),
        }),
    );
    let (mut host2, clock2, _) = make_host(true, reg2);
    host2.step(clock2.advance(1_000));
    let prod2 = register_program_trigger(&mut host2, 0, 34, "filter", "audio-prod2", Rights::ALL);
    let sub2 = host2
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(audio_llm_config("sub2", "program:34.filter")), NOW)
        .unwrap();
    host2.allow_root(sub2, prod2, "read").unwrap();
    host2.deliver(Event::ExternalChannel { channel: "audio-prod2".to_owned() }, clock2.advance(1_000));
    let mut started = false;
    for _ in 0..400 {
        host2.step(clock2.advance(1_000));
        if ready_rx.try_recv().is_ok() {
            started = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(started);
    // Latch stop cross-thread without consuming it on the Host yet.
    assert!(host2.voice_control_handle().request_stop());
    go_tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let latch_res = loop {
        host2.step(clock2.advance(1_000));
        if let Some(v) = latch_out.lock().unwrap().take() {
            break v;
        }
        assert!(std::time::Instant::now() < deadline, "filter did not complete after stop latch");
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert!(
        matches!(latch_res, Err(ProgramError::Refused(_)) | Err(ProgramError::Cancelled)),
        "stop latch must block stage_audio: {latch_res:?}"
    );
    assert!(host2.staged_for_mut(sub2).unwrap().get(1).is_none());
    assert!(
        !host2
            .bus()
            .snapshot(0)
            .iter()
            .any(|e| e.kind == EventKind::Other("program.audio_staged".to_owned()))
    );

    // 3. Stale frame evidence refuses stage_audio with intent.refused(stale_frame_evidence).
    let (ev_ready_tx, ev_ready_rx) = mpsc::channel();
    let (ev_go_tx, ev_go_rx) = mpsc::channel();
    let ev_go_rx = Mutex::new(ev_go_rx);
    let ev_out = Arc::new(Mutex::new(None));
    let ev_log = ev_out.clone();
    let mut reg3 = ProgramRegistry::new();
    reg3.install(
        ProgramSpec::new(
            35,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "filter".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                assert!(ctx.latest_frame().is_some());
                let _ = ev_ready_tx.send(());
                ev_go_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("host expires frame evidence and resumes filter");
                *ev_log.lock().unwrap() = Some(ctx.stage_audio(sample_audio(), 1, NOW + 500));
                Ok(())
            })),
        }),
    );
    let (mut host3, clock3, _) = make_host(true, reg3);
    host3.step(clock3.advance(1_000));
    host3.frames().publish(Arc::new(fresh_frame(NOW + 1_000, 1)));
    let prod3 = register_program_trigger(&mut host3, 0, 35, "filter", "audio-prod3", Rights::ALL);
    let sub3 = host3
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(audio_llm_config("sub3", "program:35.filter")), NOW)
        .unwrap();
    host3.allow_root(sub3, prod3, "read").unwrap();
    host3.deliver(Event::ExternalChannel { channel: "audio-prod3".to_owned() }, clock3.advance(1_000));
    let mut read3 = false;
    for _ in 0..400 {
        host3.step(clock3.advance(1_000));
        if ev_ready_rx.try_recv().is_ok() {
            read3 = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(read3);
    host3.step(clock3.advance(2_000_000));
    ev_go_tx.send(()).unwrap();
    let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let ev_res = loop {
        host3.step(clock3.advance(1_000));
        if let Some(v) = ev_out.lock().unwrap().take() {
            break v;
        }
        assert!(std::time::Instant::now() < deadline3, "filter3 did not finish");
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(ev_res, Err(ProgramError::Refused("stale_frame_evidence".to_owned())));
    assert!(host3.staged_for_mut(sub3).unwrap().get(1).is_none());
    assert!(
        host3
            .bus()
            .snapshot(0)
            .iter()
            .any(|e| {
                e.kind == EventKind::Other("intent.refused".to_owned())
                    && e.data["op"] == json!("stage_audio")
                    && e.data["reason"] == json!("stale_frame_evidence")
            }),
        "stale stage_audio must emit intent.refused"
    );
}

#[derive(Default)]
struct SpyRunnerState {
    polled: u32,
    cancelled: Vec<String>,
}

struct SpyRunner {
    id: u64,
    state: Arc<Mutex<SpyRunnerState>>,
    on_poll: Option<Box<dyn FnMut(&mut Host, u64) + Send>>,
}

impl hyperreactor_kernel::host::program::ProgramRunner for SpyRunner {
    fn programs(&self) -> Vec<u64> {
        vec![self.id]
    }

    fn poll(&mut self, host: &mut Host, now: u64) {
        self.state.lock().unwrap().polled += 1;
        if let Some(f) = self.on_poll.as_mut() {
            f(host, now);
        }
    }

    fn cancel_all(&mut self, _host: &mut Host, reason: &str) {
        self.state.lock().unwrap().cancelled.push(reason.to_owned());
    }

    fn busy(&self) -> bool {
        false
    }

    fn shutdown(&mut self, _host: &mut Host) {}
}

#[test]
fn host_drive_voice_stop_during_runner_loop_cancels_all_runners_and_skips_later_poll() {
    // Path A: voice_stop latch arrives during runner 1's poll -> checkpoint fires before runner 2.
    let s1 = Arc::new(Mutex::new(SpyRunnerState::default()));
    let s2 = Arc::new(Mutex::new(SpyRunnerState::default()));
    let mut config = HostConfig::from_json_str(
        &json!({
            "model": {"kind": "script", "path": "unused.json", "model": "audio-model", "provider": "audio-local"},
            "kernel": {"slots": 8, "admission": {"base_rpm": 60, "hard_rpm": 120, "voice_rpm": 30, "concurrency": 8, "voice_slots": 2}},
            "voice": {"enabled": true, "channel": "voice-in"},
            "tools": {"enabled": false}
        })
        .to_string(),
    )
    .expect("valid HostConfig");
    config.tools.enabled = false;
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/a", 1, 1))));
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    deps.runners.push(Box::new(SpyRunner {
        id: 901,
        state: s1.clone(),
        on_poll: Some(Box::new(|host, _now| {
            assert!(host.voice_control_handle().request_stop());
        })),
    }));
    deps.runners.push(Box::new(SpyRunner {
        id: 902,
        state: s2.clone(),
        on_poll: None,
    }));
    let mut host = Host::new(config, deps);
    host.step(clock.advance(1_000));
    assert!(host.is_estopped(), "voice stop latch must estop host");
    assert_eq!(s1.lock().unwrap().polled, 1, "runner 1 ran once");
    assert_eq!(s2.lock().unwrap().polled, 0, "runner 2 must not be polled after voice stop");
    assert_eq!(s1.lock().unwrap().cancelled, vec!["voice_stop".to_owned()]);
    assert_eq!(s2.lock().unwrap().cancelled, vec!["voice_stop".to_owned()]);

    // Path B: runner 1 triggers estop directly inside poll (matching ProgramCtx::voice_indication(Stop)).
    let t1 = Arc::new(Mutex::new(SpyRunnerState::default()));
    let t2 = Arc::new(Mutex::new(SpyRunnerState::default()));
    let mut config2 = HostConfig::from_json_str(
        &json!({
            "model": {"kind": "script", "path": "unused.json", "model": "audio-model", "provider": "audio-local"},
            "kernel": {"slots": 8, "admission": {"base_rpm": 60, "hard_rpm": 120, "voice_rpm": 30, "concurrency": 8, "voice_slots": 2}},
            "voice": {"enabled": true, "channel": "voice-in"},
            "tools": {"enabled": false}
        })
        .to_string(),
    )
    .expect("valid HostConfig");
    config2.tools.enabled = false;
    let mut deps2 = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/b", 1, 1))));
    let clock2 = Arc::new(ManualClock::new(NOW));
    deps2.clock = clock2.clone();
    deps2.runners.push(Box::new(SpyRunner {
        id: 903,
        state: t1.clone(),
        on_poll: Some(Box::new(|host, _now| {
            host.estop("voice_stop");
        })),
    }));
    deps2.runners.push(Box::new(SpyRunner {
        id: 904,
        state: t2.clone(),
        on_poll: None,
    }));
    let mut host2 = Host::new(config2, deps2);
    host2.step(clock2.advance(1_000));
    assert!(host2.is_estopped());
    assert_eq!(t1.lock().unwrap().polled, 1, "runner 1 ran once");
    assert_eq!(t2.lock().unwrap().polled, 0, "runner 2 must not be polled after estop inside runner 1");
    assert_eq!(t1.lock().unwrap().cancelled, vec!["voice_stop".to_owned()]);
    assert_eq!(t2.lock().unwrap().cancelled, vec!["voice_stop".to_owned()]);
}

#[test]
fn voice_stop_pending_refuses_non_stop_indication_and_candidate_publish() {
    use hyperreactor_kernel::host::program::{VisionObservation, VisionSpace};
    use std::sync::mpsc;

    let (ready_tx, ready_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel();
    let go_rx = Mutex::new(go_rx);
    let out = Arc::new(Mutex::new(None));
    let log = out.clone();

    let mut registry = ProgramRegistry::new();
    registry.install(
        ProgramSpec::new(
            36,
            Limits {
                concurrency: 1.try_into().unwrap(),
                pending_per_trigger: 2.try_into().unwrap(),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .entry(EntrySpec {
            name: "guard".to_owned(),
            access: Access::Concurrent(1.try_into().unwrap()),
            default: Policy::Ordered,
            rights: Rights::ALL,
            body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let _ = ready_tx.send(());
                go_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("host latches stop and resumes guard");
                let gate = VoiceGate::local();
                let q = ctx.voice_indication(gate.query(1, 1, "blocked", Some(0.9), NOW + 100).unwrap());
                let pub_res = ctx.publish_candidates(VisionObservation {
                    captured_us: NOW + 100,
                    scene: 1,
                    roi: None,
                    space: VisionSpace::Css,
                    items: Vec::new(),
                });
                *log.lock().unwrap() = Some((q, pub_res));
                Ok(())
            })),
        }),
    );

    let mut config = HostConfig::from_json_str(
        &json!({
            "model": {"kind": "script", "path": "unused.json", "model": "audio-model", "provider": "audio-local"},
            "kernel": {"slots": 8, "admission": {"base_rpm": 60, "hard_rpm": 120, "voice_rpm": 30, "concurrency": 8, "voice_slots": 2}},
            "voice": {"enabled": true, "channel": "voice-in"},
            "tools": {"enabled": true}
        })
        .to_string(),
    )
    .expect("valid HostConfig");
    config.tools.enabled = true;
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(scene("https://example.com/v", 1, 1))));
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    host.step(clock.advance(1_000));
    let _t = register_program_trigger(&mut host, 0, 36, "guard", "guard-in", Rights::ALL);
    host.deliver(
        Event::ExternalChannel {
            channel: "guard-in".to_owned(),
        },
        clock.advance(1_000),
    );
    let mut started = false;
    for _ in 0..400 {
        host.step(clock.advance(1_000));
        if ready_rx.try_recv().is_ok() {
            started = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(started);
    // Latch stop cross-thread without letting Host::step consume it yet.
    assert!(host.voice_control_handle().request_stop());
    go_tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let (q_res, pub_res) = loop {
        host.step(clock.advance(1_000));
        if let Some(v) = out.lock().unwrap().take() {
            break v;
        }
        assert!(std::time::Instant::now() < deadline, "guard did not finish after stop latch");
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert!(host.is_estopped());
    assert!(
        matches!(q_res, Err(ProgramError::Refused(_)) | Err(ProgramError::Cancelled)),
        "pending voice_stop must refuse non-Stop indication: {q_res:?}"
    );
    assert!(
        matches!(pub_res, Err(ProgramError::Refused(_)) | Err(ProgramError::Cancelled)),
        "pending voice_stop must refuse candidate publish: {pub_res:?}"
    );
}
