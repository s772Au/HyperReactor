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

