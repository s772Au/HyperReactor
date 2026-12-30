//! Pure action-wire and lifecycle mapping for model intents.
//!
//! These helpers map sealed effects/actions and management lines to the wire
//! forms accepted by the kernel. They hold no Host state and perform no I/O,
//! so they can be reviewed and tested without the intent dispatcher.

use super::super::intent::{Effect, IntentKind, Op, Target as IntentTarget};
use super::super::llm::ModelRound;
use crate::{input::Button, tools::Action};
use serde_json::{Value, json};

/// The lifecycle verb a management line carries.
pub(super) fn lifecycle_verb(line: &str) -> Option<&'static str> {
    let line = line.trim();
    if line == "+" || line.ends_with('+') {
        return Some("renew");
    }
    Some(match line.split_whitespace().next()? {
        "renew" => "renew",
        "pause" => "pause",
        "resume" => "resume",
        "stop" => "stop",
        "delete" => "delete",
        "copy" => "copy",
        "new" => "new",
        "fire" => "fire",
        _ => return None,
    })
}

pub(super) fn lifecycle_allows(round: &ModelRound, verb: &str) -> bool {
    round.config.as_ref().is_none_or(|config| config.output.permits_lifecycle(verb))
}

pub(super) fn lifecycle_allows_line(round: &ModelRound, line: &str) -> bool {
    let Some(config) = round.config.as_deref() else {
        return true;
    };
    if config.output.lifecycle.is_empty() {
        return true;
    }
    // `sleep` is a new-self child plus stop fire, so a declared lifecycle
    // allowlist must permit both constituent actions (or the explicit sleep
    // verb if a future config accepts it). It may never bypass NEW/COMMIT/
    // STOP grants; this is only the output allowlist.
    if line.trim().split_whitespace().next() == Some("sleep") {
        let has = |verb: &str| config.output.permits_lifecycle(verb);
        return has("sleep") || (has("new") && has("stop"));
    }
    lifecycle_verb(line).is_some_and(|verb| config.output.permits_lifecycle(verb))
}

/// A shared Functions name does not authorize all of its target forms.
/// Check the same entry that action_wire will send to the kernel.
pub(super) fn allowed_action(list: &[String], effect: &Effect) -> bool {
    use crate::entries::Builtin;
    if list.is_empty() {
        return true;
    }
    match (effect.op, &effect.target) {
        (Op::Fill, IntentTarget::Point { .. }) => Builtin::FillAt.allowed_output(list),
        (Op::Fill, _) => Builtin::Type.allowed_output(list),
        (Op::Scroll, IntentTarget::Point { .. }) => Builtin::ScrollAt.allowed_output(list),
        (Op::Scroll, _) => Builtin::Scroll.allowed_output(list),
        (Op::DblClick, _) => Builtin::DblClick.allowed_output(list),
        (op, _) => list.iter().any(|name| name == op.name()),
    }
}

/// The kernel command of one effect. `Action` only deserializes, so this is
/// the wire form the kernel itself parses.
pub(super) fn action_wire(effect: &Effect) -> Result<Value, String> {
    let text = || {
        effect
            .text
            .clone()
            .ok_or_else(|| format!("{} needs text", effect.op.name()))
    };
    let point = |x: i32, y: i32| json!({"x": x, "y": y});
    Ok(match (effect.op, &effect.target) {
        (Op::Click, IntentTarget::Point { x, y }) => json!({"click": point(*x, *y)}),
        (Op::Click, IntentTarget::Object { id }) => json!({"click_object": {"object": id}}),
        (Op::DblClick, IntentTarget::Point { x, y }) => json!({"dbl_click": point(*x, *y)}),
        (Op::DblClick, IntentTarget::Object { id }) => {
            json!({"dbl_click_object": {"object": id}})
        }
        (Op::Fill, IntentTarget::None) => json!({"type": {"text": text()?}}),
        (Op::Fill, IntentTarget::Point { x, y }) => {
            json!({"fill_at": {"x": x, "y": y, "text": text()?}})
        }
        (Op::Fill, IntentTarget::Object { id }) => {
            json!({"fill_object": {"object": id, "text": text()?}})
        }
        (Op::Press, _) => json!({"press": {"code": key_code(&text()?)?}}),
        (Op::KeyDown | Op::HoldKey, _) => json!({"hold_key": {"code": key_code(&text()?)?}}),
        (Op::KeyUp, _) => json!({"key_up": {"code": key_code(&text()?)?}}),
        (Op::HoldButton, _) => json!({"hold_button": {"button": text()?}}),
        (Op::Move, IntentTarget::Point { x, y }) => {
            json!({"move": {"x": x, "y": y, "restore": effect.restore}})
        }
        (Op::Scroll, IntentTarget::Object { id }) => {
            let (dx, dy) = scroll_of(&text()?)?;
            json!({"scroll_object": {"object": id, "dx": dx, "dy": dy}})
        }
        (Op::Scroll, IntentTarget::Point { x, y }) => {
            let (dx, dy) = scroll_of(&text()?)?;
            json!({"scroll_at": {"x": x, "y": y, "dx": dx, "dy": dy}})
        }
        (Op::Scroll, _) => {
            let (dx, dy) = scroll_of(&text()?)?;
            json!({"scroll": {"dx": dx, "dy": dy}})
        }
        (Op::Hover, IntentTarget::Point { x, y }) => json!({"hover": point(*x, *y)}),
        (Op::Hover, IntentTarget::Object { id }) => json!({"hover_object": {"object": id}}),
        (Op::Focus, _) => json!({
            "focus": {"window": effect.window.unwrap_or_default(), "restore": effect.restore}
        }),
        (Op::VirtualClick, IntentTarget::Point { x, y }) => json!({
            "virtual_click": {"window": effect.window.unwrap_or_default(), "x": x, "y": y}
        }),
        (Op::Speak, _) => json!({"speak": {"text": text()?}}),
        (Op::Display, _) => json!({"display": {"text": text()?}}),
        (Op::Announce, _) => json!({"announce": {"text": text()?}}),
        (Op::Capture, _) => json!("capture"),
        (Op::Drag, IntentTarget::Drag { from_x, from_y, to_x, to_y }) => {
            json!({"drag": {"from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y}})
        }
        (Op::Drag, IntentTarget::DragObject { id, to_x, to_y }) => {
            json!({"drag_object": {"object": id, "to_x": to_x, "to_y": to_y}})
        }
        // A legacy one-target call must never guess the missing endpoint.
        (Op::Drag, _) => {
            return Err("drag needs a source and a destination; this command carries one".to_owned());
        }
        (Op::Any | Op::Track, _) => {
            return Err("this selector effect is delivered to the tool Trigger".to_owned());
        }
        (op, target) => {
            return Err(format!(
                "{} cannot act on {target:?}",
                op.name()
            ));
        }
    })
}

/// The Compact syntax of a sealed effect.
pub(super) fn compact_text(effect: &Effect) -> Result<String, String> {
    match (effect.op, &effect.target) {
        (Op::Click, IntentTarget::Point { x, y }) => Ok(format!("C {x} {y};")),
        (Op::Speak, _) => effect
            .text
            .clone()
            .map(|text| format!("S {text};"))
            .ok_or_else(|| "speak needs text".to_owned()),
        (op, _) => Err(format!(
            "the compact protocol carries click, speak and listed macros, not {}",
            op.name()
        )),
    }
}

/// The symbol bound to a sealed effect.
pub(super) fn symbol_code(round: &ModelRound, effect: &Effect) -> Result<char, String> {
    let wanted = IntentKind::Effect(effect.clone());
    round
        .symbols
        .iter()
        .find(|(_, kind)| *kind == wanted)
        .map(|(code, _)| *code)
        .ok_or_else(|| "no symbol is bound to this effect".to_owned())
}

pub(super) fn scroll_of(text: &str) -> Result<(i32, i32), String> {
    let (dx, dy) = text
        .split_once(',')
        .ok_or_else(|| "scroll text is \"dx,dy\"".to_owned())?;
    let parse = |part: &str| {
        part.trim()
            .parse::<i32>()
            .map_err(|_| "scroll text is \"dx,dy\"".to_owned())
    };
    Ok((parse(dx)?, parse(dy)?))
}

/// The kernel key code of a key name, through the table the bridge uses.
pub(super) fn key_code(name: &str) -> Result<u8, String> {
    let wanted = name.trim();
    (0u8..=255)
        .find(|code| {
            let known = crate::host::device_bridge::key_name(*code);
            !known.starts_with("code:") && known.eq_ignore_ascii_case(wanted)
        })
        .ok_or_else(|| format!("unknown key name {wanted}"))
}

pub(super) fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
        Button::X1 => "x1",
        Button::X2 => "x2",
    }
}

/// The effect a bound symbol stands for, as the parser needs it.
pub fn effect_of_action(action: &Action) -> Option<Effect> {
    let effect = |op, target, text| Some(Effect::new(op, target, text, None));
    match action {
        Action::Click { x, y } => effect(Op::Click, IntentTarget::Point { x: *x, y: *y }, None),
        Action::ClickObject { object } => {
            effect(Op::Click, IntentTarget::Object { id: *object }, None)
        }
        Action::DblClick { x, y } => {
            effect(Op::DblClick, IntentTarget::Point { x: *x, y: *y }, None)
        }
        Action::DblClickObject { object } => {
            effect(Op::DblClick, IntentTarget::Object { id: *object }, None)
        }
        Action::Type { text } => effect(Op::Fill, IntentTarget::None, Some(text.clone())),
        Action::FillAt { x, y, text } => effect(
            Op::Fill,
            IntentTarget::Point { x: *x, y: *y },
            Some(text.clone()),
        ),
        Action::FillObject { object, text } => effect(
            Op::Fill,
            IntentTarget::Object { id: *object },
            Some(text.clone()),
        ),
        Action::Press { code } => effect(
            Op::Press,
            IntentTarget::None,
            Some(crate::host::device_bridge::key_name(*code)),
        ),
        Action::KeyUp { code } => effect(
            Op::KeyUp,
            IntentTarget::None,
            Some(crate::host::device_bridge::key_name(*code)),
        ),
        Action::HoldKey { code } => effect(
            Op::HoldKey,
            IntentTarget::None,
            Some(crate::host::device_bridge::key_name(*code)),
        ),
        Action::HoldButton { button } => effect(
            Op::HoldButton,
            IntentTarget::None,
            Some(button_name(*button).to_owned()),
        ),
        Action::Move { x, y, restore } => {
            let mut effect = Effect::new(
                Op::Move,
                IntentTarget::Point { x: *x, y: *y },
                None,
                None,
            );
            effect.restore = *restore;
            Some(effect)
        }
        Action::Scroll { dx, dy } => effect(
            Op::Scroll,
            IntentTarget::None,
            Some(format!("{dx},{dy}")),
        ),
        Action::ScrollObject { object, dx, dy } => effect(
            Op::Scroll,
            IntentTarget::Object { id: *object },
            Some(format!("{dx},{dy}")),
        ),
        Action::ScrollAt { x, y, dx, dy } => effect(
            Op::Scroll,
            IntentTarget::Point { x: *x, y: *y },
            Some(format!("{dx},{dy}")),
        ),
        Action::Hover { x, y } => effect(Op::Hover, IntentTarget::Point { x: *x, y: *y }, None),
        Action::HoverObject { object } => {
            effect(Op::Hover, IntentTarget::Object { id: *object }, None)
        }
        Action::Focus { window, restore } => {
            let mut effect = Effect::new(Op::Focus, IntentTarget::None, None, None);
            effect.window = Some(*window);
            effect.restore = *restore;
            Some(effect)
        }
        Action::VirtualClick { window, x, y } => {
            let mut effect = Effect::new(
                Op::VirtualClick,
                IntentTarget::Point { x: *x, y: *y },
                None,
                None,
            );
            effect.window = Some(*window);
            Some(effect)
        }
        Action::Speak { text } => effect(Op::Speak, IntentTarget::None, Some(text.clone())),
        Action::Display { text } => effect(Op::Display, IntentTarget::None, Some(text.clone())),
        Action::Announce { text } => effect(Op::Announce, IntentTarget::None, Some(text.clone())),
        Action::Capture => effect(Op::Capture, IntentTarget::None, None),
        Action::Drag { from_x, from_y, to_x, to_y } => effect(
            Op::Drag,
            IntentTarget::Drag { from_x: *from_x, from_y: *from_y, to_x: *to_x, to_y: *to_y },
            None,
        ),
        Action::DragObject { object, to_x, to_y } if *object > 0 => effect(
            Op::Drag,
            IntentTarget::DragObject { id: *object, to_x: *to_x, to_y: *to_y },
            None,
        ),
        Action::ButtonUp { .. } | Action::DragObject { .. } => None,
    }
}
