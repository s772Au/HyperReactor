//! The `tg` language: lexing, grammar, command exposure and stable error codes.
//!
//! Parsing is pure: it turns one command line into a [`TgCommand`] or a
//! [`TgError`] and touches nothing else. The reducer in `manage.rs` applies
//! the command; both check the command exposure, so a command that was parsed
//! under a wider exposure is still refused when it is applied.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::field::{FieldPath, NodeKind, classify};
use super::perm::{Level, Right, RightError, Verb};

/// Longest command line accepted, in bytes.
pub const MAX_LINE_LEN: usize = 8192;
/// Most tokens in one command line, the JSON object included.
pub const MAX_TOKENS: usize = 6;
/// Deepest JSON object nesting accepted in a patch.
pub const MAX_JSON_DEPTH: usize = 16;
/// Longest message shown to the model, in characters.
pub const MAX_MESSAGE_LEN: usize = 120;

/// Stable error codes. The spelling never changes; the message may.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Malformed command line: missing or extra tokens, broken JSON.
    Syntax,
    /// The first word is not a `tg` command.
    UnknownCommand,
    /// The issuing Trigger's exposure does not allow this command. The stable
    /// wire spelling `ring` is retained for compatibility while Ring policy is
    /// migrated to the Harness layer.
    Ring,
    /// No live grant authorizes the operation.
    Permission,
    /// A field path is not in the registry.
    UnknownField,
    /// A field cannot be edited by a delta: immutable, runtime, or it
    /// changes only with a new generation.
    Immutable,
    /// The `"v"` condition of a `set` or `extend` does not match.
    VersionConflict,
    /// Admission refused the configuration, or the kernel has no free slot.
    Budget,
    /// A Trigger, an anchor or a grant does not exist.
    NotFound,
    /// Anything else the contract refuses.
    Invalid,
}

impl ErrorCode {
    pub const ALL: &'static [Self] = &[
        Self::Syntax,
        Self::UnknownCommand,
        Self::Ring,
        Self::Permission,
        Self::UnknownField,
        Self::Immutable,
        Self::VersionConflict,
        Self::Budget,
        Self::NotFound,
        Self::Invalid,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Syntax => "syntax",
            Self::UnknownCommand => "unknown_command",
            Self::Ring => "ring",
            Self::Permission => "permission",
            Self::UnknownField => "unknown_field",
            Self::Immutable => "immutable",
            Self::VersionConflict => "version_conflict",
            Self::Budget => "budget",
            Self::NotFound => "not_found",
            Self::Invalid => "invalid",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a command was refused: a stable code and a short message for the
/// model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TgError {
    code: ErrorCode,
    message: String,
}

impl TgError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        let mut message = message.into();
        if message.len() > MAX_MESSAGE_LEN {
            let mut indices = message.char_indices();
            if let Some((cutoff, _)) = indices.nth(MAX_MESSAGE_LEN - 3)
                && indices.nth(2).is_some()
            {
                message.truncate(cutoff);
                message.push_str("...");
            }
        }
        Self { code, message }
    }

    pub fn code(&self) -> ErrorCode {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// The receipt a Functions round sees.
    pub fn json(&self) -> Value {
        json!({"error": self.code.as_str(), "message": self.message})
    }

    /// The receipt a Compact or Symbols round sees.
    pub fn short(&self) -> String {
        format!("err {}", self.code.as_str())
    }
}

impl fmt::Display for TgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for TgError {}

/// The commands of the language, one per verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Renew,
    List,
    Get,
    New,
    Copy,
    Set,
    Pause,
    Resume,
    Delete,
    Stop,
    Sleep,
    Extend,
    Reincarnate,
    Grant,
    Revoke,
    Perms,
}

impl Op {
    pub const ALL: &'static [Self] = &[
        Self::Renew,
        Self::List,
        Self::Get,
        Self::New,
        Self::Copy,
        Self::Set,
        Self::Pause,
        Self::Resume,
        Self::Delete,
        Self::Stop,
        Self::Sleep,
        Self::Extend,
        Self::Reincarnate,
        Self::Grant,
        Self::Revoke,
        Self::Perms,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Renew => "renew",
            Self::List => "list",
            Self::Get => "get",
            Self::New => "new",
            Self::Copy => "copy",
            Self::Set => "set",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Delete => "delete",
            Self::Stop => "stop",
            Self::Sleep => "sleep",
            Self::Extend => "extend",
            Self::Reincarnate => "reincarnate",
            Self::Grant => "grant",
            Self::Revoke => "revoke",
            Self::Perms => "perms",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|op| op.as_str() == text)
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How far `stop Tn` reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StopScope {
    /// Take the fire permission away and keep everything else.
    #[default]
    Fire,
    /// Destroy the instance.
    All,
}

impl StopScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fire => "fire",
            Self::All => "all",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "fire" => Some(Self::Fire),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// Where a new instance takes its immutable prefix from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Anchor {
    /// The snapshot this round started from.
    Base,
    /// The checkpoint this round commits; the instance waits for the commit.
    SelfAnchor,
    /// The prefix a Trigger currently points at.
    Trigger(String),
    /// An existing checkpoint, `C<id>`.
    Checkpoint(u64),
    /// An explicit node, `node:<id>`. A configuration may carry one; the
    /// `new` command does not take it.
    Node(String),
}

impl Anchor {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "base" => return Some(Self::Base),
            "self" => return Some(Self::SelfAnchor),
            _ => {}
        }
        if let Some(id) = text.strip_prefix("node:") {
            return (!id.is_empty() && !id.chars().any(char::is_whitespace))
                .then(|| Self::Node(id.to_string()));
        }
        if let Some(digits) = text.strip_prefix('C') {
            return (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
                .then(|| digits.parse::<u64>().ok().map(Self::Checkpoint))
                .flatten();
        }
        trigger_id(text).ok().map(Self::Trigger)
    }
}

impl fmt::Display for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Base => f.write_str("base"),
            Self::SelfAnchor => f.write_str("self"),
            Self::Trigger(id) => f.write_str(id),
            Self::Checkpoint(id) => write!(f, "C{id}"),
            Self::Node(id) => write!(f, "node:{id}"),
        }
    }
}

/// One parsed command, free of side effects.
#[derive(Debug, Clone, PartialEq)]
pub enum TgCommand {
    /// `+`, `Tn+` or `renew Tn`. `None` means the issuing Trigger.
    Renew { target: Option<String> },
    /// `list`
    List,
    /// `get Tn [path]`
    Get { target: String, path: Option<FieldPath> },
    /// `new <anchor> {json}`
    New { anchor: Anchor, patch: Value },
    /// `copy Tn [{json}]`
    Copy { target: String, patch: Option<Value> },
    /// `set Tn {json}`
    Set { target: String, patch: Value },
    /// `pause Tn`
    Pause { target: String },
    /// `resume Tn`
    Resume { target: String },
    /// `delete Tn`
    Delete { target: String },
    /// `stop Tn [fire|all]`
    Stop { target: String, scope: StopScope },
    /// `sleep <delay_ms> [json]`: a deferred one-shot on `self`, then stop the source's fire.
    Sleep { delay_ms: u64, patch: Option<Value> },
    /// `extend Tn {json}`
    Extend { target: String, patch: Value },
    /// `reincarnate Tn {json}`
    Reincarnate { target: String, patch: Value },
    /// `grant <who> <Tn> <verb[:path]> [@|@@]`
    Grant { holder: String, target: String, right: Right, level: Level },
    /// `revoke <who> <Tn> <verb[:path]> [@|@@]`
    Revoke { holder: String, target: String, right: Right, level: Level },
    /// `revoke <Tn> <caps>`: take kernel capability bits away from an
    /// instance and keep everything else.
    RevokeCaps { target: String, caps: Vec<Verb> },
    /// `perms [Tn]`
    Perms { target: Option<String> },
}

impl TgCommand {
    pub fn op(&self) -> Op {
        match self {
            Self::Renew { .. } => Op::Renew,
            Self::List => Op::List,
            Self::Get { .. } => Op::Get,
            Self::New { .. } => Op::New,
            Self::Copy { .. } => Op::Copy,
            Self::Set { .. } => Op::Set,
            Self::Pause { .. } => Op::Pause,
            Self::Resume { .. } => Op::Resume,
            Self::Delete { .. } => Op::Delete,
            Self::Stop { .. } => Op::Stop,
            Self::Sleep { .. } => Op::Sleep,
            Self::Extend { .. } => Op::Extend,
            Self::Reincarnate { .. } => Op::Reincarnate,
            Self::Grant { .. } => Op::Grant,
            Self::Revoke { .. } => Op::Revoke,
            Self::RevokeCaps { .. } => Op::Revoke,
            Self::Perms { .. } => Op::Perms,
        }
    }
}

/// The kernel capability bits a model may take away with `revoke <Tn> <caps>`,
/// in the order they are reported. `fire` is not one of them: stopping the
/// emission is `stop <Tn> fire`. `capture` and `inference` have kernel bits
/// but no verb in the contract, so no grant can name them and no command can
/// ask for them.
pub const CAPABILITIES: &[Verb] = &[
    Verb::Hid,
    Verb::Tts,
    Verb::Hud,
    Verb::Virtual,
    Verb::View,
    Verb::Run,
    Verb::Signal,
    Verb::Commit,
    Verb::Renew,
    Verb::Revoke,
    Verb::DelegateFrame,
];

/// The capability a name in a `revoke <Tn> <caps>` list stands for.
pub fn capability(text: &str) -> Option<Verb> {
    CAPABILITIES.iter().copied().find(|verb| verb.as_str() == text)
}

/// Which management commands a Trigger is exposed to.
///
/// This is an agent-neutral policy value. The core parser only knows the
/// three profiles; the Harness/control plane decides which profile a target
/// receives and supplies the `label` used in diagnostics. Moving that
/// decision out of the parser is the first step of taking Ring out of the
/// HyperReactor core. Exposure never grants a permission; every command is
/// still checked against the grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exposure {
    profile: ExposureProfile,
    complete: bool,
    label: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExposureProfile {
    RenewalOnly,
    ManagedSubset,
    Full,
}

impl Exposure {
    /// A renewal-only profile: `+` and `Tn+` are the only commands.
    pub const fn renewal_only() -> Self {
        Self {
            profile: ExposureProfile::RenewalOnly,
            complete: false,
            label: "renewal-only",
        }
    }

    /// A managed-subset profile: renew, list, get, set, pause, resume, stop.
    pub const fn managed_subset() -> Self {
        Self {
            profile: ExposureProfile::ManagedSubset,
            complete: false,
            label: "managed",
        }
    }

    /// The complete management grammar.
    pub const fn full() -> Self {
        Self {
            profile: ExposureProfile::Full,
            complete: true,
            label: "full",
        }
    }

    /// Construct a profile with a control-plane supplied diagnostic label.
    pub(crate) const fn with_profile(
        profile: ExposureProfile,
        complete: bool,
        label: &'static str,
    ) -> Self {
        Self {
            profile,
            complete: complete && !matches!(profile, ExposureProfile::RenewalOnly),
            label,
        }
    }

    /// The label the control plane supplied for diagnostics.
    pub fn label(self) -> &'static str {
        self.label
    }

    pub fn is_complete(self) -> bool {
        self.complete
    }

    pub fn is_renewal_only(self) -> bool {
        matches!(self.profile, ExposureProfile::RenewalOnly)
    }

    pub fn allows(self, op: Op) -> bool {
        match self.profile {
            ExposureProfile::Full => true,
            ExposureProfile::RenewalOnly => op == Op::Renew,
            ExposureProfile::ManagedSubset => matches!(
                op,
                Op::Renew | Op::List | Op::Get | Op::Set | Op::Pause | Op::Resume | Op::Stop
            ),
        }
    }

    /// The grammar shown to the model, in the order of the command table.
    pub fn grammar(self) -> &'static str {
        match self.profile {
            ExposureProfile::RenewalOnly => "+",
            ExposureProfile::ManagedSubset => "+ Tn+ list get set pause resume renew stop",
            ExposureProfile::Full => {
                "+ Tn+ list get new copy set pause resume delete stop sleep renew extend reincarnate grant revoke perms"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    Json(Value),
}

fn syntax(message: impl Into<String>) -> TgError {
    TgError::new(ErrorCode::Syntax, message)
}

/// The index just past the JSON object that starts at `start`, which must be
/// a `{`. Braces inside strings do not count; a string ends at the first
/// unescaped quote.
fn json_end(line: &str, start: usize) -> Result<usize, TgError> {
    let bytes = line.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &byte) in bytes[start..].iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' => {
                    depth += 1;
                    if depth > MAX_JSON_DEPTH {
                        return Err(syntax("JSON is nested too deeply"));
                    }
                }
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(start + offset + 1);
                    }
                }
                _ => {}
            }
        }
    }
    Err(syntax("unterminated JSON object"))
}

struct TokenList<'a> {
    items: [Option<Token<'a>>; MAX_TOKENS],
    len: usize,
}

impl<'a> TokenList<'a> {
    fn new() -> Self {
        Self {
            items: [const { None }; MAX_TOKENS],
            len: 0,
        }
    }

    fn push(&mut self, token: Token<'a>) -> Result<(), TgError> {
        if self.len >= MAX_TOKENS {
            return Err(syntax("too many tokens"));
        }
        self.items[self.len] = Some(token);
        self.len += 1;
        Ok(())
    }

    fn as_slice(&self) -> &[Option<Token<'a>>] {
        &self.items[..self.len]
    }

    fn last(&self) -> Option<&Token<'a>> {
        self.len.checked_sub(1).and_then(|idx| self.items[idx].as_ref())
    }

    fn pop(&mut self) -> Option<Token<'a>> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        self.items[self.len].take()
    }
}

/// Split a command line into whitespace separated tokens. The last token may
/// be a JSON object; nothing but whitespace may follow it.
fn lex(line: &str) -> Result<TokenList<'_>, TgError> {
    let bytes = line.as_bytes();
    let mut tokens = TokenList::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        if bytes[i] == b'{' {
            let end = json_end(line, i)?;
            if bytes[end..].iter().any(|b| !b.is_ascii_whitespace()) {
                return Err(syntax("the JSON object must be the last token"));
            }
            let value: Value = serde_json::from_str(&line[i..end])
                .map_err(|_| syntax("invalid JSON object"))?;
            if !value.is_object() {
                return Err(syntax("the patch must be a JSON object"));
            }
            tokens.push(Token::Json(value))?;
            i = end;
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                if bytes[i] == b'{' {
                    return Err(syntax("unexpected `{` inside a token"));
                }
                i += 1;
            }
            tokens.push(Token::Word(&line[start..i]))?;
        }
    }
    Ok(tokens)
}

fn is_valid_trigger_id(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('T') else {
        return false;
    };
    let (number, generation) = match rest.split_once('.') {
        Some((number, generation)) => (number, Some(generation)),
        None => (rest, None),
    };
    let canonical = |digits: &str| {
        !digits.is_empty()
            && !digits.starts_with('0')
            && digits.bytes().all(|b| b.is_ascii_digit())
            && digits.parse::<u64>().is_ok_and(|value| value > 0)
    };
    canonical(number) && generation.is_none_or(canonical)
}

/// A canonical Trigger id: `T<n>` or `T<n>.<g>` with positive integers and
/// no leading zeros.
pub fn trigger_id(text: &str) -> Result<String, TgError> {
    if is_valid_trigger_id(text) {
        Ok(text.to_string())
    } else {
        Err(syntax("expected a Trigger id such as T1 or T1.2"))
    }
}

fn field_path(text: &str) -> Result<FieldPath, TgError> {
    let path = FieldPath::parse(text).map_err(|e| syntax(format!("bad path: {e}")))?;
    if matches!(classify(&path), NodeKind::Unknown) {
        return Err(TgError::new(
            ErrorCode::UnknownField,
            format!("unknown field `{path}`"),
        ));
    }
    Ok(path)
}

fn right(text: &str) -> Result<Right, TgError> {
    Right::parse(text).map_err(|error| match error {
        RightError::UnknownField(_) => TgError::new(ErrorCode::UnknownField, error.to_string()),
        _ => syntax(error.to_string()),
    })
}

/// The JSON patch of a command: an object that changes at least one field.
/// `"v"` is the optimistic concurrency condition and does not count.
fn validate_patch(value: Value, versioned: bool) -> Result<Value, TgError> {
    let Some(map) = value.as_object() else {
        return Err(syntax("the patch must be a JSON object"));
    };
    if map.is_empty() {
        return Err(TgError::new(ErrorCode::Invalid, "empty patch"));
    }
    if versioned && map.len() == 1 && map.contains_key("v") {
        return Err(TgError::new(ErrorCode::Invalid, "the patch only carries \"v\""));
    }
    Ok(value)
}

struct WordArgs<'a> {
    items: [&'a str; MAX_TOKENS],
    len: usize,
}

impl<'a> std::ops::Deref for WordArgs<'a> {
    type Target = [&'a str];

    fn deref(&self) -> &Self::Target {
        &self.items[..self.len]
    }
}

/// The words of a command line: every token must be a word.
fn words<'a>(tokens: &[Option<Token<'a>>], usage: &str) -> Result<WordArgs<'a>, TgError> {
    let mut items = [""; MAX_TOKENS];
    if tokens.len() > MAX_TOKENS {
        return Err(usage_error(usage));
    }
    for (idx, token) in tokens.iter().enumerate() {
        match token.as_ref() {
            Some(Token::Word(word)) => items[idx] = *word,
            _ => return Err(usage_error(usage)),
        }
    }
    Ok(WordArgs {
        items,
        len: tokens.len(),
    })
}

fn usage_error(usage: &str) -> TgError {
    TgError::new(ErrorCode::Syntax, format!("usage: {usage}"))
}

fn exact<'a>(tokens: &[Option<Token<'a>>], count: usize, usage: &str) -> Result<WordArgs<'a>, TgError> {
    let args = words(tokens, usage)?;
    if args.len() != count {
        return Err(usage_error(usage));
    }
    Ok(args)
}

fn up_to<'a>(tokens: &[Option<Token<'a>>], most: usize, usage: &str) -> Result<WordArgs<'a>, TgError> {
    let args = words(tokens, usage)?;
    if args.len() > most {
        return Err(usage_error(usage));
    }
    Ok(args)
}

fn between<'a>(
    tokens: &[Option<Token<'a>>],
    least: usize,
    most: usize,
    usage: &str,
) -> Result<WordArgs<'a>, TgError> {
    let args = words(tokens, usage)?;
    if args.len() < least || args.len() > most {
        return Err(usage_error(usage));
    }
    Ok(args)
}

fn has_json(tokens: &TokenList<'_>, usage: &str) -> Result<bool, TgError> {
    match tokens.last() {
        Some(Token::Json(_)) => Ok(true),
        Some(Token::Word(_)) => Ok(false),
        None => Err(usage_error(usage)),
    }
}

fn pop_patch(tokens: &mut TokenList<'_>, versioned: bool, usage: &str) -> Result<Value, TgError> {
    match tokens.pop() {
        Some(Token::Json(value)) => validate_patch(value, versioned),
        _ => Err(usage_error(usage)),
    }
}

fn lifecycle_target(text: &str) -> Result<String, TgError> {
    if let Some(name) = text.strip_prefix("group:") {
        if name.is_empty() || name.len() > 128 || name.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(syntax("expected group:<name>"));
        }
        return Ok(text.to_owned());
    }
    target(text)
}

fn target(text: &str) -> Result<String, TgError> {
    trigger_id(text)
}

/// A sleep delay is strict decimal digits only: no sign, fraction, exponent,
/// separator or unit suffix; 0 and values above one hour are refused.
fn sleep_delay_ms(text: &str) -> Result<u64, TgError> {
    let bad = || {
        TgError::new(
            ErrorCode::Invalid,
            "delay_ms must be a decimal integer in 1..=3600000",
        )
    };
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let value = text.parse::<u64>().map_err(|_| bad())?;
    if !(1..=3_600_000).contains(&value) {
        return Err(bad());
    }
    Ok(value)
}

/// The command word of a line: its first whitespace separated token, or
/// `None` when the line is empty or starts with a JSON object.
fn command_word(line: &str) -> Option<&str> {
    let line = line.trim_start();
    if line.is_empty() || line.starts_with('{') {
        return None;
    }
    let end = line.find(char::is_whitespace).unwrap_or(line.len());
    Some(&line[..end])
}

/// Whether a whole line is nothing but `+` or `Tn+`.
fn is_renewal(line: &str) -> bool {
    let line = line.trim();
    line.strip_suffix('+')
        .is_some_and(|subject| subject.is_empty() || is_valid_trigger_id(subject))
}

/// Parse one complete command line issued by a Trigger with this exposure.
///
/// A renewal-only exposure is decided on the raw line before anything else
/// is looked at: only `+` and `Tn+` get further, and every other line, however
/// malformed, is an [`ErrorCode::Ring`] error (the stable error-code spelling
/// is retained while Ring leaves the core). For wider exposures the command
/// word is recognized and checked against the exposure before the line is
/// tokenized, so a command the exposure forbids is also refused with
/// [`ErrorCode::Ring`] however malformed the rest of the line is.
pub fn parse(line: &str, exposure: Exposure) -> Result<TgCommand, TgError> {
    if line.len() <= MAX_LINE_LEN {
        let trimmed = line.trim();
        if let Some(subject) = trimmed.strip_suffix('+') {
            if subject.is_empty() {
                return Ok(TgCommand::Renew { target: None });
            }
            if is_valid_trigger_id(subject) {
                return Ok(TgCommand::Renew {
                    target: Some(subject.to_owned()),
                });
            }
        }
    }
    if exposure.is_renewal_only() && (line.len() > MAX_LINE_LEN || !is_renewal(line)) {
        return Err(TgError::new(
            ErrorCode::Ring,
            format!("{} may only renew", exposure.label()),
        ));
    }
    if line.len() > MAX_LINE_LEN {
        return Err(syntax("the command is too long"));
    }
    if line.trim().is_empty() {
        return Err(syntax("empty command"));
    }
    let head = command_word(line);
    let renewal = head.is_some_and(|word| word.ends_with('+'));
    let parsed_head_op = if !renewal { head.and_then(Op::parse) } else { None };
    if !renewal {
        match parsed_head_op {
            Some(op) if !exposure.allows(op) => {
                return Err(TgError::new(
                    ErrorCode::Ring,
                    format!("{} may not use `{op}`", exposure.label()),
                ));
            }
            _ if exposure.is_renewal_only() => {
                return Err(TgError::new(
                    ErrorCode::Ring,
                    format!("{} may only renew", exposure.label()),
                ));
            }
            _ => {}
        }
    }

    let mut tokens = lex(line)?;
    let (op, rest_len) = {
        let slice = tokens.as_slice();
        let Some((first_opt, rest)) = slice.split_first() else {
            return Err(syntax("empty command"));
        };
        let Some(first) = first_opt.as_ref() else {
            return Err(syntax("empty command"));
        };

        // `+` and `Tn+` are the short renewals.
        if let Token::Word(word) = first
            && word.ends_with('+')
        {
            if !rest.is_empty() {
                return Err(syntax("nothing may follow a renewal"));
            }
            let subject = &word[..word.len() - 1];
            return Ok(TgCommand::Renew {
                target: if subject.is_empty() {
                    None
                } else {
                    Some(trigger_id(subject)?)
                },
            });
        }

        let Token::Word(verb) = first else {
            return Err(syntax("a command starts with a word"));
        };
        let Some(op) = parsed_head_op.or_else(|| Op::parse(verb)) else {
            return Err(TgError::new(
                ErrorCode::UnknownCommand,
                format!("unknown command `{verb}`"),
            ));
        };
        (op, rest.len())
    };
    let word_rest = &tokens.as_slice()[1..1 + rest_len];
    match op {
        Op::List => {
            exact(word_rest, 0, "list")?;
            Ok(TgCommand::List)
        }
        Op::Get => {
            let args = between(word_rest, 1, 2, "get Tn [path]")?;
            let path = match args.get(1) {
                Some(path) => Some(field_path(path)?),
                None => None,
            };
            Ok(TgCommand::Get { target: target(args[0])?, path })
        }
        Op::New => {
            let usage = "new <base|self|Tn|C<id>> {json}";
            if !has_json(&tokens, usage)? {
                return Err(usage_error(usage));
            }
            let anchor = {
                let word_rest = &tokens.as_slice()[1..1 + rest_len - 1];
                let args = exact(word_rest, 1, usage)?;
                match Anchor::parse(args[0]) {
                    Some(anchor @ (Anchor::Base | Anchor::SelfAnchor | Anchor::Trigger(_) | Anchor::Checkpoint(_))) => anchor,
                    _ => return Err(syntax("the anchor is base, self, Tn or C<id>")),
                }
            };
            let patch = pop_patch(&mut tokens, false, usage)?;
            Ok(TgCommand::New { anchor, patch })
        }
        Op::Copy => {
            let usage = "copy Tn [{json}]";
            let with_json = has_json(&tokens, usage)?;
            let target_id = {
                let word_rest = &tokens.as_slice()[1..1 + rest_len - usize::from(with_json)];
                let args = exact(word_rest, 1, usage)?;
                target(args[0])?
            };
            let patch = with_json
                .then(|| pop_patch(&mut tokens, false, usage))
                .transpose()?;
            Ok(TgCommand::Copy { target: target_id, patch })
        }
        Op::Set => {
            let usage = "set Tn {json}";
            if !has_json(&tokens, usage)? {
                return Err(usage_error(usage));
            }
            let target_id = {
                let word_rest = &tokens.as_slice()[1..1 + rest_len - 1];
                let args = exact(word_rest, 1, usage)?;
                target(args[0])?
            };
            let patch = pop_patch(&mut tokens, true, usage)?;
            Ok(TgCommand::Set { target: target_id, patch })
        }
        Op::Pause => {
            let args = exact(word_rest, 1, "pause Tn")?;
            Ok(TgCommand::Pause { target: lifecycle_target(args[0])? })
        }
        Op::Resume => {
            let args = exact(word_rest, 1, "resume Tn")?;
            Ok(TgCommand::Resume { target: lifecycle_target(args[0])? })
        }
        Op::Delete => {
            let args = exact(word_rest, 1, "delete Tn")?;
            Ok(TgCommand::Delete { target: target(args[0])? })
        }
        Op::Stop => {
            let args = between(word_rest, 1, 2, "stop Tn [fire|all]")?;
            let scope = match args.get(1) {
                Some(scope) => StopScope::parse(scope)
                    .ok_or_else(|| syntax("stop takes fire or all"))?,
                None => StopScope::Fire,
            };
            Ok(TgCommand::Stop { target: target(args[0])?, scope })
        }
        Op::Sleep => {
            let usage = "sleep <delay_ms> [json]";
            let with_json = has_json(&tokens, usage)?;
            let words_end = rest_len - usize::from(with_json);
            let delay_ms = {
                let word_rest = &tokens.as_slice()[1..1 + words_end];
                let args = exact(word_rest, 1, usage)?;
                sleep_delay_ms(args[0])?
            };
            let patch = with_json
                .then(|| pop_patch(&mut tokens, false, usage))
                .transpose()?;
            Ok(TgCommand::Sleep { delay_ms, patch })
        }
        Op::Renew => {
            let args = exact(word_rest, 1, "renew Tn")?;
            Ok(TgCommand::Renew { target: Some(target(args[0])?) })
        }
        Op::Extend => {
            let usage = "extend Tn {json}";
            if !has_json(&tokens, usage)? {
                return Err(usage_error(usage));
            }
            let target_id = {
                let word_rest = &tokens.as_slice()[1..1 + rest_len - 1];
                let args = exact(word_rest, 1, usage)?;
                target(args[0])?
            };
            let patch = pop_patch(&mut tokens, true, usage)?;
            Ok(TgCommand::Extend { target: target_id, patch })
        }
        // Same shape as `set`: one target and one JSON object, `"v"` allowed.
        Op::Reincarnate => {
            let usage = "reincarnate Tn {json}";
            if !has_json(&tokens, usage)? {
                return Err(usage_error(usage));
            }
            let target_id = {
                let word_rest = &tokens.as_slice()[1..1 + rest_len - 1];
                let args = exact(word_rest, 1, usage)?;
                target(args[0])?
            };
            let patch = pop_patch(&mut tokens, true, usage)?;
            Ok(TgCommand::Reincarnate { target: target_id, patch })
        }
        Op::Grant => {
            let usage = "grant <who> <Tn> <verb[:path]> [@|@@]";
            let args = between(word_rest, 3, 4, usage)?;
            let level = match args.get(3) {
                Some(&"@") => Level::Manage,
                Some(&"@@") => Level::ManageManage,
                Some(_) => return Err(syntax("the level mark is @ or @@")),
                None => Level::Use,
            };
            let holder = target(args[0])?;
            let target = target(args[1])?;
            let right = right(args[2])?;
            Ok(TgCommand::Grant { holder, target, right, level })
        }
        Op::Revoke => {
            let args = words(word_rest, "revoke <who> <Tn> <verb[:path]> [@|@@] | revoke <Tn> <caps>")?;
            if args.len() == 2 {
                // The capability form: one target and a comma separated list.
                let mut caps: Vec<Verb> = Vec::new();
                for name in args[1].split(',') {
                    let Some(verb) = capability(name) else {
                        return Err(TgError::new(
                            ErrorCode::Invalid,
                            format!("`{name}` is not a capability"),
                        ));
                    };
                    if caps.contains(&verb) {
                        return Err(TgError::new(
                            ErrorCode::Invalid,
                            format!("`{name}` is listed twice"),
                        ));
                    }
                    caps.push(verb);
                }
                return Ok(TgCommand::RevokeCaps { target: target(args[0])?, caps });
            }
            let usage = "revoke <who> <Tn> <verb[:path]> [@|@@]";
            let args = between(word_rest, 3, 4, usage)?;
            let level = match args.get(3) {
                Some(&"@") => Level::Manage,
                Some(&"@@") => Level::ManageManage,
                Some(_) => return Err(syntax("the level mark is @ or @@")),
                None => Level::Use,
            };
            let holder = target(args[0])?;
            let target = target(args[1])?;
            let right = right(args[2])?;
            Ok(TgCommand::Revoke { holder, target, right, level })
        }
        Op::Perms => {
            let args = up_to(word_rest, 1, "perms [Tn]")?;
            let target = match args.first() {
                Some(id) => Some(target(id)?),
                None => None,
            };
            Ok(TgCommand::Perms { target })
        }
    }
}

/// `new node:<id> {json}`: the one `new` spelling [`parse`] does not take.
///
/// [`parse`] keeps refusing `node:<id>` as the anchor of a `new` command; a
/// host that resolves history nodes accepts it through this entry. The line
/// is parsed by [`parse`] itself with the anchor word replaced by `base`, so
/// the exposure, the length limit, the lexing and the patch rules are
/// the same; only the anchor of the result is the node. Every other line is
/// returned as [`parse`] returns it.
pub fn parse_node_new(line: &str, exposure: Exposure) -> Result<TgCommand, TgError> {
    let trimmed = line.trim_start();
    let node = trimmed
        .strip_prefix("new")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(str::trim_start)
        .and_then(|rest| rest.split_once(char::is_whitespace))
        .and_then(|(word, tail)| match Anchor::parse(word) {
            Some(Anchor::Node(id)) => Some((id, tail)),
            _ => None,
        });
    let Some((id, tail)) = node else {
        return parse(line, exposure);
    };
    // The length limit and the exposure gate are judged on the line as it arrived.
    if line.len() > MAX_LINE_LEN || !exposure.allows(Op::New) {
        return parse(line, exposure);
    }
    match parse(&format!("new base {tail}"), exposure)? {
        TgCommand::New { patch, .. } => Ok(TgCommand::New {
            anchor: Anchor::Node(id),
            patch,
        }),
        other => Ok(other),
    }
}

/// The command table of `docs/CONTRACT.md`: syntax and meaning of every
/// command, in grammar order.
pub const COMMANDS: &[(&str, &str)] = &[
    ("+", "续订来源 Trigger，不增加次数和寿命"),
    ("Tn+", "同上，显式写自己的编号"),
    ("list", "列出可见 Trigger 及自己的权限"),
    ("get Tn [path]", "查看配置与状态；无 read 权限的字段不显示"),
    ("new <anchor> {json}", "anchor 为 base、self、Tn 或 C<id>；可指定 target"),
    ("copy Tn [{json}]", "复制配置并附增量；不复制授权、在途状态、已消耗次数"),
    ("set Tn {json}", "只输出增量；可带 \"v\": N 作乐观并发条件；任一字段失败整条拒绝"),
    ("pause Tn", "阻止新的发射，保留相位与额度；Tn 可替换为 group:名称，逐个检查可见成员权限"),
    ("resume Tn", "恢复新的发射，亦支持 group:名称"),
    ("delete Tn", "撤销该代实例的全部运行权限并终止"),
    ("stop Tn [fire|all]", "fire（默认）只撤发射权；all 彻底销毁"),
    ("sleep <delay_ms> [json]", "仅 R0 与开启 management 的 R1：在本轮提交时于 now_ms+delay 创建以 self 为锚的一次性模型子代，并停止当前发射；delay 为 1..=3600000 的十进制毫秒"),
    ("renew Tn", "续订自己，不增加次数和寿命"),
    ("extend Tn {json}", "只改 limits，并重新准入"),
    (
        "reincarnate Tn {json}",
        "以当前配置产生新代际：旧代际退役，新实例得新编号；只有它能改身份字段",
    ),
    ("grant <who> <Tn> <verb[:path]> [@|@@]", "把权限授予另一个 Trigger"),
    ("revoke <who> <Tn> <verb[:path]> [@|@@]", "收回自己发出的授权，下游授权随之失效"),
    ("revoke <Tn> <caps>", "撤销该实例的内核能力位（逗号分隔），其余位保留；停发射用 stop"),
    ("perms [Tn]", "自己的权限及其来源"),
];
