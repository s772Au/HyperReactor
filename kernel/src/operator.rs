//! Trusted, explicitly enabled local AnyMatching operator control plane.
//!
//! The live `hr-host` process owns the Host and its `AnyTaskOperator` capability.
//! This module adds nothing to the model tool registry and exposes no Host
//! method to a model or page. When the binary is not explicitly configured
//! with an operator port, token file and actor, no socket is bound and no
//! operator route or runtime exists.
//!
//! The optional transport is a native HTTP/1.1 JSON endpoint bound only to
//! `127.0.0.1`. Network threads only read bounded bytes and hand them to the
//! Host control thread. The control thread alone holds the operator capability
//! minted with `Host::authorize_any_task_operator`, checks the operator token,
//! validates the closed request schema, and invokes the existing Host
//! lifecycle methods. Rejections are returned as fixed JSON codes and are
//! recorded on the existing event bus without a second ledger. Tokens, raw
//! authorization headers and request bodies are never logged or put in events.

use crate::host::Host;
use crate::host::any_lifecycle::{AnyTaskDecision, AnyTaskOperator, AnyTaskRefusal};
use crate::obs::EventKind;
use crate::targets::{Resolution, TaskKey};
use crate::tracking::Identity;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// The only request target served by the optional operator listener.
pub const OPERATOR_PATH: &str = "/operator/v1";
/// Operator tokens are provisioned as high-entropy local secrets, never argv.
pub const MIN_OPERATOR_TOKEN_BYTES: usize = 32;
pub const MAX_OPERATOR_TOKEN_BYTES: usize = 512;
pub const MAX_OPERATOR_TOKEN_FILE_BYTES: u64 = 1024;
/// Maximum JSON request body; the accepted commands are much smaller.
pub const MAX_OPERATOR_BODY_BYTES: usize = 2048;
const MAX_OPERATOR_REQUEST_LINE_BYTES: usize = 2048;
const MAX_OPERATOR_HEADER_BYTES: usize = 4096;
const MAX_OPERATOR_HEADERS: usize = 32;
const MAX_OPERATOR_CONNECTIONS: usize = 16;
const MAX_OPERATOR_PENDING: usize = 32;
const OPERATOR_IO_TIMEOUT: Duration = Duration::from_secs(3);
/// Nonblocking reads that would block wait in short bounded slices while the
/// same absolute Instant deadline remains authoritative.
const OPERATOR_READ_POLL: Duration = Duration::from_millis(2);
const OPERATOR_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Pending reply state. Worker timeout and Host poll race only through this
/// compare-exchange: exactly one of them may own the request.
const OPERATOR_PENDING_WAITING: u8 = 0;
const OPERATOR_PENDING_HANDLED: u8 = 1;
const OPERATOR_PENDING_CANCELED: u8 = 2;

fn wipe_vec(bytes: &mut Vec<u8>) {
    let capacity = bytes.capacity();
    let pointer = bytes.as_mut_ptr();
    for index in 0..capacity {
        // SAFETY: indices 0..capacity are inside this Vec's allocation. u8 has
        // no invalid bit patterns, including for not-yet-initialized capacity.
        unsafe { std::ptr::write_volatile(pointer.add(index), 0); }
    }
    // SAFETY: every byte is initialized (zero) after the overwrite; length 0
    // is valid. The capacity remains allocated and can then be dropped safely.
    unsafe { bytes.set_len(0); }
    std::sync::atomic::compiler_fence(Ordering::SeqCst);
}

fn wipe_string(value: &mut String) {
    // SAFETY: replacing every byte with 0 keeps the string valid UTF-8 and the
    // following wipe_vec clears its length before normal drop.
    wipe_vec(unsafe { value.as_mut_vec() });
}

/// Wipe a caller-owned operator token buffer before an early return or drop.
pub fn wipe_operator_secret(bytes: &mut Vec<u8>) {
    wipe_vec(bytes);
}

fn wipe_authorization_headers(headers: &mut Vec<(String, String)>) {
    for (name, value) in headers.iter_mut() {
        if name == "authorization" {
            wipe_string(value);
        }
    }
}

/// Why the explicit operator runtime could not be created. No variant ever
/// contains token bytes or a token file body.
#[derive(Debug)]
pub enum OperatorStartError {
    InvalidToken,
    InvalidTokenFile(&'static str),
    InvalidActor,
    Bind(String),
}

impl fmt::Display for OperatorStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToken => f.write_str("operator token must be a bounded high-entropy printable ASCII secret"),
            Self::InvalidTokenFile(reason) => f.write_str(reason),
            Self::InvalidActor => f.write_str("operator actor is not a bounded ASCII audit token"),
            Self::Bind(error) => write!(f, "cannot bind the loopback operator endpoint: {error}"),
        }
    }
}

impl std::error::Error for OperatorStartError {}

fn valid_operator_token(token: &[u8]) -> bool {
    (MIN_OPERATOR_TOKEN_BYTES..=MAX_OPERATOR_TOKEN_BYTES).contains(&token.len())
        && token.iter().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(*byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
        })
}

/// Read a locally provisioned secret from a regular file of bounded size.
/// Only trailing CR/LF line endings are stripped. The bytes stay in memory
/// for constant-time comparison and are never printed, logged or audited.
pub fn read_operator_token_file(path: &Path) -> Result<Vec<u8>, OperatorStartError> {
    let file = std::fs::File::open(path)
        .map_err(|_| OperatorStartError::InvalidTokenFile("the operator token file cannot be opened"))?;
    let metadata = file
        .metadata()
        .map_err(|_| OperatorStartError::InvalidTokenFile("the operator token file metadata cannot be read"))?;
    if !metadata.is_file() || metadata.len() > MAX_OPERATOR_TOKEN_FILE_BYTES {
        return Err(OperatorStartError::InvalidTokenFile(
            "the operator token must be a regular file no larger than 1024 bytes",
        ));
    }
    let mut bytes = Vec::new();
    if file.take(MAX_OPERATOR_TOKEN_FILE_BYTES + 1).read_to_end(&mut bytes).is_err() {
        wipe_vec(&mut bytes);
        return Err(OperatorStartError::InvalidTokenFile("the operator token file cannot be read"));
    }
    if bytes.len() as u64 > MAX_OPERATOR_TOKEN_FILE_BYTES {
        wipe_vec(&mut bytes);
        return Err(OperatorStartError::InvalidTokenFile(
            "the operator token must be a regular file no larger than 1024 bytes",
        ));
    }
    while bytes.last().is_some_and(|byte| *byte == b'\n' || *byte == b'\r') {
        bytes.pop();
    }
    if !valid_operator_token(&bytes) {
        wipe_vec(&mut bytes);
        return Err(OperatorStartError::InvalidToken);
    }
    Ok(bytes)
}

/// A loopback-only operator endpoint plus the capability used by the control
/// thread. It is intentionally not created by `Host` or `HostConfig`; the live
/// binary constructs it only after an explicit complete CLI opt-in.
pub struct OperatorRuntime {
    operator: AnyTaskOperator,
    token: Vec<u8>,
    server: OperatorServer,
}

impl OperatorRuntime {
    /// Mint the capability for this Host and bind `127.0.0.1:<port>`. Port 0
    /// asks the operating system for a free port, which is useful for local
    /// harnesses. This is called on the Host control thread.
    pub fn start(
        host: &mut Host,
        actor: &str,
        mut token: Vec<u8>,
        port: u16,
    ) -> Result<Self, OperatorStartError> {
        if !valid_operator_token(&token) {
            wipe_vec(&mut token);
            return Err(OperatorStartError::InvalidToken);
        }
        let operator = match host.authorize_any_task_operator(actor) {
            Ok(operator) => operator,
            Err(_) => {
                wipe_vec(&mut token);
                return Err(OperatorStartError::InvalidActor);
            }
        };
        let server = match OperatorServer::bind(port, host.stop_handle()) {
            Ok(server) => server,
            Err(error) => {
                let _ = host.revoke_any_task_operator(&operator);
                wipe_vec(&mut token);
                return Err(OperatorStartError::Bind(error.to_string()));
            }
        };
        Ok(Self {
            operator,
            token,
            server,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.server.local_addr()
    }

    /// The non-secret endpoint printed by `hr-host` when the plane is enabled.
    pub fn endpoint(&self) -> String {
        format!("http://{}{}", self.local_addr(), OPERATOR_PATH)
    }

    pub fn actor(&self) -> &str {
        self.operator.actor()
    }

    /// Handle all completed reads on this Host pass. Only this method touches
    /// the capability and the Host; it must be called by the control thread.
    /// Returns how many pending requests were answered.
    pub fn poll(&mut self, host: &mut Host, now: u64) -> usize {
        let pending = self.server.take_pending();
        let mut handled = 0;
        for mut item in pending {
            // Worker reply timeout and Host poll race only through this CAS.
            // A canceled request is dropped WITHOUT handle(), so it cannot
            // mutate the ledger, emit tool success events, or audit access.
            if item
                .state
                .compare_exchange(
                    OPERATOR_PENDING_WAITING,
                    OPERATOR_PENDING_HANDLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                item.request.wipe_secrets();
                continue;
            }
            let response = self.handle(host, &mut item.request, now);
            item.request.wipe_secrets();
            let _ = item.reply.send(response);
            handled += 1;
        }
        handled
    }

    /// Close the listener and revoke this runtime's Host capability. The
    /// caller should then drop the runtime; repeated shutdown is harmless.
    pub fn shutdown(&mut self, host: &mut Host) {
        self.server.shutdown();
        let _ = host.revoke_any_task_operator(&self.operator);
        wipe_vec(&mut self.token);
    }

    fn handle(&mut self, host: &mut Host, request: &mut OperatorWireRequest, now: u64) -> OperatorResponse {
        if request.method != "POST" {
            return self.refuse(host, now, "unknown", "MethodNotAllowed", false, None, 405);
        }
        if request.target != OPERATOR_PATH {
            return self.refuse(host, now, "unknown", "NotFound", false, None, 404);
        }
        let Some(host_header) = single_header(&request.headers, "host") else {
            return self.refuse(host, now, "unknown", "InvalidHost", false, None, 400);
        };
        if !operator_host_allowed(host_header, self.local_addr().port()) {
            return self.refuse(host, now, "unknown", "ForbiddenHost", false, None, 403);
        }
        // This is a native-only endpoint. Browsers always attach Origin on
        // cross-origin traffic; any browser-originated request is refused,
        // including a loopback origin, rather than relying on CORS preflight.
        if request.headers.iter().any(|(name, _)| name == "origin") {
            return self.refuse(host, now, "unknown", "OriginNotAllowed", false, None, 403);
        }
        if single_header(&request.headers, "x-hrt-operator") != Some("1") {
            return self.refuse(host, now, "unknown", "ForbiddenOperatorHeader", false, None, 403);
        }
        let supplied =
            single_header(&request.headers, "authorization").and_then(|value| value.strip_prefix("Bearer "));
        let authorized = supplied.is_some_and(|value| constant_time_token_eq(&self.token, value.as_bytes()));
        if !authorized {
            return self.refuse(host, now, "unknown", "Unauthorized", false, None, 401);
        }
        let Some(command) = parse_operator_command(&request.body) else {
            return self.refuse(host, now, "unknown", "InvalidRequest", true, None, 400);
        };
        match command {
            OperatorCommand::List => {
                let entries: Vec<Value> = host
                    .any_quarantined()
                    .into_iter()
                    .map(|(task, member)| {
                        json!({
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "member_namespace": member.id.namespace,
                            "member_object": member.id.object,
                            "member_generation": member.id.generation,
                            "quarantine_reason": member.reason.name(),
                            "since_us": member.since_us,
                        })
                    })
                    .collect();
                let count = entries.len();
                self.emit_access(host, now, "list", None, None);
                response_json(200, &json!({"ok": true, "operation": "list", "count": count, "entries": entries}))
            }
            OperatorCommand::Stats { task } => {
                let stats = host.any_task_stats(task);
                // Operator-visible held count covers every scene: old-scene
                // reservations retained after switch/seal still gate confirm and
                // release as InFlight until they settle Stale/timeout. Core
                // Host::any_task_stats(task).held remains current-scene only.
                let held = host.any_task_in_flight(task);
                if stats.consumed == 0
                    && stats.quarantined == 0
                    && held == 0
                    && stats.last_active_us.is_none()
                {
                    return self.refuse(host, now, "stats", "UnknownTask", true, Some(task), 404);
                }
                self.emit_access(host, now, "stats", Some(task), None);
                response_json(
                    200,
                    &json!({
                        "ok": true,
                        "operation": "stats",
                        "task_scope": task.scope,
                        "task_id": task.id,
                        "stats": {
                            "consumed": stats.consumed,
                            "quarantined": stats.quarantined,
                            "held": held,
                            "last_active_us": stats.last_active_us,
                        },
                    }),
                )
            }
            OperatorCommand::Confirm { task } => {
                let decision = match host.any_task_confirm(&self.operator, task, now) {
                    Ok(decision) => decision,
                    Err(refusal) => {
                        return self.refuse(host, now, "confirm", refusal_name(refusal), true, Some(task), refusal_status(refusal));
                    }
                };
                let (name, body) = match decision {
                    AnyTaskDecision::Confirmed { consumed } => (
                        "Confirmed",
                        json!({
                            "ok": true,
                            "operation": "confirm",
                            "decision": "Confirmed",
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "consumed": consumed,
                        }),
                    ),
                    _ => {
                        return self.refuse(host, now, "confirm", "UnexpectedDecision", true, Some(task), 500);
                    }
                };
                self.emit_access(host, now, "confirm", Some(task), Some(name));
                response_json(200, &body)
            }
            OperatorCommand::Release { task } => {
                let decision = match host.any_task_release(&self.operator, task, now) {
                    Ok(decision) => decision,
                    Err(refusal) => {
                        return self.refuse(host, now, "release", refusal_name(refusal), true, Some(task), refusal_status(refusal));
                    }
                };
                let (name, body) = match decision {
                    AnyTaskDecision::Released { consumed, quarantined } => (
                        "Released",
                        json!({
                            "ok": true,
                            "operation": "release",
                            "decision": "Released",
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "consumed": consumed,
                            "quarantined": quarantined,
                        }),
                    ),
                    _ => {
                        return self.refuse(host, now, "release", "UnexpectedDecision", true, Some(task), 500);
                    }
                };
                self.emit_access(host, now, "release", Some(task), Some(name));
                response_json(200, &body)
            }
            OperatorCommand::Resolve { task, member, resolution } => {
                let decision = match host.any_task_resolve_quarantine(&self.operator, task, member, resolution, now) {
                    Ok(decision) => decision,
                    Err(refusal) => {
                        return self.refuse(host, now, "resolve", refusal_name(refusal), true, Some(task), refusal_status(refusal));
                    }
                };
                let (name, body) = match decision {
                    AnyTaskDecision::QuarantineResolved { resolution } => (
                        "QuarantineResolved",
                        json!({
                            "ok": true,
                            "operation": "resolve",
                            "decision": "QuarantineResolved",
                            "task_scope": task.scope,
                            "task_id": task.id,
                            "member_namespace": member.namespace,
                            "member_object": member.object,
                            "member_generation": member.generation,
                            "resolution": resolution.name(),
                        }),
                    ),
                    _ => {
                        return self.refuse(host, now, "resolve", "UnexpectedDecision", true, Some(task), 500);
                    }
                };
                self.emit_access(host, now, "resolve", Some(task), Some(name));
                response_json(200, &body)
            }
        }
    }

    fn emit_access(&self, host: &mut Host, now: u64, operation: &'static str, task: Option<TaskKey>, decision: Option<&'static str>) {
        let mut data = json!({
            "actor": self.operator.actor(),
            "operation": operation,
            "result": "ok",
        });
        if let Some(task) = task {
            data["task_scope"] = json!(task.scope);
            data["task_id"] = json!(task.id);
        }
        if let Some(decision) = decision {
            data["decision"] = json!(decision);
        }
        host.bus().emit(now, EventKind::Other("operator.access".to_owned()), None, None, data);
    }

    #[allow(clippy::too_many_arguments)]
    fn refuse(&self, host: &mut Host, now: u64, operation: &'static str, reason: &'static str, authenticated: bool, task: Option<TaskKey>, status: u16) -> OperatorResponse {
        let mut data = json!({
            "operation": operation,
            "reason": reason,
            "authenticated": authenticated,
        });
        if authenticated {
            data["actor"] = json!(self.operator.actor());
        }
        if let Some(task) = task {
            data["task_scope"] = json!(task.scope);
            data["task_id"] = json!(task.id);
        }
        host.bus().emit(now, EventKind::Other("operator.refused".to_owned()), None, None, data);
        response_json(status, &json!({"ok": false, "operation": operation, "error": reason}))
    }
}

impl Drop for OperatorRuntime {
    fn drop(&mut self) {
        self.server.shutdown();
        wipe_vec(&mut self.token);
    }
}

fn constant_time_token_eq(expected: &[u8], supplied: &[u8]) -> bool {
    let mut different = expected.len() ^ supplied.len();
    let count = expected.len().max(supplied.len());
    for index in 0..count {
        let left = expected.get(index).copied().unwrap_or(0);
        let right = supplied.get(index).copied().unwrap_or(0);
        different |= usize::from(left ^ right);
    }
    different == 0
}

fn single_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let mut values = headers
        .iter()
        .filter(|(header_name, _)| header_name == name)
        .map(|(_, value)| value.as_str());
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn operator_host_allowed(host: &str, port: u16) -> bool {
    let (name, port_part) = match host.rsplit_once(':') {
        Some((name, port_part)) => (name, Some(port_part)),
        None => (host, None),
    };
    if name.eq_ignore_ascii_case("127.0.0.1") || name.eq_ignore_ascii_case("localhost") {
        match port_part {
            Some(value) => value.parse::<u16>().is_ok_and(|given| given == port),
            None => port == 80,
        }
    } else {
        false
    }
}

fn refusal_name(refusal: AnyTaskRefusal) -> &'static str {
    match refusal {
        AnyTaskRefusal::Unauthorized => "Unauthorized",
        AnyTaskRefusal::InvalidActor => "InvalidActor",
        AnyTaskRefusal::NoActiveSet => "NoActiveSet",
        AnyTaskRefusal::InFlight => "InFlight",
        AnyTaskRefusal::Quarantined => "Quarantined",
        AnyTaskRefusal::NothingToConfirm => "NothingToConfirm",
        AnyTaskRefusal::NothingToRelease => "NothingToRelease",
        AnyTaskRefusal::NotQuarantined => "NotQuarantined",
    }
}

fn refusal_status(refusal: AnyTaskRefusal) -> u16 {
    match refusal {
        AnyTaskRefusal::Unauthorized => 401,
        AnyTaskRefusal::InvalidActor => 400,
        AnyTaskRefusal::NoActiveSet => 404,
        AnyTaskRefusal::InFlight
        | AnyTaskRefusal::Quarantined
        | AnyTaskRefusal::NothingToConfirm
        | AnyTaskRefusal::NothingToRelease
        | AnyTaskRefusal::NotQuarantined => 409,
    }
}

enum OperatorCommand {
    List,
    Stats { task: TaskKey },
    Confirm { task: TaskKey },
    Release { task: TaskKey },
    Resolve { task: TaskKey, member: Identity, resolution: Resolution },
}

fn present_str<'de, D>(deserializer: D) -> Result<Option<Option<Cow<'de, str>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<Cow<'de, str>>::deserialize(deserializer)?))
}

fn present_u64<'de, D>(deserializer: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<u64>::deserialize(deserializer)?))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawOperatorCommand<'a> {
    #[serde(borrow, deserialize_with = "present_str")]
    op: Option<Option<Cow<'a, str>>>,
    #[serde(deserialize_with = "present_u64")]
    task_scope: Option<Option<u64>>,
    #[serde(deserialize_with = "present_u64")]
    task_id: Option<Option<u64>>,
    #[serde(deserialize_with = "present_u64")]
    member_namespace: Option<Option<u64>>,
    #[serde(deserialize_with = "present_u64")]
    member_object: Option<Option<u64>>,
    #[serde(deserialize_with = "present_u64")]
    member_generation: Option<Option<u64>>,
    #[serde(borrow, deserialize_with = "present_str")]
    resolution: Option<Option<Cow<'a, str>>>,
}

fn parse_operator_command(body: &[u8]) -> Option<OperatorCommand> {
    let raw: RawOperatorCommand<'_> = serde_json::from_slice(body).ok()?;
    let operation = raw.op.flatten()?;
    match operation.as_ref() {
        "list" => {
            if raw.task_scope.is_some()
                || raw.task_id.is_some()
                || raw.member_namespace.is_some()
                || raw.member_object.is_some()
                || raw.member_generation.is_some()
                || raw.resolution.is_some()
            {
                return None;
            }
            Some(OperatorCommand::List)
        }
        "stats" | "confirm" | "release" => {
            if raw.member_namespace.is_some()
                || raw.member_object.is_some()
                || raw.member_generation.is_some()
                || raw.resolution.is_some()
            {
                return None;
            }
            let task = TaskKey {
                scope: raw.task_scope.flatten()?,
                id: raw.task_id.flatten()?,
            };
            match operation.as_ref() {
                "stats" => Some(OperatorCommand::Stats { task }),
                "confirm" => Some(OperatorCommand::Confirm { task }),
                "release" => Some(OperatorCommand::Release { task }),
                _ => unreachable!(),
            }
        }
        "resolve" => {
            let task = TaskKey {
                scope: raw.task_scope.flatten()?,
                id: raw.task_id.flatten()?,
            };
            let member = Identity {
                namespace: raw.member_namespace.flatten()?,
                object: raw.member_object.flatten()?,
                generation: raw.member_generation.flatten()?,
            };
            let resolution = match raw.resolution.flatten()?.as_ref() {
                "released" => Resolution::Released,
                "consumed" => Resolution::Consumed,
                _ => return None,
            };
            Some(OperatorCommand::Resolve {
                task,
                member,
                resolution,
            })
        }
        _ => None,
    }
}

#[derive(Clone)]
struct OperatorResponse {
    status: u16,
    body: Vec<u8>,
}

fn response_json(status: u16, value: &Value) -> OperatorResponse {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| br#"{"ok":false,"error":"SerializationFailed"}"#.to_vec());
    OperatorResponse { status, body }
}

fn unavailable_response() -> OperatorResponse {
    OperatorResponse {
        status: 503,
        body: br#"{"ok":false,"error":"OperatorUnavailable"}"#.to_vec(),
    }
}

/// While HTTP headers are being parsed, every early return drops this guard
/// and wipes any Authorization value instead of releasing a token buffer as-is.
/// `take` disarms the guard when ownership moves to the pending request.
struct WipeHeaders(Vec<(String, String)>);

/// A parsed header line may itself contain the Authorization secret before it
/// is split into an owned header value. Wipe that temporary copy on every path.
struct SensitiveLine(String);

impl Drop for SensitiveLine {
    fn drop(&mut self) {
        wipe_string(&mut self.0);
    }
}

impl WipeHeaders {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn take(mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.0)
    }
}

impl Deref for WipeHeaders {
    type Target = Vec<(String, String)>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for WipeHeaders {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for WipeHeaders {
    fn drop(&mut self) {
        wipe_authorization_headers(&mut self.0);
    }
}

struct OperatorWireRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl OperatorWireRequest {
    fn wipe_secrets(&mut self) {
        wipe_authorization_headers(&mut self.headers);
    }
}

struct OperatorPending {
    request: OperatorWireRequest,
    reply: mpsc::SyncSender<OperatorResponse>,
    /// WAITING -> HANDLED (Host poll owns execution) or WAITING -> CANCELED
    /// (reply timeout/shutdown owns refusal). Exactly one transition succeeds.
    state: Arc<AtomicU8>,
}

struct OperatorShared {
    pending: Mutex<VecDeque<OperatorPending>>,
    stop: AtomicBool,
    active: AtomicUsize,
    wake: crate::host::StopHandle,
}

impl OperatorShared {
    fn submit(&self, pending: OperatorPending) -> Result<(), OperatorPending> {
        if self.stop.load(Ordering::Acquire) {
            return Err(pending);
        }
        let mut queue = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.len() >= MAX_OPERATOR_PENDING {
            return Err(pending);
        }
        queue.push_back(pending);
        drop(queue);
        self.wake.wake();
        Ok(())
    }

    fn take_pending(&self) -> Vec<OperatorPending> {
        let mut queue = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *queue).into_iter().collect()
    }

    fn drain_unavailable(&self) {
        for mut pending in self.take_pending() {
            let claimed = pending
                .state
                .compare_exchange(
                    OPERATOR_PENDING_WAITING,
                    OPERATOR_PENDING_CANCELED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok();
            pending.request.wipe_secrets();
            if claimed {
                let _ = pending.reply.send(unavailable_response());
            }
        }
    }
}

struct OperatorServer {
    shared: Arc<OperatorShared>,
    address: SocketAddr,
    accept: Option<JoinHandle<()>>,
}

impl OperatorServer {
    fn bind(port: u16, wake: crate::host::StopHandle) -> std::io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let shared = Arc::new(OperatorShared {
            pending: Mutex::new(VecDeque::new()),
            stop: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            wake,
        });
        let loop_shared = shared.clone();
        let accept = thread::Builder::new()
            .name("hrt-operator-accept".to_owned())
            .spawn(move || accept_loop(listener, loop_shared))?;
        Ok(Self { shared, address, accept: Some(accept) })
    }

    fn local_addr(&self) -> SocketAddr {
        self.address
    }

    fn take_pending(&self) -> Vec<OperatorPending> {
        self.shared.take_pending()
    }

    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.drain_unavailable();
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        self.shared.drain_unavailable();
    }
}

impl Drop for OperatorServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ConnectionSlot {
    shared: Arc<OperatorShared>,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.shared.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_loop(listener: TcpListener, shared: Arc<OperatorShared>) {
    while !shared.stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                if !peer.ip().is_loopback() {
                    let mut stream = stream;
                    let _ = write_json_response(&mut stream, 403, &json!({"ok": false, "error": "ForbiddenPeer"}));
                    continue;
                }
                let previous = shared.active.fetch_add(1, Ordering::AcqRel);
                if previous >= MAX_OPERATOR_CONNECTIONS {
                    shared.active.fetch_sub(1, Ordering::AcqRel);
                    let mut stream = stream;
                    let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorBusy"}));
                    continue;
                }
                let connection_shared = shared.clone();
                let spawned = thread::Builder::new()
                    .name("hrt-operator-conn".to_owned())
                    .spawn(move || serve_operator_connection(stream, connection_shared));
                if spawned.is_err() {
                    shared.active.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

enum BoundedLine {
    Eof,
    TooLong,
    Bytes(Vec<u8>),
}

fn read_timeout_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "operator request read deadline expired")
}

fn read_would_block(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
    )
}

/// Sleep at most one short polling slice, never past the absolute deadline.
fn pause_until_next_read_poll(deadline: Instant) {
    if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !remaining.is_zero() {
            thread::sleep(remaining.min(OPERATOR_READ_POLL));
        }
    }
}

/// Read one bounded line against the SAME absolute deadline. The socket is
/// nonblocking, so a missing byte returns `WouldBlock` immediately; the loop
/// rechecks one wall-clock Instant and sleeps only a bounded slice. `SO_RCVTIMEO`
/// is deliberately not used: on the Windows target a trickling peer could keep
/// blocking recv calls alive even when the socket timeout was recomputed from
/// this deadline before each call. Receiving more bytes never resets the budget.
fn read_bounded_line(
    reader: &mut BufReader<TcpStream>,
    max: usize,
    deadline: Instant,
) -> std::io::Result<BoundedLine> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Err(read_timeout_error());
        }
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if read_would_block(&error) => {
                pause_until_next_read_poll(deadline);
                continue;
            }
            Err(error) => return Err(error),
        };
        // A read racing the deadline is not allowed to make a late line valid.
        if Instant::now() >= deadline {
            return Err(read_timeout_error());
        }
        if available.is_empty() {
            return Ok(if line.is_empty() { BoundedLine::Eof } else { BoundedLine::Bytes(line) });
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        if line.len() + take > max {
            return Ok(BoundedLine::TooLong);
        }
        let complete = available[take - 1] == b'\n';
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if complete {
            return Ok(BoundedLine::Bytes(line));
        }
    }
}

/// Read the declared body against the same absolute nonblocking deadline.
/// Partial progress never resets the wall-clock budget: each empty poll checks
/// that deadline directly and sleeps only a bounded slice.
fn read_body_before_deadline(
    reader: &mut BufReader<TcpStream>,
    body: &mut [u8],
    deadline: Instant,
) -> std::io::Result<()> {
    let mut offset = 0;
    while offset < body.len() {
        if Instant::now() >= deadline {
            return Err(read_timeout_error());
        }
        match reader.read(&mut body[offset..]) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "operator request body ended early")),
            Ok(read) => offset += read,
            Err(error) if read_would_block(&error) => {
                pause_until_next_read_poll(deadline);
                continue;
            }
            Err(error) => return Err(error),
        }
    }
    if Instant::now() >= deadline {
        return Err(read_timeout_error());
    }
    Ok(())
}

fn parse_content_length(headers: &[(String, String)]) -> Option<usize> {
    if headers.iter().any(|(name, _)| name == "transfer-encoding") {
        return None;
    }
    let mut values = headers
        .iter()
        .filter(|(name, _)| name == "content-length")
        .map(|(_, value)| value.as_str());
    let raw = values.next()?;
    if values.next().is_some() || raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok()
}

fn serve_operator_connection(stream: TcpStream, shared: Arc<OperatorShared>) {
    let _slot = ConnectionSlot { shared: shared.clone() };
    let mut stream = stream;
    let Ok(reader_stream) = stream.try_clone() else { return; };
    // One nonblocking socket for both directions. Every read loop below checks
    // the same wall-clock Instant; socket timeout rounding/restart behavior is
    // not part of the deadline. Responses switch back to blocking in the writer.
    if stream.set_nonblocking(true).is_err() || reader_stream.set_nonblocking(true).is_err() { return; }
    let deadline = Instant::now() + OPERATOR_IO_TIMEOUT;
    let mut reader = BufReader::new(reader_stream);
    let request_line = match read_bounded_line(&mut reader, MAX_OPERATOR_REQUEST_LINE_BYTES, deadline) {
        Ok(BoundedLine::Eof) => return,
        Ok(BoundedLine::TooLong) => {
            let _ = write_json_response(&mut stream, 414, &json!({"ok": false, "error": "RequestLineTooLong"}));
            return;
        }
        Ok(BoundedLine::Bytes(bytes)) => bytes,
        Err(_) => {
            let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
            return;
        }
    };
    let Ok(request_line) = String::from_utf8(request_line) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let mut parts = request_line.trim_end_matches(['\r', '\n']).split(' ');
    let Some(method) = parts.next().filter(|value| !value.is_empty()) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let Some(target) = parts.next().filter(|value| !value.is_empty()) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let Some(version) = parts.next() else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    if parts.next().is_some() || !(version == "HTTP/1.1" || version == "HTTP/1.0") {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
        return;
    };
    let method = method.to_owned();
    let target = target.to_owned();
    let mut headers = WipeHeaders::new();
    let mut header_bytes = request_line.len();
    loop {
        match read_bounded_line(&mut reader, MAX_OPERATOR_HEADER_BYTES, deadline) {
            Ok(BoundedLine::TooLong) => {
                let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "HeadersTooLarge"}));
                return;
            }
            Ok(BoundedLine::Eof) => {
                let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                return;
            }
            Ok(BoundedLine::Bytes(bytes)) => {
                header_bytes += bytes.len();
                if header_bytes > MAX_OPERATOR_HEADER_BYTES {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "HeadersTooLarge"}));
                    return;
                }
                let raw_line = match String::from_utf8(bytes) {
                    Ok(line) => line,
                    Err(error) => {
                        let mut rejected = error.into_bytes();
                        wipe_vec(&mut rejected);
                        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                        return;
                    }
                };
                let sensitive_line = SensitiveLine(raw_line);
                let line = sensitive_line.0.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    break;
                }
                // The terminating blank line is not a header: count only real
                // header lines so exactly MAX_OPERATOR_HEADERS headers fit and
                // the next one is refused.
                if headers.len() >= MAX_OPERATOR_HEADERS {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "HeadersTooLarge"}));
                    return;
                }
                let Some((name, value)) = line.split_once(':') else {
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                    return;
                };
                let name = name.trim().to_ascii_lowercase();
                let mut value = value.trim().to_owned();
                if name.is_empty()
                    || !name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_'))
                    || value.bytes().any(|byte| byte < 0x20 || byte == 0x7f)
                {
                    wipe_string(&mut value);
                    let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "BadRequest"}));
                    return;
                }
                headers.push((name, value));
            }
            Err(_) => {
                let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
                return;
            }
        }
    }
    let Some(content_length) = parse_content_length(&headers.0) else {
        let _ = write_json_response(&mut stream, 400, &json!({"ok": false, "error": "InvalidContentLength"}));
        return;
    };
    if content_length > MAX_OPERATOR_BODY_BYTES {
        // Drain a bounded prefix of the declared body before closing so a
        // normal client that already wrote a small oversized request can read
        // this 413 instead of seeing a reset because bytes were left unread.
        let mut remaining = content_length.min(MAX_OPERATOR_BODY_BYTES + 4096);
        let mut scratch = [0u8; 512];
        while remaining > 0 && Instant::now() < deadline {
            let wanted = remaining.min(scratch.len());
            match reader.read(&mut scratch[..wanted]) {
                Ok(0) => break,
                Ok(read) => remaining -= read,
                Err(error) if read_would_block(&error) => {
                    pause_until_next_read_poll(deadline);
                }
                Err(_) => break,
            }
        }
        if remaining > 0 && Instant::now() >= deadline {
            let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
            return;
        }
        let _ = write_json_response(&mut stream, 413, &json!({"ok": false, "error": "BodyTooLarge"}));
        return;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0
        && read_body_before_deadline(&mut reader, &mut body, deadline).is_err()
    {
        let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
        return;
    }
    if Instant::now() >= deadline {
        let _ = write_json_response(&mut stream, 408, &json!({"ok": false, "error": "RequestTimeout"}));
        return;
    }
    // Ownership of parsed headers moves into the pending request. Disarm the
    // parsing guard only now; all earlier returns above already wiped it.
    let headers = headers.take();
    let state = Arc::new(AtomicU8::new(OPERATOR_PENDING_WAITING));
    let (reply, receiver) = mpsc::sync_channel::<OperatorResponse>(1);
    let pending = OperatorPending {
        request: OperatorWireRequest { method, target, headers, body },
        reply,
        state: state.clone(),
    };
    if let Err(mut rejected) = shared.submit(pending) {
        rejected.request.wipe_secrets();
        let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorBusy"}));
        return;
    }
    match receiver.recv_timeout(OPERATOR_REPLY_TIMEOUT) {
        Ok(response) => {
            let _ = write_operator_response(&mut stream, &response);
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            match state.compare_exchange(
                OPERATOR_PENDING_WAITING,
                OPERATOR_PENDING_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // Cancel won: Host poll will see CANCELED and skip handle(),
                    // so the 503 is truthful: no ledger/event change occurred.
                    let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorUnavailable"}));
                }
                Err(OPERATOR_PENDING_HANDLED) => {
                    // Host claimed ownership just before the timeout. Never
                    // report 503 for work that may already be executing: wait
                    // for and relay the authoritative Host-thread response.
                    match receiver.recv() {
                        Ok(response) => {
                            let _ = write_operator_response(&mut stream, &response);
                        }
                        Err(_) => {
                            let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorUnavailable"}));
                        }
                    }
                }
                Err(_) => {
                    // Shutdown drain won the cancel and owns the unavailable reply.
                    if let Ok(response) = receiver.recv_timeout(Duration::from_millis(100)) {
                        let _ = write_operator_response(&mut stream, &response);
                    }
                }
            }
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = write_json_response(&mut stream, 503, &json!({"ok": false, "error": "OperatorUnavailable"}));
        }
    }
}

fn write_json_response(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| br#"{"ok":false}"#.to_vec());
    write_operator_response(stream, &OperatorResponse { status, body })
}

fn write_operator_response(stream: &mut TcpStream, response: &OperatorResponse) -> std::io::Result<()> {
    // Reads used a nonblocking socket with an explicit Instant deadline. Once
    // the response is ready, restore blocking writes with the bounded send
    // timeout so a tiny JSON refusal cannot be dropped merely due to EAGAIN.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(OPERATOR_IO_TIMEOUT));
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        503 => "Service Unavailable",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut head = [0u8; 256];
    let mut cursor = Cursor::new(&mut head[..]);
    write!(
        &mut cursor,
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        response.status,
        reason,
        response.body.len(),
    )?;
    let head_len = cursor.position() as usize;
    stream.write_all(&head[..head_len])?;
    stream.write_all(&response.body)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        thread,
    };

    #[test]
    fn timed_out_reply_relays_the_authoritative_response_after_the_host_claimed_it() {
        let shared = Arc::new(OperatorShared {
            pending: Mutex::new(VecDeque::new()),
            stop: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            wake: crate::host::StopHandle::new(),
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let worker_shared = shared.clone();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve_operator_connection(stream, worker_shared);
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let body = br#"{"op":"list"}"#;
        let request = format!(
            "POST {OPERATOR_PATH} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        client.write_all(request.as_bytes()).unwrap();
        client.write_all(body).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let pending = loop {
            if let Some(item) = shared.take_pending().into_iter().next() {
                break item;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not submit a pending request"
            );
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            pending.state.compare_exchange(
                OPERATOR_PENDING_WAITING,
                OPERATOR_PENDING_HANDLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ),
            Ok(OPERATOR_PENDING_WAITING)
        );
        // Leave the Host-owned reply outstanding past the worker's reply
        // timeout. The worker must not answer 503 for already claimed work.
        let started = Instant::now();
        let mut byte = [0u8; 1];
        loop {
            match client.read(&mut byte) {
                Ok(0) => panic!("worker closed the connection before the reply timeout"),
                Ok(_) => panic!("worker answered before the reply timeout"),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if started.elapsed() >= OPERATOR_REPLY_TIMEOUT + Duration::from_millis(300) {
                        break;
                    }
                }
                Err(error) => panic!("client read failed before timeout: {error}"),
            }
        }
        assert!(started.elapsed() >= OPERATOR_REPLY_TIMEOUT + Duration::from_millis(300));
        let response = OperatorResponse {
            status: 200,
            body: br#"{"ok":true,"operation":"list","count":0,"entries":[]}"#.to_vec(),
        };
        pending.reply.send(response).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8(raw).expect("HTTP response is UTF-8");
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(
            text.ends_with(r#"{"ok":true,"operation":"list","count":0,"entries":[]}"#),
            "{text}"
        );
        worker.join().unwrap();
    }
}
