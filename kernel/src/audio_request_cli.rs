//! Explicit offline one-shot `hr-host audio-request` operator mode (Phase125).
//!
//! Read a local WAV in bounded, frame-aligned chunks. By default, stage
//! canonical PCM16 audio for one exclusive subscriber and fire the channel.
//! With `--direct`, offer the prepared block only to the selected model
//! subscription, even on a shared channel. The request must reach an in-process
//! recording scripted transport (Completed, no tool call) before a success record
//! is printed. No model network, device adapter process, browser, mic, ASR, pacing
//! or ambient model/loop is started. This is still local-file -> formal model
//! request, not an offline diagnostic and not an ASR/transcript service.
use crate::bounded_audio_diagnostic_text as bounded;
use hyperreactor_kernel::{
    checkpoint::hex_bytes,
    contract::config::{BlockKind, SourceKind, TargetKind},
    host::{
        Clock, Host, HostDeps, MonotonicClock,
        assembly::PreparedSample,
        config::{ArchiveMode, CheckpointMode, HostConfig, ResolvedModel},
        device_bridge::NullOutput,
        registration::{GroupRegistrationError, GroupSubscriptions, StaticGroupError},
        testing::RecordingDevice,
    },
    media::audio_stream::{
        AudioFileStream, AudioStreamConfig, AudioStreamError, DEFAULT_AUDIO_STREAM_CHUNK_BYTES,
    },
    native::sha256,
    obs::{EventBus, EventKind},
    transport::{
        CancelToken, EventSink, ModelCapabilities, ModelRequest, ModelTransport, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SCHEMA: &str = "hyperreactor.kernel.audio-file-formal-request/1";
const EXIT_USAGE: i32 = 2;
const EXIT_FORMAL_FAILURE: i32 = 4;
/// One invocation is a bounded operator diagnostic-to-request bridge, not a batch/daemon.
const MAX_FORMAL_CHUNKS: u64 = 64;
const USAGE: &str = "usage: hr-host audio-request --config <host.json> --wav <local.wav> --trigger <T#> --channel <channel> [--feed N] [--max-chunk-bytes N] [--direct]";

#[derive(Debug)]
struct Options {
    config: PathBuf,
    wav: PathBuf,
    trigger: String,
    channel: String,
    feed: u32,
    max_chunk_bytes: usize,
    direct: bool,
}
#[derive(Debug)]
struct Failure {
    kind: &'static str,
    typed: String,
}
impl Failure {
    fn new(kind: &'static str, typed: impl Into<String>) -> Self {
        Self {
            kind,
            typed: bounded(typed.into()),
        }
    }
}
fn emit(out: &mut impl Write, value: &Value) -> Result<(), std::io::Error> {
    writeln!(
        out,
        "{}",
        serde_json::to_string(value).map_err(std::io::Error::other)?
    )?;
    out.flush()
}
fn parse(args: &[String]) -> Result<Option<Options>, String> {
    let mut config = None;
    let mut wav = None;
    let mut trigger = None;
    let mut channel = None;
    let mut feed = None;
    let mut bound = None;
    let mut direct = false;
    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--help" | "-h" => return Ok(None),
            "--direct" if direct => return Err("--direct may be given once".to_owned()),
            "--direct" => direct = true,
            "--config" | "--wav" | "--trigger" | "--channel" | "--feed" | "--max-chunk-bytes" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| format!("{flag} needs a value"))?;
                match flag {
                    "--config" => {
                        if config.is_some() {
                            return Err("--config may be given once".to_owned());
                        }
                        config = Some(PathBuf::from(value));
                    }
                    "--wav" => {
                        if wav.is_some() {
                            return Err("--wav may be given once".to_owned());
                        }
                        wav = Some(PathBuf::from(value));
                    }
                    "--trigger" => {
                        if trigger.is_some() {
                            return Err("--trigger may be given once".to_owned());
                        }
                        trigger = Some(value.clone());
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Err("--channel may be given once".to_owned());
                        }
                        channel = Some(value.clone());
                    }
                    "--feed" => {
                        if feed.is_some() {
                            return Err("--feed may be given once".to_owned());
                        }
                        feed = Some(
                            value
                                .parse::<u32>()
                                .map_err(|_| format!("`{value}` is not an audio block index"))?,
                        );
                    }
                    "--max-chunk-bytes" => {
                        if bound.is_some() {
                            return Err("--max-chunk-bytes may be given once".to_owned());
                        }
                        bound = Some(
                            value
                                .parse::<usize>()
                                .map_err(|_| format!("`{value}` is not a byte count"))?,
                        );
                    }
                    _ => unreachable!(),
                }
            }
            other => return Err(format!("unknown audio-request argument `{other}`")),
        }
        i += 1;
    }
    let channel = channel.ok_or("--channel is required")?;
    if channel.is_empty() {
        return Err("--channel must name a nonempty configured external channel".to_owned());
    }
    Ok(Some(Options {
        config: config.ok_or("--config is required")?,
        wav: wav.ok_or("--wav is required")?,
        trigger: trigger.ok_or("--trigger is required")?,
        channel,
        feed: feed.unwrap_or(1),
        max_chunk_bytes: bound.unwrap_or(DEFAULT_AUDIO_STREAM_CHUNK_BYTES),
        direct,
    }))
}
fn emit_failure(out: &mut impl Write, failure: &Failure, chunks: usize, requests: usize) -> i32 {
    let record = json!({"schema": SCHEMA, "event": "error", "diagnostic_only": false, "mode": "offline_operator_one_shot", "offline_scripted": true, "kind": failure.kind, "typed": bounded(failure.typed.clone()), "chunks_emitted": chunks, "requests_emitted": requests});
    let _ = emit(out, &record);
    eprintln!("hr-host: audio-request: {}", failure.typed);
    EXIT_FORMAL_FAILURE
}
fn refusal_reasons(bus: &EventBus, since: u64) -> String {
    let mut reasons = Vec::new();
    for event in bus.snapshot(since) {
        if matches!(
            event.kind,
            EventKind::AdmissionDenied
                | EventKind::AdmissionWait
                | EventKind::RoundAborted
                | EventKind::RoundFinished
        ) {
            let reason = event
                .data
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if event.kind == EventKind::AdmissionWait {
                        "admission_wait".to_owned()
                    } else if event.kind == EventKind::RoundAborted {
                        "round_aborted".to_owned()
                    } else {
                        event.kind.as_str().to_owned()
                    }
                });
            reasons.push(format!("{}:{reason}", event.kind.as_str()));
            if reasons.len() >= 8 {
                break;
            }
        }
    }
    if reasons.is_empty() {
        "no retained admission reason".to_owned()
    } else {
        reasons.join(",")
    }
}
/// The built-in offline recording transport explicitly declares audio capable;
/// `ScriptedTransport` alone keeps the legacy default that refuses raw audio.
#[derive(Clone)]
struct OfflineRecordingTransport {
    inner: ScriptedTransport,
}
impl OfflineRecordingTransport {
    fn repeating(scripts: Vec<Step>) -> Self {
        Self {
            inner: ScriptedTransport::repeating(scripts),
        }
    }
    fn requests(&self) -> Vec<ModelRequest> {
        self.inner.requests()
    }
}
impl ModelTransport for OfflineRecordingTransport {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        ModelTransport::stream_into(&self.inner, req, cancel, sink);
    }
    fn capabilities(&self, _provider: &str, _model: &str) -> Option<ModelCapabilities> {
        Some(ModelCapabilities::all())
    }
}

/// Run one bounded, explicit local-file -> formally staged -> scripted-request session.
pub fn run(args: &[String]) -> i32 {
    let options = match parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(why) => {
            eprintln!("hr-host: audio-request: {why}\n{USAGE}");
            return EXIT_USAGE;
        }
    };
    let mut out = std::io::stdout().lock();
    // Real monotonic time for staging/firing, created at this operator action. It is elapsed-time since this mode began, never a microphone/WAV capture timestamp or wall-clock time.
    let clock = Arc::new(MonotonicClock::new());
    let text = match std::fs::read_to_string(&options.config) {
        Ok(text) => text,
        Err(why) => {
            return emit_failure(
                &mut out,
                &Failure::new("config_io", format!("cannot read host config: {why}")),
                0,
                0,
            );
        }
    };
    let opened_at = clock.now_us();
    let (config, resolved) = match HostConfig::check(&text, opened_at) {
        Ok(checked) => checked,
        Err(errors) => {
            return emit_failure(
                &mut out,
                &Failure::new(
                    "config_invalid",
                    errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; "),
                ),
                0,
                0,
            );
        }
    };
    if let Err(failure) = offline_restrictions(&config, &resolved) {
        return emit_failure(&mut out, &failure, 0, 0);
    }
    let expected_provider = resolved
        .model
        .as_ref()
        .and_then(|model| match model {
            ResolvedModel::Script { provider, .. } => Some(provider.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let expected_model = resolved
        .model
        .as_ref()
        .map(|model| model.model().to_owned())
        .unwrap_or_default();
    let (target_position, target) = match resolved
        .triggers
        .iter()
        .enumerate()
        .find(|(_, trigger)| trigger.id == options.trigger)
    {
        Some((position, target)) => (position, target.clone()),
        None => {
            return emit_failure(
                &mut out,
                &Failure::new(
                    "trigger_not_configured",
                    format!(
                        "no planned Trigger with id `{}` in this configuration",
                        options.trigger
                    ),
                ),
                0,
                0,
            );
        }
    };
    if let Err(failure) = validate_target(&target, &options, &resolved.triggers) {
        return emit_failure(&mut out, &failure, 0, 0);
    }
    // The stream is opened/validated before constructing any Host. Fixed whole-file caps apply; each emitted chunk is itself one formal request.
    let file_bytes = match std::fs::metadata(&options.wav) {
        Ok(meta) => meta.len(),
        Err(why) => {
            return emit_failure(
                &mut out,
                &Failure::new(
                    "audio_io",
                    format!("cannot inspect local WAVE metadata: {why}"),
                ),
                0,
                0,
            );
        }
    };
    let mut stream = match AudioFileStream::open(
        &options.wav,
        AudioStreamConfig::new(options.max_chunk_bytes),
    ) {
        Ok(stream) => stream,
        Err(error) => return emit_failure(&mut out, &audio_failure(&error), 0, 0),
    };
    let max_frames = stream.max_frames_per_chunk() as u64;
    let planned_chunks = stream.total_frames().div_ceil(max_frames.max(1));
    if planned_chunks > MAX_FORMAL_CHUNKS {
        return emit_failure(
            &mut out,
            &Failure::new(
                "request_limit",
                format!(
                    "RequestLimit {{ planned_chunks: {planned_chunks}, limit: {MAX_FORMAL_CHUNKS}, max_chunk_bytes: {} }}",
                    options.max_chunk_bytes
                ),
            ),
            0,
            0,
        );
    }
    // Built-in recording transport used only for this explicit offline mode. It records the real ModelRequest and emits Completed; it has no tools, HTTP, key, or provider SDK.
    let script =
        OfflineRecordingTransport::repeating(vec![Step::Event(TransportEvent::Completed {
            usage: None,
        })]);
    let bus = EventBus::new(4096);
    let deps = HostDeps {
        device: Arc::new(RecordingDevice::default()),
        output: Arc::new(NullOutput),
        model: Some(Arc::new(script.clone()) as Arc<dyn ModelTransport + Send + Sync>),
        bus: bus.clone(),
        programs: Default::default(),
        runners: Vec::new(),
        clock: clock.clone() as Arc<dyn Clock>,
    };
    let mut host = match Host::try_new(config, deps) {
        Ok(host) => host,
        Err(why) => return emit_failure(&mut out, &Failure::new("host_startup", why), 0, 0),
    };
    let mut confirmed_chunks = 0;
    let result = (|| -> Result<Value, Failure> {
        let now = clock.now_us();
        let plans = &resolved.triggers;
        let handles = host
            .install_static_group(plans, GroupSubscriptions::Shared, now)
            .map_err(|error| match error {
                StaticGroupError::Managed { index } => Failure::new(
                    "unsupported_managed_trigger",
                    format!(
                        "Trigger {} is managed; offline audio-request supports static Triggers only",
                        plans[index].id
                    ),
                ),
                StaticGroupError::Registration(GroupRegistrationError::Registration { index, error }) => {
                    Failure::new("trigger_registration_refused", format!("{}: {error}", plans[index].id))
                }
                StaticGroupError::Grant { reason, .. } => Failure::new("grant_refused", reason),
                other => Failure::new("trigger_registration_refused", other.to_string()),
            })?;
        let scene_deadline = Instant::now() + Duration::from_secs(5);
        while !host.scene().observed {
            if Instant::now() >= scene_deadline {
                return Err(Failure::new("scene_unobserved", "in-process recording device did not produce the startup scene within 5s; no request synthesized".to_owned()));
            }
            host.step(clock.now_us());
            std::thread::sleep(Duration::from_millis(1));
        }
        let target_label = target.id.clone();
        let target_handle = *handles.get(target_position).ok_or_else(|| {
            Failure::new("trigger_not_live", "target Handle missing after registration")
        })?;
        let mut total_canonical_bytes = 0usize;
        let mut total_pcm_bytes = 0usize;
        for chunk_index in 0..planned_chunks {
            let chunk = match stream.next_chunk() {
                Ok(Some(chunk)) => chunk,
                Ok(None) => {
                    return Err(Failure::new(
                        "stream_ended_early",
                        format!("audio stream ended before planned chunk {chunk_index}"),
                    ));
                }
                Err(error) => return Err(audio_failure(&error)),
            };
            // Real host monotonic reading captured once per chunk, immediately before the ordinary staging entry. No hardware/WAV-time claim.
            let captured_us = clock.now_us();
            // A refused direct offer must never have installed its block.
            let mut pending = None;
            let staged = if options.direct {
                if let Some(version) = host.kernel().config_version(target_handle) {
                    let block =
                        chunk.prepared_block(options.feed, host.scene().generation, captured_us);
                    pending = Some((version, block));
                }
                pending.as_ref().map(|(_, block)| block)
            } else {
                host.stage_captured_audio_for(target_handle, &chunk, options.feed, captured_us)
            };
            let Some(block) = staged else {
                if host.live_handles().is_empty() {
                    return Err(Failure::new("stage_refused", "no live Trigger scopes; no request synthesized".to_owned()));
                }
                return Err(Failure::new(
                    "target_unavailable",
                    format!(
                        "target {} is no longer live/stageable before chunk {chunk_index} (for example max_fires consumed, expiry or revocation/retirement), no request fabricated",
                        target_label
                    ),
                ));
            };
            match &block.sample {
                PreparedSample::Audio(clips)
                    if clips.len() == 1 && clips[0] == chunk.data_url() => {}
                _ => {
                    return Err(Failure::new(
                        "stage_mismatch",
                        "target scope does not contain exactly this canonical audio block"
                            .to_owned(),
                    ));
                }
            }

            let before_seq = bus.stats().latest_seq;
            let before_requests = script.requests().len();
            if before_requests as u64 != chunk_index {
                return Err(Failure::new(
                    "unexpected_requests",
                    format!(
                        "transport already received {before_requests} requests before chunk {chunk_index}"
                    ),
                ));
            }
            let delivered_at_us = clock.now_us().max(captured_us);
            let receipt = if let Some((version, block)) = pending {
                let receipt = host
                    .try_deliver_prepared_model_text(
                        target_handle,
                        version,
                        &options.channel,
                        block,
                        delivered_at_us,
                    )
                    .ok_or_else(|| {
                        Failure::new(
                            "delivery_refused",
                            format!(
                                "direct delivery to {target_label} refused, reasons={}",
                                refusal_reasons(&bus, before_seq)
                            ),
                        )
                    })?;
                Some(receipt)
            } else {
                let started = host.deliver(
                    Event::ExternalChannel {
                        channel: options.channel.clone(),
                    },
                    delivered_at_us,
                );
                if started != 1 {
                    return Err(Failure::new(
                        "delivery_refused",
                        format!(
                            "Host::deliver started {started} turns (expected exactly target {target_label}); reasons={}",
                            refusal_reasons(&bus, before_seq)
                        ),
                    ));
                }
                None
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            let delivered_request = loop {
                host.step(clock.now_us());
                let requests = script.requests();
                if requests.len() == before_requests + 1
                    && host.rounds().is_empty()
                    && host.llm_rounds().is_empty()
                {
                    break requests[before_requests].clone();
                }
                if requests.len() > before_requests + 1 {
                    return Err(Failure::new(
                        "unexpected_requests",
                        format!(
                            "transport received {} requests for one staged chunk",
                            requests.len() - before_requests
                        ),
                    ));
                }
                if requests.len() == before_requests
                    && host.rounds().is_empty()
                    && host.llm_rounds().is_empty()
                {
                    return Err(Failure::new(
                        "request_not_emitted",
                        format!(
                            "round ended without a transport dispatch after staging chunk {chunk_index}; reasons={}",
                            refusal_reasons(&bus, before_seq)
                        ),
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(Failure::new(
                        "request_timeout",
                        format!(
                            "chunk {chunk_index} did not settle to one real transport request within 5s"
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_micros(100));
            };
            let request = delivered_request;
            if request.provider != expected_provider || request.model != expected_model {
                return Err(Failure::new(
                    "request_route_mismatch",
                    format!(
                        "actual request route `{}/{}` differs from configured script declaration `{expected_provider}/{expected_model}`",
                        request.provider, request.model
                    ),
                ));
            }
            let expected_url = chunk.data_url();
            let audio_urls: Vec<&str> = request
                .input
                .last()
                .and_then(|item| item["content"].as_array())
                .map(|parts| {
                    parts
                        .iter()
                        .filter(|part| part["type"] == "input_audio")
                        .filter_map(|part| part["audio_url"].as_str())
                        .collect()
                })
                .unwrap_or_default();
            if audio_urls != vec![expected_url.as_str()] {
                return Err(Failure::new(
                    "request_audio_mismatch",
                    format!(
                        "formal request for chunk {chunk_index} does not carry exactly this canonical audio URL; count={}",
                        audio_urls.len()
                    ),
                ));
            }
            let canonical_wav = chunk.canonical_wav();
            let pcm = chunk.pcm_s16le();
            total_canonical_bytes = total_canonical_bytes.saturating_add(canonical_wav.len());
            total_pcm_bytes = total_pcm_bytes.saturating_add(pcm.len());
            let mut record = json!({
                "schema": SCHEMA, "event": "formal_request", "mode": "offline_operator_one_shot", "offline_scripted": true, "diagnostic_only": false,
                "target_trigger": target_label, "channel": options.channel, "feed": options.feed,
                "chunk_index": stream.chunks_emitted().saturating_sub(1), "first_frame": stream.frames_emitted().saturating_sub(chunk.frames() as u64), "frames": chunk.frames(), "sample_rate": chunk.sample_rate(), "channels": chunk.channels(),
                "captured_us": captured_us, "delivered_at_us": delivered_at_us, "nominal_duration_us": chunk.duration_us(),
                "request_index": before_requests, "requests_so_far": before_requests + 1, "provider": request.provider, "model": request.model,
                "audio_input_count": audio_urls.len(), "request_audio_url_bytes": expected_url.len(), "request_audio_url_sha256": hex_bytes(&sha256(expected_url.as_bytes())),
                "canonical_wav_bytes": canonical_wav.len(), "canonical_wav_sha256": hex_bytes(&sha256(&canonical_wav)), "pcm_s16le_bytes": pcm.len(), "pcm_s16le_sha256": hex_bytes(&sha256(&pcm)),
            });
            if let Some(receipt) = receipt {
                // Completed-only transport produces no text. Any published
                // result confirms commit, whereas disconnection never does.
                if receipt.source != target_handle
                    || receipt.source.slot() != target.slot
                    || receipt.result.try_recv().is_err()
                {
                    return Err(Failure::new(
                        "unconfirmed_round",
                        format!(
                            "no confirmed direct commit for {target_label} on chunk {chunk_index}"
                        ),
                    ));
                }
                record["delivery"] = json!("direct");
                record["round"] = json!(receipt.round.get());
            }
            emit(&mut out, &record).map_err(|error| {
                Failure::new(
                    "output_io",
                    format!("cannot write formal request record: {error}"),
                )
            })?;
            confirmed_chunks += 1;
        }
        if let Some(extra) = stream.next_chunk().map_err(|error| audio_failure(&error))? {
            return Err(Failure::new(
                "stream_not_eof",
                format!(
                    "unexpected trailing chunk with {} frames after planned EOF",
                    extra.frames()
                ),
            ));
        }
        let (rounds, requests) = host.model_counters();
        if requests != planned_chunks || (options.direct && rounds != planned_chunks) {
            return Err(Failure::new(
                "unexpected_requests",
                format!(
                    "Host counted {rounds} model rounds and {requests} requests for {planned_chunks} chunks"
                ),
            ));
        }
        let mut summary = json!({
            "schema": SCHEMA, "event": "summary", "mode": "offline_operator_one_shot", "offline_scripted": true, "diagnostic_only": false, "status": "ok", "end": "eof",
            "target_trigger": target_label, "channel": options.channel, "feed": options.feed, "chunks": stream.chunks_emitted(), "requests": script.requests().len(), "host_model_requests": requests, "host_model_rounds": rounds,
            "frames": stream.frames_emitted(), "total_frames": stream.total_frames(), "sample_rate": stream.sample_rate(), "channels": stream.channels(),
            "chunk_bytes_bound": options.max_chunk_bytes, "max_frames_per_chunk": stream.max_frames_per_chunk(), "max_chunks": MAX_FORMAL_CHUNKS, "file_bytes": file_bytes, "data_bytes": stream.data_bytes(), "bytes_read": stream.bytes_read(),
            "canonical_wav_bytes_total": total_canonical_bytes, "pcm_s16le_bytes_total": total_pcm_bytes,
            "clock": "std::time::Instant-backed MonotonicClock", "captured_us_semantics": "elapsed microseconds at local-file staging; not microphone/hardware capture, WAV timestamp, playback or pacing",
            "transport": "in-process ScriptedTransport Completed only (no HTTP/network/key/tool calls)", "audio_history_or_transcript": false,
        });
        if options.direct {
            summary["delivery"] = json!("direct");
        }
        Ok(summary)
    })();
    host.shutdown();
    match result {
        Ok(summary) => {
            if let Err(error) = emit(&mut out, &summary) {
                eprintln!("hr-host: audio-request: cannot write summary: {error}");
                return 1;
            }
            0
        }
        Err(failure) => {
            // A startup timer or a rejected request can reach the transport
            // without producing a verified audio record.
            emit_failure(
                &mut out,
                &failure,
                confirmed_chunks,
                script.requests().len(),
            )
        }
    }
}
fn offline_restrictions(
    config: &HostConfig,
    resolved: &hyperreactor_kernel::host::config::Resolved,
) -> Result<(), Failure> {
    if config.clock.start_us != 0 {
        return Err(Failure::new(
            "unsupported_config",
            "offline audio-request requires clock.start_us=0; timestamps come from a fresh real MonotonicClock",
        ));
    }
    if !resolved.model_routes.is_empty()
        || !matches!(resolved.model, Some(ResolvedModel::Script { .. }))
    {
        return Err(Failure::new(
            "unsupported_config",
            "offline audio-request permits exactly one model declaration with kind=script and no model_routes; HTTP/mixed routes are refused before Host startup",
        ));
    }
    if config.archive.resolved_mode() != Ok(ArchiveMode::Ephemeral) {
        return Err(Failure::new(
            "unsupported_config",
            "offline audio-request requires archive mode ephemeral with no archive.path; durable archive paths are refused",
        ));
    }
    if config.checkpoint.mode != CheckpointMode::Off {
        return Err(Failure::new(
            "unsupported_config",
            "offline audio-request requires checkpoint.mode=off; durable checkpoint/recovery is not run",
        ));
    }
    if config.programs.managed.is_some() {
        return Err(Failure::new(
            "unsupported_config",
            "managed Programs are refused by the one-shot bridge; no child processes or deployments are started",
        ));
    }
    if config.voice.enabled {
        return Err(Failure::new(
            "unsupported_config",
            "voice control plane must be disabled; this mode does not capture speech or run ASR",
        ));
    }
    Ok(())
}
fn validate_target(
    target: &hyperreactor_kernel::host::config::PlannedTrigger,
    options: &Options,
    triggers: &[hyperreactor_kernel::host::config::PlannedTrigger],
) -> Result<(), Failure> {
    if target.managed {
        return Err(Failure::new(
            "unsupported_managed_trigger",
            "selected Trigger is managed and cannot run in this offline bridge",
        ));
    }
    if target.config.source.kind != SourceKind::External {
        return Err(Failure::new(
            "trigger_not_external",
            "selected Trigger is not an external-channel Trigger",
        ));
    }
    let Some(external) = target.config.source.external.as_ref() else {
        return Err(Failure::new(
            "trigger_not_external",
            "selected Trigger has no explicit external channel subscription",
        ));
    };
    // The kernel treats "*" on either side as a match. A wildcard event
    // can fan out to unrelated named subscribers even when the selected
    // Trigger also subscribes to "*". Reject it before staging or delivery.
    if options.channel == "*" {
        return Err(Failure::new(
            "channel_not_exclusive",
            "audio-request requires a named channel, a wildcard event can reach other Triggers",
        ));
    }
    if external.channel != options.channel {
        return Err(Failure::new(
            "trigger_channel_mismatch",
            format!(
                "selected Trigger {} subscribes to `{}`, not requested `{}`; no wildcard widening is accepted here",
                target.id, external.channel, options.channel
            ),
        ));
    }
    if target.config.target.kind != TargetKind::Llm {
        return Err(Failure::new(
            "not_model_trigger",
            "selected Trigger is not an LLM target",
        ));
    }
    if target
        .config
        .input
        .blocks
        .get(options.feed as usize)
        .is_none_or(|block| block.kind != BlockKind::Audio)
    {
        return Err(Failure::new(
            "feed_not_configured_audio",
            format!(
                "--feed {} does not name an Audio block in Trigger {} configuration",
                options.feed, target.id
            ),
        ));
    }
    // The direct Host entry names one handle. Only the legacy channel
    // broadcast needs proof that no other subscription matches.
    if options.direct {
        return Ok(());
    }
    let matches = |trigger: &hyperreactor_kernel::host::config::PlannedTrigger| {
        trigger.config.source.kind == SourceKind::External
            && trigger.config.source.external.as_ref().is_some_and(|spec| {
                spec.channel == options.channel || spec.channel == "*" || spec.channel.is_empty()
            })
    };
    let subscribers: Vec<&str> = triggers
        .iter()
        .filter(|trigger| matches(trigger))
        .map(|trigger| trigger.id.as_str())
        .collect();
    if subscribers != vec![target.id.as_str()] {
        return Err(Failure::new(
            "channel_not_exclusive",
            format!(
                "channel `{}` is matched by configured Triggers {:?}; offline audio-request requires exactly the explicitly named target {}",
                options.channel, subscribers, target.id
            ),
        ));
    }
    Ok(())
}
fn audio_failure(error: &AudioStreamError) -> Failure {
    Failure::new("audio_input", format!("{error:?}"))
}
