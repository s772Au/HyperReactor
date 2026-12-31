//! Unified JSON command front end: normalizes and validates one command in any
//! accepted shape into a [`Command`], before the protocol state machines number
//! and seal it. `docs/PROTOCOLS.md` is the normative description of the unified
//! JSON command mode.

use crate::host::intent::{
    EditOp, Effect, IntentKind, Op, Resource, Target, TrackAlgorithmRef, TrackMethod,
};
use super::ParseError;
use serde_json::{Map, Value, json};

// ---------------------------------------------------------------------------
// Unified JSON command mode
// ---------------------------------------------------------------------------

// Bounds taken from the existing browser command path (`browser/run.mjs`).
const MAX_AFTER: usize = 32;
const MAX_SET: usize = 128;
const MAX_STEPS: usize = 16;
const MAX_TEXT: usize = 8192;
const MAX_PAYLOAD: usize = 2048;
const MAX_PROGRAM: usize = 2048;
const MAX_WAIT_MS: u64 = 3000;

/// Non-effect command words accepted in command position. Effect names come
/// from `intent::Op::ALL` so the parser cannot drift from the intent enum.
const COMMAND_OPS: &[&str] = &[
    "tg", "macro", "define", "signal", "call", "reply", "edit", "sql",
    "program", "text", "wait", "end", "renew",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Command,
    /// A macro step: no `resources`, no nested management. A legacy define
    /// step's `after` is lifted out by the define arm before parsing the body.
    Step,
}

/// One parsed command, before it is numbered.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Command {
    Effect(Effect),
    View(Value),
    Trace(Value),
    Manage { tg: String },
    Macro { id: String, args: Vec<Value>, selector_run: bool },
    Define {
        target: String,
        code: String,
        steps: Vec<Value>,
    },
    Publish(Value),
    Signal { to: String, payload: Value },
    Call { to: String, args: Value },
    Reply { value: Value },
    Edit(Vec<EditOp>),
    Sql { query: String, args: Vec<Value> },
    Program {
        program: String,
        function: Option<String>,
        args: Vec<Value>,
    },
    Text(String),
    Wait { ms: u64 },
    End,
    Renew,
}

impl Command {
    fn op(&self) -> &'static str {
        match self {
            Self::Effect(e) => e.op.name(),
            Self::View(_) => "view",
            Self::Trace(_) => "trace",
            Self::Manage { .. } => "tg",
            Self::Macro { .. } => "macro",
            Self::Define { .. } => "define",
            Self::Publish(_) => "define",
            Self::Signal { .. } => "signal",
            Self::Call { .. } => "call",
            Self::Reply { .. } => "reply",
            Self::Edit(_) => "edit",
            Self::Sql { .. } => "sql",
            Self::Program { .. } => "program",
            Self::Text(_) => "text",
            Self::Wait { .. } => "wait",
            Self::End => "end",
            Self::Renew => "renew",
        }
    }

    pub(super) fn into_kind(self) -> IntentKind {
        match self {
            Self::Effect(e) => IntentKind::Effect(e),
            Self::View(raw) => IntentKind::View(raw),
            Self::Trace(raw) => IntentKind::Trace(raw),
            Self::Manage { tg } => IntentKind::Manage { tg },
            Self::Macro { id, args, .. } => IntentKind::Macro { id, args },
            Self::Define {
                target,
                code,
                steps,
            } => IntentKind::Define {
                target,
                code,
                steps,
            },
            Self::Publish(spec) => IntentKind::Publish { spec },
            Self::Signal { to, payload } => IntentKind::Signal { to, payload },
            Self::Call { to, args } => IntentKind::Call { to, args },
            Self::Reply { value } => IntentKind::Reply { value },
            Self::Edit(ops) => IntentKind::Edit(ops),
            Self::Sql { query, args } => IntentKind::Sql { query, args },
            Self::Program {
                program,
                function,
                args,
            } => IntentKind::Program {
                program,
                function,
                args,
            },
            Self::Text(text) => IntentKind::Text(text),
            // The vocabulary carries a barrier, not a duration.
            Self::Wait { .. } => IntentKind::Wait,
            Self::End => IntentKind::End,
            Self::Renew => IntentKind::Renew,
        }
    }

    /// The canonical form, used to store macro steps.
    fn canonical(&self) -> Value {
        match self {
            Self::Effect(e) => {
                let mut params = Map::new();
                match &e.target {
                    Target::None => {}
                    Target::Point { x, y } => {
                        params.insert("x".into(), json!(x));
                        params.insert("y".into(), json!(y));
                    }
                    Target::Object { id } => {
                        params.insert("id".into(), json!(id));
                    }
                    Target::Drag { from_x, from_y, to_x, to_y } => {
                        params.insert("from_x".into(), json!(from_x));
                        params.insert("from_y".into(), json!(from_y));
                        params.insert("to_x".into(), json!(to_x));
                        params.insert("to_y".into(), json!(to_y));
                    }
                    Target::DragObject { id, to_x, to_y } => {
                        params.insert("id".into(), json!(id));
                        params.insert("to_x".into(), json!(to_x));
                        params.insert("to_y".into(), json!(to_y));
                    }
                    Target::Track { id, method } => {
                        params.insert("id".into(), json!(id));
                        params.insert("method".into(), json!(method.name()));
                    }
                    Target::TrackName { name } => {
                        params.insert("name".into(), json!(name));
                    }
                    Target::TrackAlgorithm { id, algorithm } => {
                        params.insert("id".into(), json!(id));
                        params.insert("algorithm".into(), json!(algorithm.name));
                        if let Some(version) = algorithm.version { params.insert("version".into(), json!(version)); }
                    }
                    Target::TrackNameAlgorithm { name, algorithm } => {
                        params.insert("name".into(), json!(name));
                        params.insert("algorithm".into(), json!(algorithm.name));
                        if let Some(version) = algorithm.version { params.insert("version".into(), json!(version)); }
                    }
                    Target::Set { ids } => {
                        params.insert("ids".into(), json!(ids));
                    }
                }
                if let Some(text) = &e.text {
                    params.insert("text".into(), json!(text));
                }
                if let Some(count) = e.count {
                    params.insert("count".into(), json!(count));
                }
                if let Some(window) = e.window {
                    params.insert("window".into(), json!(window));
                }
                if e.restore {
                    params.insert("restore".into(), json!(true));
                }
                json!({ e.op.name(): Value::Object(params) })
            }
            Self::View(raw) => json!({"view": raw}),
            Self::Trace(raw) => json!({"trace": raw}),
            Self::Manage { tg } => json!({"tg": {"cmd": tg}}),
            Self::Macro { id, args, .. } => json!({"macro": {"id": id, "args": args}}),
            Self::Define {
                target,
                code,
                steps,
            } => json!({"define": {"target": target, "code": code, "steps": steps}}),
            Self::Publish(spec) => json!({"define": spec}),
            Self::Signal { to, payload } => json!({"signal": {"to": to, "payload": payload}}),
            Self::Call { to, args } => json!({"call": {"to": to, "args": args}}),
            Self::Reply { value } => json!({"reply": value}),
            Self::Edit(ops) => json!({"edit": ops}),
            Self::Sql { query, args } => json!({"sql": {"query": query, "args": args}}),
            Self::Program {
                program,
                function,
                args,
            } => json!({"program": {"program": program, "function": function, "args": args}}),
            Self::Text(text) => json!({"text": text}),
            Self::Wait { ms } => json!({"wait": {"ms": ms}}),
            Self::End => json!({"end": null}),
            Self::Renew => json!({"renew": null}),
        }
    }
}

fn canonical_op(key: &str) -> Option<&'static str> {
    if let Some(op) = op_kind(key) {
        return Some(op.name());
    }
    if let Some(command) = COMMAND_OPS.iter().copied().find(|command| *command == key) {
        return Some(command);
    }
    match key {
        // Browser aliases; they canonicalize to the same operation names.
        "look" => Some("capture"),
        "done" => Some("end"),
        "memory" => Some("text"),
        "run" => Some("macro"),
        "emit" => Some("signal"),
        _ => None,
    }
}

/// Operations a macro step may use: any effect in `Op` plus the barrier,
/// signal and program commands.
fn step_op(name: &str) -> bool {
    op_kind(name).is_some() || matches!(name, "signal" | "program" | "wait")
}

/// Whether a legacy `define` step has a shape the command parser cannot
/// canonicalize into one supported step operation plus optional `after`.
/// Such a value is handed to the host macro translator unchanged so it can
/// refuse it with a precise `intent.refused` reason (and zero side effects)
/// instead of aborting the model stream as a generic malformed command.
/// The shape check is only consulted after `parse_command` already rejected
/// the step, so every previously accepted command (including flat `fill` +
/// `text`) keeps its existing validation and canonical form.
fn legacy_step_needs_host_refusal(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return true;
    };
    let mut operations = 0usize;
    let mut extra = 0usize;
    for key in object.keys() {
        match key.as_str() {
            // `after` is lifted and passed back separately; `resources` keeps
            // the parser's own explicit Unsupported("resources in step")
            // error. Neither is an extra sibling field of the operation.
            "after" | "resources" => {}
            // The browser's flat fill writes its text beside the operation;
            // parse_command handles that shape and its own errors stay as-is.
            "text" if object.contains_key("fill") => {}
            other => match canonical_op(other) {
                Some(op) if step_op(op) => operations += 1,
                _ => extra += 1,
            },
        }
    }
    // Only shapes that actually name at least one supported step operation
    // (plus an extra sibling field or a second operation) move to the host;
    // an operation outside the step vocabulary keeps the parser's existing
    // Unsupported error (tested by host_parser).
    operations >= 1 && (operations > 1 || extra > 0)
}

fn object(v: &Value) -> Result<&Map<String, Value>, ParseError> {
    v.as_object().ok_or(ParseError::Malformed)
}

/// JSON integers as a JavaScript reader sees them: `1.0` and `1e2` count.
fn as_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    (f.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(&f)).then_some(f as u64)
}

fn as_i32(v: &Value) -> Option<i32> {
    if let Some(n) = v.as_i64() {
        return i32::try_from(n).ok();
    }
    let f = v.as_f64()?;
    (f.fract() == 0.0 && f >= i32::MIN as f64 && f <= i32::MAX as f64).then_some(f as i32)
}

fn as_u32(v: &Value) -> Option<u32> {
    u32::try_from(as_u64(v)?).ok()
}

fn string<'a>(m: &'a Map<String, Value>, key: &str) -> Result<&'a str, ParseError> {
    m.get(key).and_then(Value::as_str).ok_or(ParseError::Malformed)
}

fn non_empty<'a>(m: &'a Map<String, Value>, key: &str) -> Result<&'a str, ParseError> {
    let s = string(m, key)?;
    if s.is_empty() {
        return Err(ParseError::Malformed);
    }
    Ok(s)
}

fn array(m: &Map<String, Value>, key: &str) -> Result<Vec<Value>, ParseError> {
    match m.get(key) {
        Some(v) => v.as_array().cloned().ok_or(ParseError::Malformed),
        None => Ok(Vec::new()),
    }
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encoded_len(v: &Value) -> usize {
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, v).map_or(usize::MAX, |()| counter.0)
}

fn object_id(v: &Value) -> Result<u64, ParseError> {
    as_u64(v).filter(|n| *n >= 1).ok_or(ParseError::Malformed)
}

fn parse_after(v: &Value) -> Result<Vec<u64>, ParseError> {
    let items = v.as_array().ok_or(ParseError::Malformed)?;
    if items.len() > MAX_AFTER {
        return Err(ParseError::Malformed);
    }
    items.iter().map(as_u64).collect::<Option<Vec<u64>>>().ok_or(ParseError::Malformed)
}

fn parse_resources(v: &Value) -> Result<Vec<Resource>, ParseError> {
    let items = v.as_array().ok_or(ParseError::Malformed)?;
    let mut out: Vec<Resource> = Vec::with_capacity(items.len());
    for item in items {
        let class = Resource::parse(item.as_str().ok_or(ParseError::Malformed)?)
            .ok_or(ParseError::Malformed)?;
        if out.contains(&class) {
            return Err(ParseError::Malformed);
        }
        out.push(class);
    }
    Ok(out)
}

fn no_after(after: Option<Vec<u64>>) -> Result<(), ParseError> {
    if after.is_some() {
        return Err(ParseError::Unsupported("after is only valid on an effect"));
    }
    Ok(())
}

fn no_resources(resources: Option<Vec<Resource>>) -> Result<(), ParseError> {
    if resources.is_some() {
        return Err(ParseError::Malformed);
    }
    Ok(())
}

/// The kernel's single-tool shape: `{"action": <externally tagged Action>}`.
/// Native names and fields may need translation (`type` to `fill`,
/// `drag_object.object` to `drag.id`). Preserve the kernel's integer and
/// unknown-field checks. Numeric key codes still require a key name.
fn native_action(raw: &Value) -> Result<(&'static str, Value), ParseError> {
    let (name, params) = match raw {
        Value::String(s) => match s.as_str() {
            "capture" => ("capture", Value::Null),
            _ => return Err(ParseError::Malformed),
        },
        Value::Object(m) => {
            let mut entries = m.iter();
            let (Some((name, params)), None) = (entries.next(), entries.next()) else {
                return Err(ParseError::Malformed);
            };
            let canonical = match name.as_str() {
                "drag" | "drag_object" => {
                    use crate::tools::Action;
                    let action: Action = serde::Deserialize::deserialize(raw)
                        .map_err(|_| ParseError::Malformed)?;
                    let drag = match action {
                        Action::Drag { .. } => (*params).clone(),
                        Action::DragObject { object, to_x, to_y } => {
                            json!({"id": object, "to_x": to_x, "to_y": to_y})
                        }
                        _ => return Err(ParseError::Malformed),
                    };
                    return Ok(("drag", drag));
                }
                "click" => "click",
                "move" => "move",
                "type" => "fill",
                "hold_key" => "hold_key",
                "hold_button" => "hold_button",
                "focus" => "focus",
                "virtual_click" => "virtual_click",
                "speak" => "speak",
                "display" => "display",
                "announce" => "announce",
                // The unit variant also has an object form.
                "capture" if params.is_null() => "capture",
                _ => return Err(ParseError::Malformed),
            };
            let fields: &[&str] = match canonical {
                "click" => &["x", "y"],
                "move" => &["x", "y", "restore"],
                "fill" | "speak" | "display" | "announce" => &["text"],
                "hold_key" => &["code"],
                "hold_button" => &["button"],
                "focus" => &["window", "restore"],
                "virtual_click" => &["window", "x", "y"],
                _ => &[],
            };
            if !fields.is_empty() {
                let m = object(params)?;
                if m.keys().any(|k| !fields.contains(&k.as_str())) {
                    return Err(ParseError::Malformed);
                }
                // The kernel's integers do not deserialize from
                // floating-point literals such as `1.0` or `1e2`.
                if m.values()
                    .any(|v| v.is_number() && v.as_i64().is_none() && v.as_u64().is_none())
                {
                    return Err(ParseError::Malformed);
                }
            }
            (canonical, (*params).clone())
        }
        _ => return Err(ParseError::Malformed),
    };
    Ok((name, params))
}

/// A scalar operation value in the browser's flat shape.
fn scalar_alias(op: &str, raw: &Value) -> Result<Value, ParseError> {
    match (op, raw) {
        ("click" | "dblclick" | "move" | "drag" | "scroll" | "hover", Value::Number(_)) => {
            Ok(json!({"id": raw}))
        }
        ("track", Value::Number(_)) => Ok(json!({"id": raw})),
        ("track", Value::String(_)) => Ok(json!({"name": raw})),
        ("any", Value::Array(_)) => Ok(json!({"ids": raw})),
        ("tg", Value::String(_)) => Ok(json!({"cmd": raw})),
        ("macro", Value::String(_)) => Ok(json!({"id": raw})),
        ("sql", Value::String(_)) => Ok(json!({"query": raw})),
        ("program", Value::String(_)) => Ok(json!({"program": raw})),
        ("text", Value::String(_)) => Ok(raw.clone()),
        ("wait", Value::Number(_)) => Ok(json!({"ms": raw})),
        ("capture" | "end", Value::Bool(true)) => Ok(Value::Null),
        ("edit", Value::Array(_)) => Ok(raw.clone()),
        _ => Err(ParseError::Malformed),
    }
}

/// Turn the operation value and any flat sibling parameters into the
/// canonical parameter object of `op`.
fn normalize(op: &str, raw: Value, flat: &[(&str, &Value)]) -> Result<Value, ParseError> {
    if flat.is_empty() {
        return match raw {
            Value::Object(_) => Ok(raw),
            Value::Null => Ok(Value::Object(Map::new())),
            other => scalar_alias(op, &other),
        };
    }
    if raw.is_object() {
        // Parameters given both nested and flat.
        return Err(ParseError::Malformed);
    }
    let allowed: &[&str] = match op {
        "fill" => &["text"],
        "any" => &["count"],
        "track" => &["method", "algorithm", "version"],
        "define" => &["code", "steps"],
        "signal" => &["message"],
        _ => return Err(ParseError::Malformed),
    };
    if flat.iter().any(|(k, _)| !allowed.contains(k)) {
        return Err(ParseError::Malformed);
    }
    let mut params = Map::new();
    let primary = match op {
        "fill" => {
            if raw.is_null() {
                None
            } else {
                Some("id")
            }
        }
        "any" => Some("ids"),
        "track" => Some(if raw.is_string() { "name" } else { "id" }),
        "define" => Some("target"),
        _ => Some("to"),
    };
    if let Some(key) = primary {
        params.insert(key.into(), raw);
    }
    for &(k, v) in flat {
        let key = if op == "signal" && k == "message" {
            "payload"
        } else {
            k
        };
        params.insert(key.into(), v.clone());
    }
    Ok(Value::Object(params))
}

fn point_or_object(params: &Value) -> Result<Target, ParseError> {
    let m = object(params)?;
    match m.len() {
        1 => Ok(Target::Object {
            id: object_id(m.get("id").ok_or(ParseError::Malformed)?)?,
        }),
        2 => Ok(Target::Point {
            x: as_i32(m.get("x").ok_or(ParseError::Malformed)?).ok_or(ParseError::Malformed)?,
            y: as_i32(m.get("y").ok_or(ParseError::Malformed)?).ok_or(ParseError::Malformed)?,
        }),
        _ => Err(ParseError::Malformed),
    }
}

fn drag_target(params: &Value) -> Result<Target, ParseError> {
    let m = object(params)?;
    // Keep old single-target calls parseable so the executor can refuse
    // just that intent and its dependents without inventing a drop point.
    if m.len() <= 2 {
        return point_or_object(params);
    }
    let coord = |key| m.get(key).and_then(as_i32).ok_or(ParseError::Malformed);
    let (to_x, to_y) = (coord("to_x")?, coord("to_y")?);
    match m.len() {
        3 => Ok(Target::DragObject {
            id: object_id(m.get("id").ok_or(ParseError::Malformed)?)?,
            to_x,
            to_y,
        }),
        4 => Ok(Target::Drag {
            from_x: coord("from_x")?,
            from_y: coord("from_y")?,
            to_x,
            to_y,
        }),
        _ => Err(ParseError::Malformed),
    }
}

/// Remove an optional boolean flag. Absent means `false`.
fn flag(m: &mut Map<String, Value>, key: &str) -> Result<bool, ParseError> {
    match m.remove(key) {
        Some(v) => v.as_bool().ok_or(ParseError::Malformed),
        None => Ok(false),
    }
}

/// The names `input::Button` deserializes from.
const BUTTONS: &[&str] = &["left", "right", "middle", "x1", "x2"];

fn effect(
    op: Op,
    target: Target,
    text: Option<String>,
    count: Option<u32>,
    after: Option<Vec<u64>>,
    resources: Option<Vec<Resource>>,
) -> Result<Command, ParseError> {
    effect_with(op, target, text, count, None, false, after, resources)
}

#[allow(clippy::too_many_arguments)]
fn effect_with(
    op: Op,
    target: Target,
    text: Option<String>,
    count: Option<u32>,
    window: Option<u64>,
    restore: bool,
    after: Option<Vec<u64>>,
    resources: Option<Vec<Resource>>,
) -> Result<Command, ParseError> {
    let mut all: Vec<Resource> = op.resources().to_vec();
    // Only classes beyond the ones `op` already needs become class leases.
    // `all` keeps the historical required ∪ declared list for consumers.
    let mut extra: Vec<Resource> = Vec::new();
    if let Some(declared) = resources {
        // An explicit declaration may add classes, never drop a required one.
        for class in op.resources() {
            if !declared.contains(class) {
                return Err(ParseError::Resource);
            }
        }
        for class in declared {
            if !op.resources().contains(&class) && !extra.contains(&class) {
                extra.push(class);
            }
            if !all.contains(&class) {
                all.push(class);
            }
        }
    }
    Ok(Command::Effect(Effect {
        op,
        target,
        text,
        count,
        window,
        restore,
        after: after.unwrap_or_default(),
        resources: all,
        extra_resources: extra,
    }))
}

fn op_kind(name: &str) -> Option<Op> {
    Op::ALL.iter().copied().find(|op| op.name() == name)
}

/// Parse and syntactically validate one algorithm reference. Unknown names or
/// disabled/forged versions are resolved against the Host registry before any
/// candidate query/action; the parser only enforces identifier/version shape.
fn algorithm_ref(name: &str, version: Option<&Value>) -> Result<TrackAlgorithmRef, ParseError> {
    if !crate::host::tracking::valid_algorithm_name(name) {
        return Err(ParseError::Malformed);
    }
    let version = match version {
        Some(value) => Some(as_u32(value).filter(|version| *version >= 1).ok_or(ParseError::Malformed)?),
        None => None,
    };
    Ok(TrackAlgorithmRef::new(name, version))
}

/// Published names use the registry's label rules. A pin is the canonical
/// decimal spelling emitted in a selector menu, never a fallback to latest.
pub(crate) fn macro_reference(raw: &str) -> Option<(&str, Option<u32>)> {
    use crate::macros::def::{MAX_ID_LEN, is_label};
    let (id, version) = match raw.split_once('@') {
        Some((id, pin)) => {
            if pin.starts_with('0') || !pin.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (id, Some(pin.parse().ok()?))
        }
        None => (raw, None),
    };
    is_label(id, MAX_ID_LEN).then_some((id, version))
}

fn parse_canonical(
    op: &'static str,
    params: Value,
    after: Option<Vec<u64>>,
    resources: Option<Vec<Resource>>,
) -> Result<Command, ParseError> {
    match op {
        "drag" => effect(Op::Drag, drag_target(&params)?, None, None, after, resources),
        "click" | "dblclick" | "hover" => effect(
            op_kind(op).ok_or(ParseError::Unsupported("unknown operation"))?,
            point_or_object(&params)?,
            None,
            None,
            after,
            resources,
        ),
        "scroll" => {
            let mut p = object(&params)?.clone();
            let text = match p.remove("text") {
                Some(value) => Some(value.as_str().ok_or(ParseError::Malformed)?.to_owned()),
                None => None,
            };
            effect(
                Op::Scroll,
                point_or_object(&Value::Object(p))?,
                text,
                None,
                after,
                resources,
            )
        }
        "move" => {
            let mut p = object(&params)?.clone();
            let restore = flag(&mut p, "restore")?;
            effect_with(
                Op::Move,
                point_or_object(&Value::Object(p))?,
                None,
                None,
                None,
                restore,
                after,
                resources,
            )
        }
        "hold_key" => {
            let m = object(&params)?;
            if m.len() != 1 {
                return Err(ParseError::Malformed);
            }
            // `text` is canonical, `key` its alias. The name is kept as
            // written: the adapter interprets it.
            let name = match (m.get("text"), m.get("key"), m.get("code")) {
                (Some(t), None, None) | (None, Some(t), None) => {
                    t.as_str().ok_or(ParseError::Malformed)?
                }
                (None, None, Some(code)) if code.is_number() => {
                    // A browser adapter would read the decimal string as a
                    // digit key. The kernel's key code has no key name.
                    return Err(ParseError::Unsupported(
                        "numeric key code has no browser mapping; use a key name",
                    ));
                }
                _ => return Err(ParseError::Malformed),
            };
            if name.trim().is_empty() {
                return Err(ParseError::Malformed);
            }
            effect(Op::HoldKey, Target::None, Some(name.to_owned()), None, after, resources)
        }
        "hold_button" => {
            let m = object(&params)?;
            if m.len() != 1 {
                return Err(ParseError::Malformed);
            }
            // `text` is canonical; `button` is the kernel's parameter name.
            let text = match (m.get("text"), m.get("button")) {
                (Some(t), None) => t.as_str().ok_or(ParseError::Malformed)?,
                (None, Some(b)) => b.as_str().ok_or(ParseError::Malformed)?,
                _ => return Err(ParseError::Malformed),
            };
            if !BUTTONS.contains(&text) {
                return Err(ParseError::Malformed);
            }
            effect(
                Op::HoldButton,
                Target::None,
                Some(text.to_owned()),
                None,
                after,
                resources,
            )
        }
        "focus" => {
            let mut p = object(&params)?.clone();
            let restore = flag(&mut p, "restore")?;
            if p.len() != 1 {
                return Err(ParseError::Malformed);
            }
            let window = as_u64(p.get("window").ok_or(ParseError::Malformed)?)
                .ok_or(ParseError::Malformed)?;
            effect_with(
                Op::Focus,
                Target::None,
                None,
                None,
                Some(window),
                restore,
                after,
                resources,
            )
        }
        "virtual_click" => {
            let m = object(&params)?;
            if m.len() != 3 {
                return Err(ParseError::Malformed);
            }
            let window = as_u64(m.get("window").ok_or(ParseError::Malformed)?)
                .ok_or(ParseError::Malformed)?;
            let x = as_i32(m.get("x").ok_or(ParseError::Malformed)?).ok_or(ParseError::Malformed)?;
            let y = as_i32(m.get("y").ok_or(ParseError::Malformed)?).ok_or(ParseError::Malformed)?;
            effect_with(
                Op::VirtualClick,
                Target::Point { x, y },
                None,
                None,
                Some(window),
                false,
                after,
                resources,
            )
        }
        "fill" => {
            let m = object(&params)?;
            let text = string(m, "text")?.to_owned();
            let target = match m.len() {
                1 => Target::None,
                2 => Target::Object {
                    id: object_id(m.get("id").ok_or(ParseError::Malformed)?)?,
                },
                3 => Target::Point {
                    x: m.get("x").and_then(as_i32).ok_or(ParseError::Malformed)?,
                    y: m.get("y").and_then(as_i32).ok_or(ParseError::Malformed)?,
                },
                _ => return Err(ParseError::Malformed),
            };
            effect(Op::Fill, target, Some(text), None, after, resources)
        }
        "press" | "key_down" | "key_up" | "speak" | "display" | "announce" => {
            let m = object(&params)?;
            let text = non_empty(m, "text")?.to_owned();
            if m.len() != 1 {
                return Err(ParseError::Malformed);
            }
            effect(
                op_kind(op).ok_or(ParseError::Unsupported("unknown operation"))?,
                Target::None,
                Some(text),
                None,
                after,
                resources,
            )
        }
        "capture" => {
            if !params.is_null() && !object(&params)?.is_empty() {
                return Err(ParseError::Malformed);
            }
            effect(Op::Capture, Target::None, None, None, after, resources)
        }
        "any" => {
            let m = object(&params)?;
            let ids = m
                .get("ids")
                .and_then(Value::as_array)
                .ok_or(ParseError::Malformed)?;
            let count = as_u32(m.get("count").ok_or(ParseError::Malformed)?)
                .ok_or(ParseError::Malformed)?;
            if m.len() != 2 || ids.is_empty() || ids.len() > MAX_SET {
                return Err(ParseError::Malformed);
            }
            let mut set: Vec<u64> = Vec::with_capacity(ids.len());
            for id in ids {
                let id = object_id(id)?;
                if set.contains(&id) {
                    return Err(ParseError::Malformed);
                }
                set.push(id);
            }
            if count == 0 {
                return Err(ParseError::Malformed);
            }
            // First deliverable contract: one invocation clicks one member.
            // Multi-select stays unimplemented and is refused here so the menu,
            // parser and executor cannot disagree about what a call will do.
            if count != 1 {
                return Err(ParseError::Unsupported(
                    "any clicks exactly one member; count must be 1 and multi-select is not supported",
                ));
            }
            effect(
                Op::Any,
                Target::Set { ids: set },
                None,
                Some(count),
                after,
                resources,
            )
        }
        "track" => {
            let m = object(&params)?;
            // Only these keys are accepted. Miri/all targets are denied by key
            // checking below as well as by the structural rules.
            if m.keys().any(|key| !matches!(key.as_str(), "name" | "id" | "method" | "algorithm" | "version")) {
                return Err(ParseError::Malformed);
            }
            let has_name = m.contains_key("name");
            let has_id = m.contains_key("id");
            if has_name == has_id {
                return Err(ParseError::Malformed);
            }
            let has_method = m.contains_key("method");
            let has_algorithm = m.contains_key("algorithm");
            let version = m.get("version");
            if version.is_some() && !has_method && !has_algorithm {
                return Err(ParseError::Malformed);
            }
            if has_name {
                // Candidate r3 configured binding path: name addresses the
                // configured binding. method stays legacy numeric-only and is
                // still refused with name (no silent overload); algorithm is
                // the separate P04 selector for a new binding of this name.
                if has_method || has_id {
                    return Err(ParseError::Malformed);
                }
                let value = m.get("name").ok_or(ParseError::Malformed)?;
                let name = non_empty(m, "name")?;
                if value.as_str().is_none()
                    || name.trim().is_empty()
                    || name.len() > MAX_TEXT
                    || name.chars().any(char::is_control)
                {
                    return Err(ParseError::Malformed);
                }
                if let Some(algorithm_value) = m.get("algorithm") {
                    let algorithm_name = algorithm_value.as_str().ok_or(ParseError::Malformed)?;
                    let algorithm = algorithm_ref(algorithm_name, version)?;
                    return effect(
                        Op::Track,
                        Target::TrackNameAlgorithm { name: name.to_owned(), algorithm },
                        None,
                        None,
                        after,
                        resources,
                    );
                }
                return effect(
                    Op::Track,
                    Target::TrackName { name: name.to_owned() },
                    None,
                    None,
                    after,
                    resources,
                );
            }
            // Numeric reference, legacy id/method shape.
            if has_method && has_algorithm {
                return Err(ParseError::Malformed);
            }
            let id = object_id(m.get("id").ok_or(ParseError::Malformed)?)?;
            if has_algorithm {
                let algorithm_name = m.get("algorithm").and_then(Value::as_str).ok_or(ParseError::Malformed)?;
                let algorithm = algorithm_ref(algorithm_name, version)?;
                return effect(
                    Op::Track,
                    Target::TrackAlgorithm { id, algorithm },
                    None,
                    None,
                    after,
                    resources,
                );
            }
            let method = match m.get("method") {
                Some(v) => TrackMethod::parse(v.as_str().ok_or(ParseError::Malformed)?)
                    .ok_or(ParseError::Malformed)?,
                None => TrackMethod::default(),
            };
            if let Some(version_value) = version {
                let pinned = as_u32(version_value).filter(|version| *version >= 1).ok_or(ParseError::Malformed)?;
                return effect(
                    Op::Track,
                    Target::TrackAlgorithm { id, algorithm: TrackAlgorithmRef::new(method.name(), Some(pinned)) },
                    None,
                    None,
                    after,
                    resources,
                );
            }
            effect(Op::Track, Target::Track { id, method }, None, None, after, resources)
        }
        "tg" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            let tg = non_empty(m, "cmd")?;
            if m.len() != 1 || tg.trim().is_empty() || tg.len() > MAX_TEXT {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Manage { tg: tg.to_owned() })
        }
        "macro" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            let id = non_empty(m, "id")?;
            if !m.keys().all(|k| matches!(k.as_str(), "id" | "args"))
                || macro_reference(id).is_none()
            {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Macro {
                id: id.to_owned(),
                args: array(m, "args")?,
                selector_run: false,
            })
        }
        "define" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            if let Some(macro_value) = m.get("macro") {
                if !m.keys().all(|k| matches!(k.as_str(), "macro" | "bind" | "grant" | "label")) {
                    return Err(ParseError::Malformed);
                }
                let mut out = Map::new();
                out.insert("macro".into(), macro_value.clone());
                if let Some(bind) = m.get("bind") {
                    let b = object(bind)?;
                    if b.len() != 2 || !b.contains_key("target") || !b.contains_key("code") {
                        return Err(ParseError::Malformed);
                    }
                    let target = non_empty(b, "target")?;
                    let code = non_empty(b, "code")?;
                    if !code.bytes().all(|c| c.is_ascii_alphanumeric()) || code.len() != 1 {
                        return Err(ParseError::Malformed);
                    }
                    out.insert("bind".into(), json!({"target": target, "code": code}));
                }
                if let Some(grant) = m.get("grant") {
                    let items = grant.as_array().ok_or(ParseError::Malformed)?;
                    if items.len() > 32
                        || !items.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                    {
                        return Err(ParseError::Malformed);
                    }
                    out.insert("grant".into(), grant.clone());
                }
                if let Some(label) = m.get("label") {
                    let text = label.as_str().ok_or(ParseError::Malformed)?;
                    if text.is_empty() || text.len() > 64 {
                        return Err(ParseError::Malformed);
                    }
                    out.insert("label".into(), Value::String(text.to_owned()));
                }
                return Ok(Command::Publish(Value::Object(out)));
            }
            if m.len() != 3 {
                return Err(ParseError::Malformed);
            }
            let target = non_empty(m, "target")?.to_owned();
            let code = non_empty(m, "code")?;
            if !matches!(code.as_bytes(), [b'A'..=b'Z']) {
                return Err(ParseError::Malformed);
            }
            let steps = m
                .get("steps")
                .and_then(Value::as_array)
                .ok_or(ParseError::Malformed)?;
            if steps.len() > MAX_STEPS {
                return Err(ParseError::Malformed);
            }
            let mut out = Vec::with_capacity(steps.len());
            for step in steps {
                // A legacy define step may name earlier steps it waits for.
                // The host translator decides which references are valid and
                // reports a refusal; the parser only carries the raw `after`
                // beside the canonical operation so it is not silently lost.
                let (without_after, after) = match step.as_object() {
                    Some(object) => {
                        let mut copy = object.clone();
                        let after = copy.remove("after");
                        (Value::Object(copy), after)
                    }
                    None => (step.clone(), None),
                };
                let mut canonical = match parse_command(&without_after, Mode::Step) {
                    Ok(command) => command.canonical(),
                    // Extra sibling fields (for example `{"click": {...},
                    // "id": "x"}`), several operations or a non-object step are
                    // not silently dropped and do not abort as `malformed`
                    // here: the host's legacy translator refuses the raw step
                    // with a clear `intent.refused` reason before publishing.
                    Err(_) if legacy_step_needs_host_refusal(&without_after) => {
                        out.push(step.clone());
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if let Some(after) = after
                    && let Some(canonical) = canonical.as_object_mut()
                {
                    canonical.insert("after".to_owned(), after);
                }
                out.push(canonical);
            }
            Ok(Command::Define {
                target,
                code: code.to_owned(),
                steps: out,
            })
        }
        "signal" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            if m.len() > 2 {
                return Err(ParseError::Malformed);
            }
            let to = non_empty(m, "to")?.to_owned();
            let payload = m.get("payload").cloned().unwrap_or(Value::Null);
            if encoded_len(&payload) > MAX_PAYLOAD {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Signal { to, payload })
        }
        "call" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            if m.len() > 2 {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Call {
                to: non_empty(m, "to")?.to_owned(),
                args: m.get("args").cloned().unwrap_or(Value::Null),
            })
        }
        "edit" => {
            no_after(after)?;
            no_resources(resources)?;
            let ops = params.as_array().ok_or(ParseError::Malformed)?;
            if ops.is_empty() {
                return Err(ParseError::Malformed);
            }
            let count = |v: &Value| as_u64(v).filter(|n| *n >= 1).ok_or(ParseError::Malformed);
            let mut out = Vec::with_capacity(ops.len());
            for item in ops {
                let m = object(item)?;
                let mut entries = m.iter();
                let (Some((key, value)), None) = (entries.next(), entries.next()) else {
                    return Err(ParseError::Malformed);
                };
                out.push(match key.as_str() {
                    "Keep" => EditOp::Keep(count(value)?),
                    "Delete" => EditOp::Delete(count(value)?),
                    "Edit" => {
                        let pair = value
                            .as_array()
                            .filter(|p| p.len() == 2)
                            .ok_or(ParseError::Malformed)?;
                        EditOp::Edit(
                            count(&pair[0])?,
                            pair[1].as_str().ok_or(ParseError::Malformed)?.to_owned(),
                        )
                    }
                    _ => return Err(ParseError::Malformed),
                });
            }
            Ok(Command::Edit(out))
        }
        "sql" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            if m.len() > 2 {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Sql {
                query: non_empty(m, "query")?.to_owned(),
                args: array(m, "args")?,
            })
        }
        "program" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            let scalar = |v: &Value| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            let program = match (m.get("program"), m.get("id")) {
                (Some(p), None) => scalar(p),
                (None, Some(id)) => scalar(id),
                _ => None,
            }
            .filter(|p| !p.is_empty() && p.len() <= MAX_PROGRAM)
            .ok_or(ParseError::Malformed)?;
            let function = match m.get("function") {
                Some(_) => Some(non_empty(m, "function")?.to_owned()),
                None => None,
            };
            if m.keys().any(|k| !["program", "id", "function", "args"].contains(&k.as_str())) {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Program {
                program,
                function,
                args: array(m, "args")?,
            })
        }
        "text" => {
            no_after(after)?;
            no_resources(resources)?;
            Ok(Command::Text(
                params.as_str().ok_or(ParseError::Malformed)?.to_owned(),
            ))
        }
        "wait" => {
            no_after(after)?;
            no_resources(resources)?;
            let m = object(&params)?;
            let ms = as_u64(m.get("ms").ok_or(ParseError::Malformed)?)
                .filter(|n| *n >= 1 && *n <= MAX_WAIT_MS)
                .ok_or(ParseError::Malformed)?;
            if m.len() != 1 {
                return Err(ParseError::Malformed);
            }
            Ok(Command::Wait { ms })
        }
        "end" | "renew" => {
            no_after(after)?;
            no_resources(resources)?;
            if !params.is_null() && !object(&params)?.is_empty() {
                return Err(ParseError::Malformed);
            }
            Ok(if op == "end" {
                Command::End
            } else {
                Command::Renew
            })
        }
        _ => Err(ParseError::Unsupported("unknown operation")),
    }
}

/// Parse one complete command object in any accepted shape.
fn parse_command(value: &Value, mode: Mode) -> Result<Command, ParseError> {
    let obj = object(value)?;
    let after = obj.get("after").map(parse_after).transpose()?;
    let resources = obj.get("resources").map(parse_resources).transpose()?;
    if mode == Mode::Step && (after.is_some() || resources.is_some()) {
        return Err(ParseError::Unsupported(
            "after and resources are not valid in a macro step",
        ));
    }
    let mut first_op: Option<(&str, &Value)> = None;
    let mut second_op: Option<(&str, &Value)> = None;
    let mut text_value: Option<&Value> = None;
    let mut too_many_ops = false;
    let mut flat: Vec<(&str, &Value)> = Vec::new();
    for (key, value) in obj {
        let op_key = match key.as_str() {
            "after" | "resources" => continue,
            "action" => "action",
            // Both an operation of its own and the flat parameter of `fill`.
            "text" => {
                text_value = Some(value);
                "text"
            }
            other if canonical_op(other).is_some() => other,
            other => {
                flat.push((other, value));
                continue;
            }
        };
        if first_op.is_none() {
            first_op = Some((op_key, value));
        } else if second_op.is_none() {
            second_op = Some((op_key, value));
        } else {
            too_many_ops = true;
        }
    }
    let found: Option<(&str, &Value)> = if too_many_ops {
        None
    } else {
        match (first_op, second_op) {
            (Some((key, raw)), None) => Some((key, raw)),
            (Some(("fill", raw)), Some(("text", _)))
            | (Some(("text", _)), Some(("fill", raw))) => {
                // The browser's flat fill, whatever order the keys arrive in.
                if let Some(tv) = text_value {
                    flat.push(("text", tv));
                }
                Some(("fill", raw))
            }
            _ => None,
        }
    };
    let Some((key, raw)) = found else {
        return Err(ParseError::Malformed);
    };
    let (op, raw) = if key == "action" {
        // The kernel's `Command` has no field besides `after` and `action`.
        if !flat.is_empty() || resources.is_some() {
            return Err(ParseError::Malformed);
        }
        // Its `after` is a `Vec<u32>` of JSON integers.
        let integers = obj.get("after").is_none_or(|items| {
            items
                .as_array()
                .is_some_and(|a| a.iter().all(|v| v.as_u64().is_some_and(|n| n <= u32::MAX as u64)))
        });
        if !integers {
            return Err(ParseError::Malformed);
        }
        native_action(raw)?
    } else {
        (canonical_op(key).ok_or(ParseError::Malformed)?, (*raw).clone())
    };
    if mode == Mode::Step && !step_op(op) {
        return Err(ParseError::Unsupported("operation is not allowed in a macro step"));
    }
    if op == "reply" {
        no_after(after)?;
        no_resources(resources)?;
        if !flat.is_empty() {
            return Err(ParseError::Malformed);
        }
        return Ok(Command::Reply { value: raw });
    }
    let params = normalize(op, raw, &flat)?;
    parse_canonical(op, params, after, resources)
}

/// Resolve the command of one sealed tool call. `name` is the tool name when
/// the transport knows it. An empty or unknown name accepts any complete
/// command; a known operation name must agree with the command it carries,
/// and names the operation itself when the arguments are only its parameters.
/// `text` is the parameter of several operations, so for a known tool name it
/// never makes the arguments a command of its own.
pub(super) fn command_for_tool(name: &str, value: Value) -> Result<Command, ParseError> {
    // `view` is a host control intent, not a kernel action. Its arguments are
    // kept raw so that policy violations become an explicit tool receipt
    // instead of a protocol parse error that aborts the whole round.
    if name == "view" {
        return Ok(Command::View(value));
    }
    // trace is a read-only host control intent. Arguments stay raw at parse
    // time so malformed/oversized requests and ACL denials become a normal
    // bounded tool receipt, and no kernel effect is ever produced. Only the
    // named Functions tool reaches here; there is no Compact/Symbols shortcut.
    if name == "trace" {
        return Ok(Command::Trace(value));
    }
    // The `reply` tool's schema is any JSON value, so it cannot be wrapped into
    // an object first.
    if name == "reply" {
        return Ok(Command::Reply { value });
    }
    // The `edit` tool's schema carries the canonical operation array under the
    // required single `ops` object property. Unwrap only that exact shape and
    // run the same canonical validation. The legacy raw-array function
    // arguments and the explicit `{"edit":[...]}` command wrapper remain
    // unchanged; extra keys and malformed `ops` are not normalized here.
    let mut value = value;
    if name == "edit" {
        if value.is_array() {
            return parse_canonical("edit", value, None, None);
        }
        if let Value::Object(ref mut map) = value
            && map.len() == 1
            && map.contains_key("ops")
            && let Some(ops) = map.remove("ops")
        {
            return parse_canonical("edit", ops, None, None);
        }
    }
    let obj = object(&value)?;
    // The define tool also carries the versioned publication shape:
    // {"macro": {...}, "bind"?: {...}, "grant"?: [...]}. `macro` is both
    // a tool parameter here and an operation name elsewhere, so resolve it
    // by the tool that was called.
    if name == "define" && obj.contains_key("macro") && !obj.contains_key("define") && !obj.contains_key("action") {
        let command = parse_canonical("define", value, None, None)?;
        return Ok(command);
    }
    let named = canonical_op(name);
    let mut has_action = false;
    let mut has_any_op = false;
    let mut has_explicit_op = false;
    let mut only_text_op = true;
    for key in obj.keys().map(String::as_str) {
        if key == "action" {
            has_action = true;
        } else if canonical_op(key).is_some() {
            has_any_op = true;
            if key != "text" {
                only_text_op = false;
                if !(name == "program" && key == "program") {
                    has_explicit_op = true;
                }
            }
        }
    }
    // The `program` tool's own schema has a parameter named like the operation
    // (`{"program":"17"}`). That key is the parameter, not an explicit
    // command wrapper.
    let explicit = has_action
        || has_explicit_op
        || (named.is_none() && has_any_op && only_text_op);
    if explicit {
        let command = parse_command(&value, Mode::Command)?;
        if let Some(named) = named
            && named != command.op()
        {
            return Err(ParseError::ToolMismatch);
        }
        return Ok(command);
    }
    // Ring 2 selector rounds expose one tool, `run`, whose only parameter is `op`.
    if name == "run" && !has_action && !has_any_op {
        let id = match obj.len() {
            1 => obj
                .get("op")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
            _ => None,
        };
        return id
            .map(|id| Command::Macro {
                id: id.to_owned(),
                args: Vec::new(),
                selector_run: true,
            })
            .ok_or(ParseError::Malformed);
    }
    // The tools named `text` and `memory` take the text itself as `text`,
    // and nothing else.
    if name == "text" || name == "memory" {
        let text = match obj.len() {
            1 => obj.get("text").and_then(Value::as_str),
            _ => None,
        };
        return text
            .map(|text| Command::Text(text.to_owned()))
            .ok_or(ParseError::Malformed);
    }
    let Some(canon) = named else {
        return Err(if name.is_empty() {
            ParseError::Malformed
        } else {
            ParseError::Unsupported("unknown tool name")
        });
    };
    let Value::Object(mut params) = value else {
        return Err(ParseError::Malformed);
    };
    let after = params.remove("after").as_ref().map(parse_after).transpose()?;
    let resources = params
        .remove("resources")
        .as_ref()
        .map(parse_resources)
        .transpose()?;
    parse_canonical(canon, Value::Object(params), after, resources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn op_vocabulary_is_single_sourced_from_intent_ops() {
        for op in Op::ALL {
            let name = op.name();
            assert_eq!(op_kind(name), Some(*op), "Op name must resolve: {name}");
            assert_eq!(canonical_op(name), Some(name), "canonical_op must use Op::name: {name}");
            assert!(step_op(name), "every Op is a macro step operation: {name}");
        }
        for command in COMMAND_OPS {
            assert_eq!(canonical_op(command), Some(*command), "command word preserved: {command}");
        }
        for (alias, canonical) in [
            ("look", "capture"),
            ("done", "end"),
            ("memory", "text"),
            ("run", "macro"),
            ("emit", "signal"),
        ] {
            assert_eq!(canonical_op(alias), Some(canonical), "browser alias preserved: {alias}");
        }
        for step in ["signal", "program", "wait"] {
            assert!(step_op(step), "command allowed in macros: {step}");
        }
        for command_only in ["tg", "macro", "define", "call", "reply", "edit", "sql", "text", "end", "renew"] {
            assert_eq!(canonical_op(command_only), Some(command_only));
            assert!(!step_op(command_only), "command is not a macro step operation: {command_only}");
        }
        assert_eq!(canonical_op("TCG"), None);
        assert_eq!(canonical_op("not-an-op"), None);
    }
}
