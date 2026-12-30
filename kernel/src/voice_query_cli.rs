//! Explicit offline operator mode `hr-host voice-query` (Phase127).
//!
//! A trusted local operator supplies bounded transcript strings explicitly on
//! the command line, from bounded local transcript files, or from stdin as
//! literal text or a JSON array. This module constructs real `VoiceGate::query`
//! indications and feeds them to the ordinary `Host::voice_indication` voice
//! lane. With `--final`, each request also needs an explicit closure and a
//! matching committed round. No microphone, ASR/TTS or device/model
//! adapter is opened. No network or additional authorization is involved.
//! A success record is printed only after the actual in-process
//! `ScriptedTransport` received the formal `ModelRequest` and its route and
//! appended `voice_query` payload matched the configured bounds exactly.
use hyperreactor_kernel::{
    Rights,
    checkpoint::hex_bytes,
    contract::config::{SourceKind, TargetKind},
    host::{
        Clock, Host, HostDeps, MonotonicClock,
        config::{ArchiveMode, CheckpointMode, HostConfig, Resolved, ResolvedModel},
        device_bridge::NullOutput,
        registration::{GroupRegistrationError, GroupSubscriptions, StaticGroupError},
        testing::RecordingDevice,
    },
    native::sha256,
    obs::{EventBus, voice::{FinalQueryProgress, final_query_progress}},
    transport::{
        ModelTransport, ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    voice::{MAX_UTTERANCE_BYTES_HARD, VoiceAckKind, VoiceGate, truncate_utterance},
};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc::{self, RecvTimeoutError}};
use std::time::{Duration, Instant};

const SCHEMA: &str = "hyperreactor.kernel.voice-query/1";
const MODE: &str = "offline_operator_one_shot";
const EXIT_USAGE: i32 = 2;
const EXIT_FORMAL_FAILURE: i32 = 4;
const MAX_ERROR_TEXT: usize = 384;
const MAX_QUERIES: usize = 8;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_STDIN_TIMEOUT_MS: u64 = 30_000;
const MAX_STDIN_TIMEOUT_MS: u64 = 600_000;
/// Read at most one byte past the gate's hard limit. The file therefore can
/// never be loaded into unbounded memory: files over the limit stop here and
/// are refused before any Host or request exists.
const TRANSCRIPT_FILE_READ_CAP: usize = MAX_UTTERANCE_BYTES_HARD + 1;
const USAGE: &str = concat!(
    "usage: hr-host voice-query --config <host.json> ",
    "((--transcript <text> | --transcript-file <path|->) --utterance-id <ID> ... ",
    "| --stdin-json --utterance-id <ID> [--utterance-id <ID> ...]) ",
    "[--confidence <0..1>] [--final] [--stdin-timeout-ms <1..=600000>]",
);

#[derive(Debug)]
enum TranscriptInput {
    Inline(String),
    File(PathBuf),
    /// Literal `--transcript-file -`: one bounded single-shot stdin read.
    Stdin,
}

#[derive(Debug)]
enum Queries {
    Pairs(Vec<(u64, TranscriptInput)>),
    StdinJson(Vec<u64>),
}

impl Queries {
    fn len(&self) -> usize {
        match self {
            Self::Pairs(pairs) => pairs.len(),
            Self::StdinJson(ids) => ids.len(),
        }
    }

    fn resolve(&self, timeout_ms: u64) -> Result<Vec<(u64, String)>, Failure> {
        match self {
            Self::StdinJson(ids) => read_batch(ids, &read_transcript_stdin(timeout_ms)?),
            Self::Pairs(pairs) => pairs
                .iter()
                .map(|(id, source)| {
                    let text = match source {
                        TranscriptInput::Inline(text) => text.clone(),
                        TranscriptInput::File(path) => read_transcript_file(path)?,
                        TranscriptInput::Stdin => read_transcript_stdin(timeout_ms)?,
                    };
                    Ok((*id, text))
                })
                .collect(),
        }
    }
}

// The operator supplies IDs separately. Allocate only for the declared
// count and reject extra elements without collecting an arbitrary array.
fn read_batch(ids: &[u64], input: &str) -> Result<Vec<(u64, String)>, Failure> {
    use serde::de::{Error, SeqAccess, Visitor};

    struct Batch<'a>(&'a [u64]);

    impl<'de> Visitor<'de> for Batch<'_> {
        type Value = Vec<(u64, String)>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "an array of {} transcripts", self.0.len())
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::with_capacity(self.0.len());
            for &id in self.0 {
                let text = seq
                    .next_element::<String>()?
                    .ok_or_else(|| A::Error::invalid_length(rows.len(), &self))?;
                rows.push((id, text));
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(A::Error::custom("extra transcript"));
            }
            Ok(rows)
        }
    }

    let mut decoder = serde_json::Deserializer::from_str(input);
    serde::Deserializer::deserialize_seq(&mut decoder, Batch(ids))
        .and_then(|rows| decoder.end().map(|()| rows))
        .map_err(|_| {
            Failure::new(
                "invalid_transcript_batch",
                "expected one JSON array with one string per utterance ID",
            )
        })
}

#[derive(Debug)]
struct Options {
    config: PathBuf,
    queries: Queries,
    confidence: Option<f64>,
    final_queries: bool,
    stdin_timeout_ms: u64,
}
#[derive(Debug)]
struct Failure {
    kind: &'static str,
    typed: String,
}
impl Failure {
    fn new(kind: &'static str, typed: impl Into<String>) -> Self {
        Self { kind, typed: bounded(typed.into()) }
    }
}
fn bounded(text: String) -> String {
    if text.len() <= MAX_ERROR_TEXT { return text; }
    let mut end = MAX_ERROR_TEXT;
    while !text.is_char_boundary(end) { end -= 1; }
    format!("{}...(truncated)", &text[..end])
}
fn emit(out: &mut impl Write, value: &Value) -> Result<(), std::io::Error> {
    writeln!(out, "{}", serde_json::to_string(value).map_err(std::io::Error::other)?)?;
    out.flush()
}
fn parse(args: &[String]) -> Result<Option<Options>, String> {
    let mut config = None;
    let mut sources: Vec<TranscriptInput> = Vec::new();
    let mut utterance_ids: Vec<u64> = Vec::new();
    let mut confidence: Option<f64> = None;
    let mut stdin_timeout_ms: Option<u64> = None;
    let mut final_queries = false;
    let mut stdin_json = false;
    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        match flag {
            "--help" | "-h" => return Ok(None),
            "--stdin-json" => {
                if stdin_json {
                    return Err("--stdin-json may be given once".to_owned());
                }
                stdin_json = true;
            }
            "--final" => {
                if final_queries { return Err("--final may be given once".to_owned()); }
                final_queries = true;
            }
            "--config" | "--transcript" | "--transcript-file" | "--utterance-id" | "--confidence" | "--stdin-timeout-ms" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| format!("{flag} needs a value"))?;
                match flag {
                    "--config" => {
                        if config.is_some() { return Err("--config may be given once".to_owned()); }
                        config = Some(PathBuf::from(value));
                    }
                    "--transcript" => sources.push(TranscriptInput::Inline(value.clone())),
                    "--transcript-file" => {
                        if value.is_empty() { return Err("--transcript-file needs a nonempty path or literal `-` for stdin".to_owned()); }
                        if value == "-" {
                            if sources.iter().any(|source| matches!(source, TranscriptInput::Stdin)) {
                                return Err("at most one --transcript-file - stdin source is allowed per invocation; no stdin was read".to_owned());
                            }
                            sources.push(TranscriptInput::Stdin);
                        } else {
                            sources.push(TranscriptInput::File(PathBuf::from(value)));
                        }
                    }
                    "--utterance-id" => {
                        utterance_ids.push(value.parse::<u64>().map_err(|_| format!("`{value}` is not a positive utterance id"))?);
                    }
                    "--confidence" => {
                        if confidence.is_some() { return Err("--confidence may be given once".to_owned()); }
                        confidence = Some(value.parse::<f64>().map_err(|_| format!("`{value}` is not a confidence number"))?);
                    }
                    "--stdin-timeout-ms" => {
                        if stdin_timeout_ms.is_some() { return Err("--stdin-timeout-ms may be given once".to_owned()); }
                        let parsed = value.parse::<u64>().map_err(|_| format!("--stdin-timeout-ms must be an integer in 1..={MAX_STDIN_TIMEOUT_MS} milliseconds"))?;
                        if !(1..=MAX_STDIN_TIMEOUT_MS).contains(&parsed) {
                            return Err(format!("--stdin-timeout-ms must be in 1..={MAX_STDIN_TIMEOUT_MS} milliseconds"));
                        }
                        stdin_timeout_ms = Some(parsed);
                    }
                    _ => unreachable!(),
                }
            }
            other => return Err(format!("unknown voice-query argument `{other}`")),
        }
        i += 1;
    }
    let config = config.ok_or("--config is required")?;
    if utterance_ids.is_empty() || (!stdin_json && sources.is_empty()) {
        return Err("a transcript source and --utterance-id are required".to_owned());
    }
    if utterance_ids.len() > MAX_QUERIES {
        return Err(format!("at most {MAX_QUERIES} ordered utterance pairs are accepted in one offline session"));
    }
    let queries = if stdin_json {
        if !sources.is_empty() {
            return Err("--stdin-json cannot be combined with --transcript or --transcript-file".to_owned());
        }
        Queries::StdinJson(utterance_ids)
    } else {
        if sources.len() != utterance_ids.len() {
            return Err("each transcript source (--transcript or --transcript-file) needs exactly one matching --utterance-id, in occurrence order; inline and file inputs cannot share one pair".to_owned());
        }
        if stdin_timeout_ms.is_some() && !sources.iter().any(|source| matches!(source, TranscriptInput::Stdin)) {
            return Err("--stdin-timeout-ms is only valid together with a literal --transcript-file - stdin source or --stdin-json".to_owned());
        }
        Queries::Pairs(utterance_ids.into_iter().zip(sources).collect())
    };
    Ok(Some(Options {
        config,
        queries,
        confidence,
        final_queries,
        stdin_timeout_ms: stdin_timeout_ms.unwrap_or(DEFAULT_STDIN_TIMEOUT_MS),
    }))
}

/// Read one explicitly named local transcript file without echoing its path or
/// contents in errors. Metadata and the read are bounded by the VoiceGate hard
/// limit plus one byte. The file is plaintext operator input at rest, not
/// encrypted or anonymized, and no lock/snapshot is taken; this is documented
/// in docs/VOICE-QUERY-CLI.md.
fn read_transcript_file(path: &Path) -> Result<String, Failure> {
    const NOT_FOUND: &str = "transcript file was not found; path is not echoed";
    const UNAVAILABLE: &str = "transcript file metadata is unavailable; path is not echoed";
    const NOT_REGULAR: &str = "transcript file is not a regular file; path is not echoed";
    const OPEN_FAILED: &str = "transcript file cannot be opened; path is not echoed";
    const READ_FAILED: &str = "transcript file cannot be read; content and path are not echoed";
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Failure::new("transcript_file_not_found", NOT_FOUND)),
        Err(_) => return Err(Failure::new("transcript_file_unavailable", UNAVAILABLE)),
    };
    if !metadata.is_file() {
        return Err(Failure::new("transcript_file_not_regular", NOT_REGULAR));
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(Failure::new("transcript_file_not_found", NOT_FOUND)),
        Err(_) => return Err(Failure::new("transcript_file_open_failed", OPEN_FAILED)),
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Failure::new("transcript_file_not_regular", NOT_REGULAR));
    }
    let mut bytes = Vec::new();
    let mut bounded = file.take(TRANSCRIPT_FILE_READ_CAP as u64);
    if bounded.read_to_end(&mut bytes).is_err() {
        return Err(Failure::new("transcript_file_read_failed", READ_FAILED));
    }
    if bytes.len() > MAX_UTTERANCE_BYTES_HARD {
        return Err(Failure::new(
            "transcript_too_large",
            format!("transcript file exceeds the VoiceGate hard limit of {MAX_UTTERANCE_BYTES_HARD} bytes; at most {TRANSCRIPT_FILE_READ_CAP} bytes were read"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| Failure::new("transcript_file_not_utf8", "transcript file is not valid UTF-8; content is not echoed"))
}

/// Read at most `MAX_UTTERANCE_BYTES_HARD + 1` bytes from stdin behind its
/// lock, with no metadata lookup or size-based preallocation. The pipe/buffer
/// is single-shot operator input; anything past the cap is deliberately left
/// unread so an oversized producer cannot force unbounded memory before the
/// typed refusal. Errors are static, path-free and raw-free.
///
/// A bounded reader worker owns the blocking stdin lock/read and sends its
/// result over a bounded `sync_channel(1)`. The calling thread waits with
/// `recv_timeout` for the configured wall-clock budget. On timeout it returns
/// `transcript_stdin_timeout` without joining/cancelling the worker: dropping
/// the handle detaches that OS-blocked read, which ends only when this CLI
/// process exits. This is not cooperative cancellation/unlocking and provides
/// no daemon/embedding cleanup or hard real-time guarantee.
fn read_transcript_stdin(timeout_ms: u64) -> Result<String, Failure> {
    const READ_FAILED: &str = "transcript stdin cannot be read; content is not echoed";
    const WORKER_FAILED: &str = "transcript stdin reader could not start or ended without a result; content is not echoed";
    let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>, ()>>(1);
    let worker = match std::thread::Builder::new()
        .name("hr-host-stdin-reader".to_owned())
        .spawn(move || {
            let stdin = std::io::stdin();
            let locked = stdin.lock();
            let mut bytes = Vec::new();
            let mut bounded = locked.take(TRANSCRIPT_FILE_READ_CAP as u64);
            let result = bounded.read_to_end(&mut bytes).map(|_| bytes).map_err(|_| ());
            // A timed-out CLI drops rx; this send then returns and the worker ends.
            let _ = tx.send(result);
        })
    {
        Ok(worker) => worker,
        Err(_) => return Err(Failure::new("transcript_file_read_failed", WORKER_FAILED)),
    };
    let bytes = match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(Ok(bytes)) => {
            let _ = worker.join();
            bytes
        }
        Ok(Err(())) => {
            let _ = worker.join();
            return Err(Failure::new("transcript_file_read_failed", READ_FAILED));
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = worker.join();
            return Err(Failure::new("transcript_file_read_failed", WORKER_FAILED));
        }
        Err(RecvTimeoutError::Timeout) => {
            // Do not join: the worker may still be blocked in the OS stdin read.
            // hr-host's main returns this exit code, so the CLI process exits and
            // the OS terminates the detached worker. No cooperative cancel/unlock.
            return Err(Failure::new(
                "transcript_stdin_timeout",
                format!("stdin read did not finish within {timeout_ms} ms waiting for EOF or the {TRANSCRIPT_FILE_READ_CAP}-byte cap; no Host was constructed and no request was sent; the blocked stdin helper is not cooperatively cancelled and ends only when the CLI process exits"),
            ));
        }
    };
    if bytes.len() > MAX_UTTERANCE_BYTES_HARD {
        return Err(Failure::new(
            "transcript_too_large",
            format!("transcript stdin exceeds the VoiceGate hard limit of {MAX_UTTERANCE_BYTES_HARD} bytes; at most {TRANSCRIPT_FILE_READ_CAP} bytes were read"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| Failure::new("transcript_file_not_utf8", "transcript stdin is not valid UTF-8; content is not echoed"))
}
fn emit_failure(out: &mut impl Write, failure: &Failure, queries_planned: usize, queries_processed: usize, requests_emitted: usize) -> i32 {
    let record = json!({
        "schema": SCHEMA, "event": "error", "mode": MODE, "offline_scripted": true, "diagnostic_only": false,
        "kind": failure.kind, "typed": bounded(failure.typed.clone()),
        "queries_planned": queries_planned, "queries_processed": queries_processed, "requests_emitted": requests_emitted,
    });
    let _ = emit(out, &record);
    eprintln!("hr-host: voice-query: {}", bounded(failure.typed.clone()));
    EXIT_FORMAL_FAILURE
}
fn offline_restrictions(config: &HostConfig, resolved: &Resolved) -> Result<(), Failure> {
    if config.clock.start_us != 0 {
        return Err(Failure::new("unsupported_config", "offline voice-query requires clock.start_us=0; timestamps come from a fresh real MonotonicClock"));
    }
    if !resolved.model_routes.is_empty() || !matches!(resolved.model, Some(ResolvedModel::Script { .. })) {
        return Err(Failure::new("unsupported_config", "offline voice-query permits exactly one model declaration with kind=script and no model_routes; HTTP/mixed routes are refused before Host startup"));
    }
    if config.archive.resolved_mode() != Ok(ArchiveMode::Ephemeral) {
        return Err(Failure::new("unsupported_config", "offline voice-query requires archive mode ephemeral with no archive.path; durable archive paths are refused"));
    }
    if config.checkpoint.mode != CheckpointMode::Off {
        return Err(Failure::new("unsupported_config", "offline voice-query requires checkpoint.mode=off; durable checkpoint/recovery is not run"));
    }
    if config.programs.managed.is_some() {
        return Err(Failure::new("unsupported_config", "managed Programs are refused by the one-shot operator bridge; no child processes or deployments are started"));
    }
    // The one-shot operator command verifies one request per accepted Query.
    // A second, asynchronous model dispatch can race its completion check.
    if config.voice.enabled && config.capture.change.enabled && config.capture.change.voice_query_anchor
        && resolved.triggers.iter().any(|t| {
            t.config.lifecycle.enabled && t.config.source.kind == SourceKind::FrameChange
                && t.config.target.kind == TargetKind::Llm && t.rights.contains(Rights::VIEW | Rights::CAPTURE)
        })
    {
        return Err(Failure::new("unsupported_config", "offline voice-query requires capture.change.voice_query_anchor=false when model watchers can sample"));
    }
    Ok(())
}

fn wait_for_one_request(host: &mut Host, clock: &MonotonicClock, script: &ScriptedTransport, before: usize, index: usize) -> Result<ModelRequest, Failure> {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        host.step(clock.now_us());
        let requests = script.requests();
        if requests.len() == before + 1 && host.rounds().is_empty() && host.llm_rounds().is_empty() {
            return Ok(requests[before].clone());
        }
        if requests.len() > before + 1 {
            return Err(Failure::new("unexpected_requests", format!("transport received {} requests for voice query {index}", requests.len() - before)));
        }
        if requests.len() == before && host.rounds().is_empty() && host.llm_rounds().is_empty() {
            return Err(Failure::new("request_not_emitted", format!("accepted voice query {index} ended without a transport dispatch; no success synthesized")));
        }
        if Instant::now() >= deadline {
            return Err(Failure::new("request_timeout", format!("voice query {index} did not settle to one actual transport request within 5s")));
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

/// Find exactly one formal `voice_query` JSON value in the request; it must be
/// a plain user input_text item at the end, as `host::llm` appends it.
fn extract_voice_query(request: &ModelRequest) -> Result<Value, Failure> {
    let mut found: Option<(usize, Value)> = None;
    for (item_index, item) in request.input.iter().enumerate() {
        let Some(parts) = item["content"].as_array() else { continue; };
        for part in parts {
            if part["type"] != "input_text" { continue; }
            let Some(text) = part["text"].as_str() else { continue; };
            let Ok(value) = serde_json::from_str::<Value>(text) else { continue; };
            if value.get("voice_query").is_some() {
                if found.is_some() {
                    return Err(Failure::new("request_payload_mismatch", "actual ModelRequest carries more than one voice_query input payload"));
                }
                found = Some((item_index, value));
            }
        }
    }
    let Some((item_index, value)) = found else {
        return Err(Failure::new("request_payload_mismatch", "actual ModelRequest carries no voice_query input payload"));
    };
    if item_index + 1 != request.input.len() {
        return Err(Failure::new("request_payload_mismatch", "voice_query payload is not in the final input item"));
    }
    if request.input[item_index]["role"] != "user" {
        return Err(Failure::new("request_payload_mismatch", "voice_query payload's final input item is not a user item"));
    }
    let Some(top) = value.as_object() else {
        return Err(Failure::new("request_payload_mismatch", "voice_query payload JSON is not an object"));
    };
    if top.len() != 1 {
        return Err(Failure::new("request_payload_mismatch", "voice_query payload JSON has fields besides voice_query"));
    }
    let Some(payload) = value.get("voice_query") else {
        return Err(Failure::new("request_payload_mismatch", "voice_query payload is missing"));
    };
    Ok(payload.clone())
}

fn verify_voice_payload(payload: &Value, seq: u64, utterance_id: u64, expected_text: &str, original_bytes: usize, truncated: bool, confidence: Option<f64>, at_us: u64) -> Result<(), Failure> {
    let Some(fields) = payload.as_object() else {
        return Err(Failure::new("request_payload_mismatch", "voice_query payload is not an object"));
    };
    let expected_fields = if confidence.is_some() { 7 } else { 6 };
    if fields.len() != expected_fields {
        return Err(Failure::new("request_payload_mismatch", format!("voice_query payload has {} fields, expected {expected_fields}", fields.len())));
    }
    let field_u64 = |name: &str| payload.get(name).and_then(Value::as_u64);
    if field_u64("utterance_id") != Some(utterance_id) {
        return Err(Failure::new("request_payload_mismatch", "voice_query utterance_id differs from the operator query"));
    }
    if field_u64("seq") != Some(seq) {
        return Err(Failure::new("request_payload_mismatch", "voice_query seq differs from the gate sequence"));
    }
    if field_u64("at_us") != Some(at_us) {
        return Err(Failure::new("request_payload_mismatch", "voice_query at_us differs from the operator invocation timestamp"));
    }
    if field_u64("original_bytes") != Some(original_bytes as u64) {
        return Err(Failure::new("request_payload_mismatch", "voice_query original_bytes differs from the raw transcript byte length"));
    }
    if payload.get("text").and_then(Value::as_str) != Some(expected_text) {
        return Err(Failure::new("request_payload_mismatch", "voice_query text differs from the configured-bounds UTF-8 truncation of the operator transcript"));
    }
    if payload.get("truncated").and_then(Value::as_bool) != Some(truncated) {
        return Err(Failure::new("request_payload_mismatch", "voice_query truncated differs from the configured max_utterance_bytes expectation"));
    }
    match confidence {
        Some(expected) => {
            if payload.get("confidence").and_then(Value::as_f64) != Some(expected) {
                return Err(Failure::new("request_payload_mismatch", "voice_query confidence differs from the operator confidence"));
            }
        }
        None => {
            if fields.contains_key("confidence") {
                return Err(Failure::new("request_payload_mismatch", "voice_query carries confidence although the operator gave none"));
            }
        }
    }
    Ok(())
}

// An empty round table and a transport request alone do not prove a commit.
fn require_final_commit(index: usize, expected: u64, progress: Option<FinalQueryProgress>) -> Result<(), Failure> {
    match progress {
        Some(FinalQueryProgress::Committed(round)) if round == expected => Ok(()),
        Some(FinalQueryProgress::Aborted(round)) if round == expected => {
            Err(Failure::new("final_round_aborted", format!("final query {index} aborted")))
        }
        _ => Err(Failure::new("final_commit_unverified",
            format!("missing matching closure and commit for final query {index}"))),
    }
}

/// Run one bounded, explicit trusted-local-operator-transcript session.
pub fn run(args: &[String]) -> i32 {
    let options = match parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => { println!("{USAGE}"); return 0; }
        Err(why) => { eprintln!("hr-host: voice-query: {why}\n{USAGE}"); return EXIT_USAGE; }
    };
    let mut out = std::io::stdout().lock();
    let clock = Arc::new(MonotonicClock::new());
    let text = match std::fs::read_to_string(&options.config) {
        Ok(text) => text,
        Err(why) => return emit_failure(&mut out, &Failure::new("config_io", format!("cannot read host config: {why}")), options.queries.len(), 0, 0),
    };
    let opened_at = clock.now_us();
    let (config, resolved) = match HostConfig::check(&text, opened_at) {
        Ok(checked) => checked,
        Err(errors) => {
            let typed = errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
            return emit_failure(&mut out, &Failure::new("config_invalid", typed), options.queries.len(), 0, 0);
        }
    };
    if let Err(failure) = offline_restrictions(&config, &resolved) {
        return emit_failure(&mut out, &failure, options.queries.len(), 0, 0);
    }
    // Framing and every transcript must pass before constructing a Host.
    let resolved_queries = match options.queries.resolve(options.stdin_timeout_ms) {
        Ok(queries) => queries,
        Err(failure) => return emit_failure(&mut out, &failure, options.queries.len(), 0, 0),
    };
    let expected_provider = resolved.model.as_ref().and_then(|model| match model { ResolvedModel::Script { provider, .. } => Some(provider.clone()), _ => None }).unwrap_or_default();
    let expected_model = resolved.model.as_ref().map(|model| model.model().to_owned()).unwrap_or_default();
    let voice_channel = config.voice.channel.clone();
    let max_utterance_bytes = config.voice.max_utterance_bytes;
    // Validate every trusted-local gate construction before a Host exists.
    // Malformed operator input can therefore never be reported as a request.
    let gate = VoiceGate::local();
    let gate_method = if options.final_queries { "query_final" } else { "query" };
    let build_query = |seq, id, text: &str, at| {
        if options.final_queries {
            gate.query_final(seq, id, text, options.confidence, at)
        } else {
            gate.query(seq, id, text, options.confidence, at)
        }
    };
    for (index, (utterance_id, transcript)) in resolved_queries.iter().enumerate() {
        let seq = (index + 1) as u64;
        if let Err(error) = build_query(seq, *utterance_id, transcript, 0) {
            return emit_failure(&mut out,
                &Failure::new(error.code(), format!("VoiceGate::{gate_method} rejected query {index} (seq {seq}, utterance {utterance_id}): {error}; no Host was constructed and no request was sent")),
                options.queries.len(), 0, 0);
        }
    }
    // Actual in-process ScriptedTransport: records real ModelRequests and sends
    // only Completed. No model script file, HTTP, provider SDK, key or network.
    let script = ScriptedTransport::repeating(vec![Step::Event(TransportEvent::Completed { usage: None })]);
    let bus = EventBus::new(4096);
    let deps = HostDeps {
        device: Arc::new(RecordingDevice::default()),
        output: Arc::new(NullOutput),
        model: Some(Arc::new(script.clone()) as Arc<dyn ModelTransport + Send + Sync>),
        bus,
        programs: Default::default(),
        runners: Vec::new(),
        clock: clock.clone() as Arc<dyn Clock>,
    };
    let mut host = match Host::try_new(config, deps) {
        Ok(host) => host,
        Err(why) => return emit_failure(&mut out, &Failure::new("host_startup", why), options.queries.len(), 0, 0),
    };
    let mut processed = 0usize;
    let result = (|| -> Result<Value, Failure> {
        let plans = &resolved.triggers;
        // Ordinary subscribers may share a channel. The reserved voice lane
        // still has exactly one owner, identified by its live handle below.
        let handles = host.install_static_group(plans, GroupSubscriptions::Shared, clock.now_us())
            .map_err(|error| match error {
                StaticGroupError::Managed { index } => Failure::new("unsupported_managed_trigger",
                    format!("Trigger {} is managed; offline voice-query supports static Triggers only", plans[index].id)),
                StaticGroupError::Registration(GroupRegistrationError::Registration { index, error }) => {
                    Failure::new("trigger_registration_refused", format!("{}: {error}", plans[index].id))
                }
                StaticGroupError::Grant { reason, .. } => Failure::new("grant_refused", reason),
                other => Failure::new("trigger_registration_refused", other.to_string()),
            })?;
        let scene_deadline = Instant::now() + Duration::from_secs(5);
        while !host.scene().observed {
            if Instant::now() >= scene_deadline { return Err(Failure::new("scene_unobserved", "in-process recording device did not produce the startup scene within 5s; no request synthesized")); }
            host.step(clock.now_us());
            std::thread::sleep(Duration::from_millis(1));
        }
        let owner_label = host.kernel().voice_binding().and_then(|owner| {
            handles.into_iter().zip(plans).find_map(|(handle, plan)| (handle == owner).then(|| plan.id.clone()))
        });
        let mut accepted = 0usize;
        let mut duplicates = 0usize;
        for (index, (utterance_id, transcript)) in resolved_queries.iter().enumerate() {
            let seq = (index + 1) as u64;
            let at_us = clock.now_us();
            let indication = build_query(seq, *utterance_id, transcript, at_us)
                .map_err(|error| Failure::new(error.code(), format!("VoiceGate::{gate_method} rejected query {index}: {error}")))?;
            let before_requests = script.requests().len();
            let ack = host.voice_indication(indication, clock.now_us());
            processed = index + 1;
            match ack.kind {
                VoiceAckKind::Accepted => {
                    let round = ack.round.ok_or_else(|| Failure::new("voice_ack_mismatch",
                        format!("accepted voice query {index} has no round; no request accepted")))?;
                    let (expected_text, original_bytes, truncated) = truncate_utterance(transcript, max_utterance_bytes);
                    let request = wait_for_one_request(&mut host, &clock, &script, before_requests, index)?;
                    if request.provider != expected_provider || request.model != expected_model {
                        return Err(Failure::new("request_route_mismatch", format!("actual request route `{}/{}` differs from configured script declaration `{expected_provider}/{expected_model}`", request.provider, request.model)));
                    }
                    let payload = extract_voice_query(&request)?;
                    verify_voice_payload(&payload, seq, *utterance_id, &expected_text, original_bytes, truncated, options.confidence, at_us)?;
                    if ack.seq != seq || ack.utterance_id != *utterance_id || ack.text_bytes != Some(expected_text.len()) || ack.original_bytes != Some(original_bytes) || ack.truncated != truncated {
                        return Err(Failure::new("voice_ack_mismatch", format!("Host voice ack bounds differ from the verified request payload for query {index}")));
                    }
                    let owner = owner_label.clone().ok_or_else(|| Failure::new("voice_owner_missing", "accepted voice query has no live voice owner label"))?;
                    let mut record = json!({
                        "schema": SCHEMA, "event": "voice_request", "mode": MODE, "offline_scripted": true, "diagnostic_only": false,
                        "query_index": index, "seq": seq, "utterance_id": utterance_id, "owner_trigger": owner, "channel": voice_channel,
                        "at_us": at_us, "round": ack.round, "ack_kind": "accepted", "ack_reason": ack.reason,
                        "original_bytes": original_bytes, "request_text_bytes": expected_text.len(), "truncated": truncated,
                        "original_text_sha256": hex_bytes(&sha256(transcript.as_bytes())), "request_text_sha256": hex_bytes(&sha256(expected_text.as_bytes())),
                        "confidence": options.confidence, "request_index": before_requests, "requests_so_far": before_requests + 1,
                        "provider": request.provider, "model": request.model, "request_voice_query_count": 1,
                        "request_transcript_verified": true, "route_verified": true,
                    });
                    if options.final_queries {
                        let progress = final_query_progress(&ack, &host.bus().snapshot(0));
                        require_final_commit(index, round, progress)?;
                        record["query_final"] = json!(true);
                        record["round_status"] = json!("committed");
                    }
                    emit(&mut out, &record).map_err(|error| Failure::new("output_io", format!("cannot write voice request record: {error}")))?;
                    accepted += 1;
                }
                VoiceAckKind::Duplicate if !options.final_queries => {
                    let after = script.requests().len();
                    if after != before_requests {
                        return Err(Failure::new("unexpected_requests", format!("Duplicate voice query {index} produced {} unexpected transport request(s); no fake success", after - before_requests)));
                    }
                    let record = json!({
                        "schema": SCHEMA, "event": "duplicate", "mode": MODE, "offline_scripted": true, "diagnostic_only": false,
                        "query_index": index, "seq": seq, "utterance_id": utterance_id, "owner_trigger": owner_label, "channel": voice_channel,
                        "at_us": at_us, "ack_kind": "duplicate", "ack_reason": ack.reason, "queue_len": ack.queue_len,
                        "requests_so_far": after, "new_requests": 0, "request_index": null,
                    });
                    emit(&mut out, &record).map_err(|error| Failure::new("output_io", format!("cannot write duplicate record: {error}")))?;
                    duplicates += 1;
                }
                VoiceAckKind::Rejected => {
                    let reason = ack.reason.as_deref().unwrap_or("unspecified");
                    return Err(Failure::new("voice_rejected", format!("Host::voice_indication rejected query {index}: {reason}; no request emitted")));
                }
                other => {
                    let reason = ack.reason.as_deref().unwrap_or("unspecified");
                    return Err(Failure::new("voice_ack_not_accepted", format!("Host::voice_indication returned {other:?} ({reason}) for query {index}; only an immediately accepted query can produce the one-shot request")));
                }
            }
        }
        if !host.rounds().is_empty() || !host.llm_rounds().is_empty() {
            return Err(Failure::new("rounds_not_settled", "voice-query rounds remained active after every request was verified; no success summary synthesized"));
        }
        let (rounds, requests) = host.model_counters();
        if script.requests().len() != accepted || requests as usize != accepted || rounds as usize != accepted {
            return Err(Failure::new("request_count_mismatch", format!("actual transport requests {}, host model requests {requests}, host model rounds {rounds}, accepted voice queries {accepted}; no fake success", script.requests().len())));
        }
        let owner = owner_label.ok_or_else(|| Failure::new("voice_owner_missing", "successful voice queries have no live voice owner label"))?;
        let mut summary = json!({
            "schema": SCHEMA, "event": "summary", "mode": MODE, "offline_scripted": true, "diagnostic_only": false, "status": "ok",
            "voice_enabled": true, "voice_owner": owner, "channel": voice_channel,
            "queries": resolved_queries.len(), "accepted": accepted, "duplicates": duplicates, "rejected": 0,
            "requests": script.requests().len(), "host_model_requests": requests, "host_model_rounds": rounds,
            "provider": expected_provider, "model": expected_model, "route_verified": true, "request_transcript_verified": true,
            "transport": "in-process ScriptedTransport Completed only (no HTTP/network/key/tool calls)",
            "clock": "std::time::Instant-backed MonotonicClock",
            "at_us_semantics": "elapsed microseconds at the trusted local operator voice_indication; not microphone/hardware capture, ASR timestamp, wall-clock or pacing",
            "asr_or_microphone": false, "transcript_printed": false,
        });
        if options.final_queries {
            summary["final_committed"] = json!(accepted);
        }
        Ok(summary)
    })();
    host.shutdown();
    match result {
        Ok(summary) => {
            if let Err(error) = emit(&mut out, &summary) {
                eprintln!("hr-host: voice-query: cannot write summary: {error}");
                return 1;
            }
            0
        }
        Err(failure) => {
            let requests = script.requests().len();
            emit_failure(&mut out, &failure, options.queries.len(), processed, requests)
        }
    }
}

#[test]
fn final_commit_requires_evidence_for_the_accepted_round() {
    use FinalQueryProgress::{Aborted, Committed, Finalized, Started};
    assert!(require_final_commit(0, 7, Some(Committed(7))).is_ok());
    assert_eq!(require_final_commit(0, 7, Some(Aborted(7))).unwrap_err().kind, "final_round_aborted");
    for evidence in [None, Some(Finalized), Some(Started(7)), Some(Committed(8)), Some(Aborted(8))] {
        assert_eq!(require_final_commit(0, 7, evidence).unwrap_err().kind, "final_commit_unverified");
    }
}
