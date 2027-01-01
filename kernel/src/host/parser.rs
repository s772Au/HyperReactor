//! Protocol parsers: Functions (native tool calls), Compact (short text
//! instructions) and Symbols (single characters) into `Intent` values.
//!
//! Every parser is a pure state machine: feed it transport events in order,
//! take the intents it seals, stop on the first error. It never executes,
//! authorizes or validates against the device. `docs/PROTOCOLS.md` is the
//! normative description of the three protocols and of the unified JSON
//! command mode implemented here.
//!
//! `Event` mirrors the `TransportEvent` of `docs/ARCHITECTURE.md` section 8.
//! It is declared locally because the transport module is owned by another
//! task; the host maps one onto the other. The transport sequence number is
//! passed beside the event, not inside it.
//!
//! Owned by task T05a. See `docs/ARCHITECTURE.md` section 6.
use super::intent::{
    Effect, Intent, IntentKind, MAX_INTENTS, MAX_INTENT_BYTES, Op, Target,
};
use crate::inference::Protocol;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

mod command;

use command::{Command, command_for_tool};
pub(super) use command::macro_reference;

/// Local stand-in for the transport event of `docs/ARCHITECTURE.md` section 8.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    TextDelta(String),
    ItemAdded(Value),
    ItemDone(Value),
    FunctionArgsDelta { call_id: String, delta: String },
    FunctionArgsDone {
        call_id: String,
        name: String,
        arguments: String,
    },
    ReasoningDelta(String),
    Completed { usage: Option<Value> },
    Failed { error: String },
    Other { event: String, data: Value },
}

/// Why a parser stopped. Any error closes the parser: later calls report
/// [`ParseError::Closed`] and the host aborts the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// Not JSON, a wrong type, an unknown or missing parameter.
    Malformed,
    /// Well formed but outside the unified mode. The string says why.
    Unsupported(&'static str),
    /// The tool name and the command it carries name different operations.
    ToolMismatch,
    /// The event does not belong to this protocol.
    UnexpectedEvent,
    /// One command is larger than [`MAX_INTENT_BYTES`].
    TooLarge,
    /// The round already holds [`MAX_INTENTS`] commands.
    TooMany,
    /// `after` names sequence 0; sequence numbers start at 1.
    DependencyUnknown(u64),
    /// `after` names this command or a later one.
    DependencyForward(u64),
    /// `after` names the same sequence twice.
    DependencyDuplicate(u64),
    /// The declared resources omit a class the operation always needs.
    Resource,
    /// A symbol is unbound or not an ASCII letter, digit or `+`.
    Symbol,
    /// The parser already failed, or the round already ended.
    Closed,
    /// A sealed call arrived again with different content.
    Conflict,
    /// The stream ended with unsealed input or without a completion event.
    Incomplete,
    /// The transport reported a failure.
    Transport(String),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed => f.write_str("malformed command"),
            Self::Unsupported(why) => write!(f, "command outside the unified mode: {why}"),
            Self::ToolMismatch => f.write_str("tool name and command disagree"),
            Self::UnexpectedEvent => f.write_str("event does not belong to this protocol"),
            Self::TooLarge => f.write_str("command exceeds the per-intent size limit"),
            Self::TooMany => f.write_str("round exceeds the intent limit"),
            Self::DependencyUnknown(n) => write!(f, "after names unknown sequence {n}"),
            Self::DependencyForward(n) => write!(f, "after names unsealed sequence {n}"),
            Self::DependencyDuplicate(n) => write!(f, "after names sequence {n} twice"),
            Self::Resource => f.write_str("declared resources omit a required class"),
            Self::Symbol => f.write_str("unbound or illegal symbol"),
            Self::Closed => f.write_str("parser is closed"),
            Self::Conflict => f.write_str("replayed call differs from the sealed one"),
            Self::Incomplete => f.write_str("stream ended with unsealed input"),
            Self::Transport(e) => write!(f, "transport failed: {e}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// The result of feeding one event. Intents sealed before an error in the
/// same call are kept: a sealed command stays an intent whatever follows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Step {
    intents: Vec<Intent>,
    error: Option<ParseError>,
}

impl Step {
    pub fn new(intents: Vec<Intent>, error: Option<ParseError>) -> Self {
        Self { intents, error }
    }
    pub fn intents(&self) -> &[Intent] {
        &self.intents
    }
    pub fn error(&self) -> Option<&ParseError> {
        self.error.as_ref()
    }
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }
    pub fn is_err(&self) -> bool {
        self.error.is_some()
    }
    pub fn into_parts(self) -> (Vec<Intent>, Option<ParseError>) {
        (self.intents, self.error)
    }
    /// For callers that treat a failed call as a unit: the intents sealed
    /// before the error in that call are dropped.
    pub fn into_result(self) -> Result<Vec<Intent>, ParseError> {
        match self.error {
            Some(e) => Err(e),
            None => Ok(self.intents),
        }
    }
}

/// Per-round bookkeeping shared by the three parsers.
#[derive(Debug)]
struct Round {
    next_seq: u64,
    sealed: usize,
    last_seq: Option<u64>,
    ended: bool,
    failed: bool,
}

impl Round {
    fn new() -> Self {
        Self {
            next_seq: 1,
            sealed: 0,
            last_seq: None,
            ended: false,
            failed: false,
        }
    }

    /// `Ok(false)` marks a repeated or older transport sequence: it is not
    /// replayed and leaves no trace.
    fn enter(&mut self, seq: u64) -> Result<bool, ParseError> {
        if self.failed {
            return Err(ParseError::Closed);
        }
        if self.last_seq.is_some_and(|last| seq <= last) {
            return Ok(false);
        }
        self.last_seq = Some(seq);
        Ok(true)
    }

    fn seal(&mut self, kind: IntentKind) -> Result<Intent, ParseError> {
        if self.ended || self.failed {
            return Err(ParseError::Closed);
        }
        if self.sealed >= MAX_INTENTS {
            return Err(ParseError::TooMany);
        }
        if let IntentKind::Effect(e) = &kind {
            check_after(&e.after, self.next_seq)?;
        }
        let intent = Intent {
            seq: self.next_seq,
            kind,
        };
        self.next_seq += 1;
        self.sealed += 1;
        if matches!(intent.kind, IntentKind::End) {
            self.ended = true;
        }
        Ok(intent)
    }

    /// The transport completion. It is not a command and does not count
    /// towards the round limit.
    fn end(&mut self) -> Intent {
        let intent = Intent {
            seq: self.next_seq,
            kind: IntentKind::End,
        };
        self.next_seq += 1;
        self.ended = true;
        intent
    }

    fn settle(&mut self, intents: Vec<Intent>, result: Result<(), ParseError>) -> Step {
        if result.is_err() {
            self.failed = true;
        }
        Step::new(intents, result.err())
    }

    fn finish(&self, pending: bool) -> Result<(), ParseError> {
        if self.failed {
            return Err(ParseError::Closed);
        }
        if !self.ended || pending {
            return Err(ParseError::Incomplete);
        }
        Ok(())
    }
}

fn check_after(after: &[u64], next_seq: u64) -> Result<(), ParseError> {
    for (i, &n) in after.iter().enumerate() {
        if n == 0 {
            return Err(ParseError::DependencyUnknown(n));
        }
        if n >= next_seq {
            return Err(ParseError::DependencyForward(n));
        }
        if after[..i].contains(&n) {
            return Err(ParseError::DependencyDuplicate(n));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Partial {
    name: Option<String>,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct SealedFunction {
    name: String,
    arguments: Vec<u8>,
    // Only run({"op": ...}) may select an advertised operation. Other
    // command forms also produce a Macro intent, losing this distinction.
    selector_run: bool,
}

/// Native tool calls. Intents are produced only when a call is sealed, by
/// `FunctionArgsDone` or by `ItemDone` of a `function_call` item.
#[derive(Debug, Default)]
pub struct FunctionsParser {
    round: Round,
    partial: HashMap<String, Partial>,
    names: HashMap<String, String>,
    aliases: HashMap<String, String>,
    // Explicit call ids are reserved even before their first argument arrives.
    declared: HashSet<String>,
    sealed: HashMap<String, SealedFunction>,
}

impl Default for Round {
    fn default() -> Self {
        Self::new()
    }
}

fn item_of(v: &Value) -> &Value {
    match v.get("item") {
        Some(item) if item.is_object() => item,
        _ => v,
    }
}

fn item_name(item: &Value) -> &str {
    item["name"]
        .as_str()
        .or_else(|| item["function"]["name"].as_str())
        .unwrap_or_default()
}

fn item_field<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item[key].as_str().filter(|s| !s.is_empty())
}

impl FunctionsParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one transport event. Text and reasoning deltas never produce intents.
    pub fn feed(&mut self, seq: u64, event: &Event) -> Step {
        let mut out = Vec::new();
        let result = self.consume(seq, event, &mut out);
        self.round.settle(out, result)
    }

    /// Append argument bytes to a call that is still open. Never seals it.
    pub fn args_delta(&mut self, seq: u64, call_id: &str, delta: &[u8]) -> Step {
        let out = Vec::new();
        let result = match self.round.enter(seq) {
            Ok(true) => self.push_args(call_id, delta),
            Ok(false) => Ok(()),
            Err(e) => Err(e),
        };
        self.round.settle(out, result)
    }

    /// `Ok(())` when the stream completed cleanly: a completion event arrived
    /// and no call is left open.
    pub fn finish(&self) -> Result<(), ParseError> {
        self.round.finish(!self.partial.is_empty())
    }

    fn key<'a>(&'a self, key: &'a str) -> &'a str {
        self.aliases.get(key).map(String::as_str).unwrap_or(key)
    }

    fn consume(&mut self, seq: u64, event: &Event, out: &mut Vec<Intent>) -> Result<(), ParseError> {
        if !self.round.enter(seq)? {
            return Ok(());
        }
        match event {
            Event::TextDelta(_) | Event::ReasoningDelta(_) | Event::Other { .. } => Ok(()),
            Event::ItemAdded(v) => self.item_added(v),
            Event::ItemDone(v) => self.item_done(v, out),
            Event::FunctionArgsDelta { call_id, delta } => self.push_args(call_id, delta.as_bytes()),
            Event::FunctionArgsDone {
                call_id,
                name,
                arguments,
            } => self.seal_call(call_id, name, arguments.as_bytes(), out),
            Event::Completed { .. } => self.complete(out),
            Event::Failed { error } => Err(ParseError::Transport(error.clone())),
        }
    }

    /// A provider may key argument events by item id and the item by call id.
    /// Both resolve to the call id.
    fn link(&mut self, item: &Value) -> Result<String, ParseError> {
        let id = item_field(item, "id");
        let Some(call_id) = item_field(item, "call_id") else {
            return id.map(|id| self.key(id).to_owned()).ok_or(ParseError::Malformed);
        };
        if self.aliases.contains_key(call_id) {
            return Err(ParseError::Conflict);
        }
        if let Some(id) = id.filter(|id| *id != call_id) {
            if self.declared.contains(id)
                || self.sealed.contains_key(id)
                || self.aliases.get(id).is_some_and(|known| known != call_id)
            {
                return Err(ParseError::Conflict);
            }
            // Some transports learn the call id only at ItemDone. Move any
            // earlier fragments before seal_call compares the complete bytes.
            // Two independent buffers cannot be safely concatenated.
            if let Some(early) = self.partial.remove(id) {
                if self.partial.contains_key(call_id) || self.sealed.contains_key(call_id) {
                    return Err(ParseError::Conflict);
                }
                self.partial.insert(call_id.to_owned(), early);
            }
            if let Some(name) = self.names.remove(id) {
                if self.names.get(call_id).is_some_and(|known| *known != name)
                    || (!item_name(item).is_empty() && item_name(item) != name)
                {
                    return Err(ParseError::Conflict);
                }
                self.names.insert(call_id.to_owned(), name);
            }
            self.aliases.insert(id.to_owned(), call_id.to_owned());
        }
        self.declared.insert(call_id.to_owned());
        Ok(call_id.to_owned())
    }

    fn item_added(&mut self, v: &Value) -> Result<(), ParseError> {
        let item = item_of(v);
        match item["type"].as_str() {
            Some("function_call") => {}
            Some("custom_tool_call") => {
                return Err(ParseError::Unsupported("custom_tool_call is not wired up"));
            }
            _ => return Ok(()),
        }
        let key = self.link(item)?;
        let name = item_name(item);
        if !name.is_empty() {
            self.names.insert(key.clone(), name.to_owned());
            if let Some(p) = self.partial.get_mut(&key) {
                p.name = Some(name.to_owned());
            }
        }
        Ok(())
    }

    fn item_done(&mut self, v: &Value, out: &mut Vec<Intent>) -> Result<(), ParseError> {
        let item = item_of(v);
        match item["type"].as_str() {
            Some("function_call") => {}
            Some("custom_tool_call") => {
                return Err(ParseError::Unsupported("custom_tool_call is not wired up"));
            }
            _ => return Ok(()),
        }
        let key = self.link(item)?;
        let arguments: &[u8] = match item.get("arguments") {
            None | Some(Value::Null) => b"",
            Some(Value::String(s)) => s.as_bytes(),
            Some(_) => return Err(ParseError::Malformed),
        };
        self.seal_call(&key, item_name(item), arguments, out)
    }

    fn push_args(&mut self, call_id: &str, delta: &[u8]) -> Result<(), ParseError> {
        if self.round.ended {
            return Err(ParseError::Closed);
        }
        let key = self.aliases.get(call_id).map(String::as_str).unwrap_or(call_id);
        if let Some(sealed) = self.sealed.get(key) {
            // Once the call is sealed, only an exact replay of the complete
            // argument payload is safe to accept. An arbitrary substring such
            // as `,` or `{}` can occur in both a valid and a conflicting call,
            // so accepting it would mask a provider disagreement.
            let consistent = delta.is_empty() || delta == sealed.arguments.as_slice();
            return if consistent {
                Ok(())
            } else {
                Err(ParseError::Conflict)
            };
        }
        if let Some(p) = self.partial.get_mut(key) {
            if p.bytes.len() + delta.len() > MAX_INTENT_BYTES {
                return Err(ParseError::TooLarge);
            }
            p.bytes.extend_from_slice(delta);
            return Ok(());
        }
        if self.round.sealed + self.partial.len() >= MAX_INTENTS {
            return Err(ParseError::TooMany);
        }
        if delta.len() > MAX_INTENT_BYTES {
            return Err(ParseError::TooLarge);
        }
        self.partial.insert(
            key.to_owned(),
            Partial {
                name: None,
                bytes: delta.to_vec(),
            },
        );
        Ok(())
    }

    fn seal_call(
        &mut self,
        raw_key: &str,
        name: &str,
        arguments: &[u8],
        out: &mut Vec<Intent>,
    ) -> Result<(), ParseError> {
        if self.round.ended {
            return Err(ParseError::Closed);
        }
        let key = self.aliases.get(raw_key).map(String::as_str).unwrap_or(raw_key);
        if key.trim().is_empty() {
            return Err(ParseError::Malformed);
        }
        let pending = self.partial.remove(key);
        let (pending_name, buffer) = match pending {
            Some(p) => (p.name, p.bytes),
            None => (None, Vec::new()),
        };
        let args: Vec<u8> = if !arguments.is_empty() {
            if !buffer.is_empty() && buffer != arguments {
                return Err(ParseError::Conflict);
            }
            arguments.to_vec()
        } else if !buffer.is_empty() {
            buffer
        } else {
            b"{}".to_vec()
        };
        if args.len() > MAX_INTENT_BYTES {
            return Err(ParseError::TooLarge);
        }
        let name = if name.is_empty() {
            pending_name
                .or_else(|| self.names.get(key).cloned())
                .unwrap_or_default()
        } else {
            name.to_owned()
        };
        if let Some(sealed) = self.sealed.get(key) {
            return if sealed.name == name && sealed.arguments == args {
                Ok(())
            } else {
                Err(ParseError::Conflict)
            };
        }
        let value = super::unique_json::parse(&args).map_err(|_| ParseError::Malformed)?;
        let command = command_for_tool(&name, value)?;
        let selector_run = matches!(command, Command::Macro { selector_run: true, .. });
        let intent = self.round.seal(command.into_kind())?;
        self.sealed.insert(
            key.to_owned(),
            SealedFunction {
                name,
                arguments: args,
                selector_run,
            },
        );
        out.push(intent);
        Ok(())
    }

    fn complete(&mut self, out: &mut Vec<Intent>) -> Result<(), ParseError> {
        if self.round.ended {
            return Ok(());
        }
        if !self.partial.is_empty() {
            return Err(ParseError::Incomplete);
        }
        out.push(self.round.end());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Compact and Symbols
// ---------------------------------------------------------------------------

/// Shared plumbing of the two text protocols. Only `output_text` deltas are
/// parsed; reasoning, items and tool events never become intents.
trait TextParser {
    fn round(&mut self) -> &mut Round;
    fn state(&self) -> &Round;
    fn push(&mut self, bytes: &[u8], out: &mut Vec<Intent>) -> Result<(), ParseError>;
    fn pending(&self) -> bool;

    /// Append raw output-text bytes. One byte at a time is valid input.
    fn delta(&mut self, seq: u64, bytes: &[u8]) -> Step {
        let mut out = Vec::new();
        let result = match self.round().enter(seq) {
            Ok(true) => self.push(bytes, &mut out),
            Ok(false) => Ok(()),
            Err(e) => Err(e),
        };
        self.round().settle(out, result)
    }

    fn feed(&mut self, seq: u64, event: &Event) -> Step {
        let mut out = Vec::new();
        let result = self.consume(seq, event, &mut out);
        self.round().settle(out, result)
    }

    fn finish(&self) -> Result<(), ParseError> {
        let pending = self.pending();
        self.state().finish(pending)
    }

    fn consume(&mut self, seq: u64, event: &Event, out: &mut Vec<Intent>) -> Result<(), ParseError> {
        if !self.round().enter(seq)? {
            return Ok(());
        }
        match event {
            Event::TextDelta(text) => self.push(text.as_bytes(), out),
            Event::ReasoningDelta(_) | Event::Other { .. } => Ok(()),
            Event::ItemAdded(v) | Event::ItemDone(v) => {
                match item_of(v)["type"].as_str() {
                    Some("function_call" | "custom_tool_call") => Err(ParseError::UnexpectedEvent),
                    _ => Ok(()),
                }
            }
            Event::FunctionArgsDelta { .. } | Event::FunctionArgsDone { .. } => {
                Err(ParseError::UnexpectedEvent)
            }
            Event::Completed { .. } => {
                if self.round().ended {
                    return Ok(());
                }
                out.push(self.round().end());
                Ok(())
            }
            Event::Failed { error } => Err(ParseError::Transport(error.clone())),
        }
    }
}

/// `C x y;` click, `S text;` speak, `A id;` run a listed macro, `R;` renew.
/// A command is sealed by `;` and emitted at once, without waiting for more text.
#[derive(Debug, Default)]
pub struct CompactParser {
    round: Round,
    fragment: Vec<u8>,
}

impl CompactParser {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn delta(&mut self, seq: u64, bytes: &[u8]) -> Step {
        TextParser::delta(self, seq, bytes)
    }
    pub fn feed(&mut self, seq: u64, event: &Event) -> Step {
        TextParser::feed(self, seq, event)
    }
    pub fn finish(&self) -> Result<(), ParseError> {
        TextParser::finish(self)
    }
}

impl TextParser for CompactParser {
    fn round(&mut self) -> &mut Round {
        &mut self.round
    }
    fn state(&self) -> &Round {
        &self.round
    }
    fn pending(&self) -> bool {
        !self.fragment.iter().all(u8::is_ascii_whitespace)
    }
    fn push(&mut self, mut bytes: &[u8], out: &mut Vec<Intent>) -> Result<(), ParseError> {
        while let Some(pos) = bytes.iter().position(|&b| b == b';') {
            let head = &bytes[..pos];
            if self.fragment.len() + head.len() > MAX_INTENT_BYTES {
                return Err(ParseError::TooLarge);
            }
            let kind = if self.fragment.is_empty() {
                compact_command(head)?
            } else {
                self.fragment.extend_from_slice(head);
                let parsed = compact_command(&self.fragment);
                self.fragment.clear();
                parsed?
            };
            out.push(self.round.seal(kind)?);
            bytes = &bytes[pos + 1..];
        }
        if !bytes.is_empty() {
            if self.fragment.len() + bytes.len() > MAX_INTENT_BYTES {
                return Err(ParseError::TooLarge);
            }
            self.fragment.extend_from_slice(bytes);
        }
        Ok(())
    }
}

fn compact_command(raw: &[u8]) -> Result<IntentKind, ParseError> {
    let text = std::str::from_utf8(raw).map_err(|_| ParseError::Malformed)?;
    let body = text.trim();
    if body == "R" {
        return Ok(IntentKind::Renew);
    }
    let (op, args) = body.split_once(' ').ok_or(ParseError::Malformed)?;
    match op {
        "C" => {
            let mut parts = args.split_ascii_whitespace();
            let x = parts
                .next()
                .and_then(|p| p.parse::<i32>().ok())
                .ok_or(ParseError::Malformed)?;
            let y = parts
                .next()
                .and_then(|p| p.parse::<i32>().ok())
                .ok_or(ParseError::Malformed)?;
            if parts.next().is_some() {
                return Err(ParseError::Malformed);
            }
            Ok(IntentKind::Effect(Effect::new(
                Op::Click,
                Target::Point { x, y },
                None,
                None,
            )))
        }
        "S" if !args.trim().is_empty() => Ok(IntentKind::Effect(Effect::new(
            Op::Speak,
            Target::None,
            Some(args.to_owned()),
            None,
        ))),
        "A" => {
            let id = args.parse::<u32>().map_err(|_| ParseError::Malformed)?;
            Ok(IntentKind::Macro {
                id: id.to_string(),
                args: Vec::new(),
            })
        }
        _ => Err(ParseError::Malformed),
    }
}

/// Pre-bound ASCII letters and digits, one intent per character, and a final
/// `+` that renews the source Trigger.
#[derive(Debug)]
pub struct SymbolsParser {
    round: Round,
    table: [Option<IntentKind>; 128],
    renewed: bool,
}

impl Default for SymbolsParser {
    fn default() -> Self {
        Self {
            round: Round::new(),
            table: [const { None }; 128],
            renewed: false,
        }
    }
}

impl SymbolsParser {
    /// Bind codes to intents. Codes are ASCII letters or digits and must be
    /// unique; `+` is reserved for renewal.
    pub fn new(
        bindings: impl IntoIterator<Item = (char, IntentKind)>,
    ) -> Result<Self, ParseError> {
        let mut table = [const { None }; 128];
        for (code, kind) in bindings {
            if !code.is_ascii_alphanumeric() {
                return Err(ParseError::Symbol);
            }
            let slot = &mut table[code as usize];
            if slot.is_some() {
                return Err(ParseError::Symbol);
            }
            *slot = Some(kind);
        }
        Ok(Self {
            round: Round::new(),
            table,
            renewed: false,
        })
    }
    pub fn delta(&mut self, seq: u64, bytes: &[u8]) -> Step {
        TextParser::delta(self, seq, bytes)
    }
    pub fn feed(&mut self, seq: u64, event: &Event) -> Step {
        TextParser::feed(self, seq, event)
    }
    pub fn finish(&self) -> Result<(), ParseError> {
        TextParser::finish(self)
    }
}

impl TextParser for SymbolsParser {
    fn round(&mut self) -> &mut Round {
        &mut self.round
    }
    fn state(&self) -> &Round {
        &self.round
    }
    fn pending(&self) -> bool {
        false
    }
    fn push(&mut self, bytes: &[u8], out: &mut Vec<Intent>) -> Result<(), ParseError> {
        for &b in bytes {
            if self.renewed {
                // `+` is only valid as the last character.
                return Err(ParseError::Symbol);
            }
            if b == b'+' {
                self.renewed = true;
                out.push(self.round.seal(IntentKind::Renew)?);
                continue;
            }
            let kind = self
                .table
                .get(usize::from(b))
                .and_then(Option::as_ref)
                .cloned()
                .ok_or(ParseError::Symbol)?;
            out.push(self.round.seal(kind)?);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Protocol dispatch
// ---------------------------------------------------------------------------

/// The parser of one round, chosen by the Trigger's output protocol.
#[derive(Debug)]
pub enum Parser {
    Functions(FunctionsParser),
    Compact(CompactParser),
    Symbols(SymbolsParser),
}

impl Parser {
    /// The Symbols parser starts with no bindings; use [`Parser::symbols`] to bind.
    pub fn new(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Functions => Self::Functions(FunctionsParser::new()),
            Protocol::Compact => Self::Compact(CompactParser::new()),
            Protocol::Symbols => Self::Symbols(
                SymbolsParser::new(std::iter::empty())
                    .expect("an empty binding table is valid"),
            ),
        }
    }

    pub fn symbols(
        bindings: impl IntoIterator<Item = (char, IntentKind)>,
    ) -> Result<Self, ParseError> {
        Ok(Self::Symbols(SymbolsParser::new(bindings)?))
    }

    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Functions(_) => Protocol::Functions,
            Self::Compact(_) => Protocol::Compact,
            Self::Symbols(_) => Protocol::Symbols,
        }
    }

    /// The identity and payload actually sealed by the Functions parser.
    /// Providers may key argument events by item id and omit fields supplied
    /// in earlier events. History and effect receipts must use this same call.
    pub(super) fn sealed_function(&self, id: &str) -> Option<(&str, &str, &[u8])> {
        let Self::Functions(parser) = self else {
            return None;
        };
        let (key, sealed) = parser.sealed.get_key_value(parser.key(id))?;
        Some((key, &sealed.name, &sealed.arguments))
    }

    pub(super) fn is_selector_run(&self, id: &str) -> bool {
        matches!(self, Self::Functions(parser)
            if parser.sealed.get(parser.key(id)).is_some_and(|call| call.selector_run))
    }

    pub fn feed(&mut self, seq: u64, event: &Event) -> Step {
        match self {
            Self::Functions(p) => p.feed(seq, event),
            Self::Compact(p) => p.feed(seq, event),
            Self::Symbols(p) => p.feed(seq, event),
        }
    }

    pub fn finish(&self) -> Result<(), ParseError> {
        match self {
            Self::Functions(p) => FunctionsParser::finish(p),
            Self::Compact(p) => CompactParser::finish(p),
            Self::Symbols(p) => SymbolsParser::finish(p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_parser_handles_split_commands_and_size_limit_boundary() {
        let mut parser = CompactParser::new();
        let step1 = parser.delta(1, b"C 12 34;S hel");
        assert!(step1.is_ok());
        assert_eq!(step1.intents().len(), 1);
        let step2 = parser.delta(2, b"lo world;R;");
        assert!(step2.is_ok());
        assert_eq!(step2.intents().len(), 2);
        assert!(parser.feed(3, &Event::Completed { usage: None }).is_ok());
        assert!(parser.finish().is_ok());

        let mut at_limit = CompactParser::new();
        let mut exact = b"S ".to_vec();
        exact.resize(MAX_INTENT_BYTES, b'a');
        exact.push(b';');
        assert!(at_limit.delta(1, &exact).is_ok());

        let mut too_big = CompactParser::new();
        let mut over = b"S ".to_vec();
        over.resize(MAX_INTENT_BYTES + 1, b'a');
        assert_eq!(too_big.delta(1, &over).error(), Some(&ParseError::TooLarge));
    }

    #[test]
    fn symbols_parser_rejects_invalid_and_duplicate_bindings() {
        assert_eq!(
            SymbolsParser::new([('+', IntentKind::Renew)]).unwrap_err(),
            ParseError::Symbol
        );
        assert_eq!(
            SymbolsParser::new([('a', IntentKind::Renew), ('a', IntentKind::Renew)]).unwrap_err(),
            ParseError::Symbol
        );
        let mut parser = SymbolsParser::new([(
            'c',
            IntentKind::Effect(Effect::new(Op::Click, Target::Point { x: 1, y: 2 }, None, None)),
        )])
        .unwrap();
        let step = parser.delta(1, b"c+");
        assert!(step.is_ok());
        assert_eq!(step.intents().len(), 2);
        assert_eq!(parser.delta(2, b"c").error(), Some(&ParseError::Symbol));
    }

    #[test]
    fn sealed_function_rejects_short_substring_replays() {
        let args = r#"{"x":1,"y":2}"#;
        let sealed = || {
            let mut parser = FunctionsParser::new();
            assert!(parser.args_delta(1, "call-1", args.as_bytes()).is_ok());
            assert!(
                parser
                    .feed(
                        2,
                        &Event::FunctionArgsDone {
                            call_id: "call-1".to_owned(),
                            name: "click".to_owned(),
                            arguments: args.to_owned(),
                        }
                    )
                    .is_ok()
            );
            parser
        };
        let mut comma = sealed();
        assert_eq!(
            comma.args_delta(3, "call-1", b",").error(),
            Some(&ParseError::Conflict)
        );
        let mut object = sealed();
        assert_eq!(
            object.args_delta(3, "call-1", b"{}").error(),
            Some(&ParseError::Conflict)
        );
        let mut parser = sealed();
        assert!(parser.args_delta(5, "call-1", args.as_bytes()).is_ok());
        assert!(parser.args_delta(6, "call-1", b"").is_ok());
    }
}
