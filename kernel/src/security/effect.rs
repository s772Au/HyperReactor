//! One effect about to be submitted, with the evidence that came with it.
//!
//! The request carries the scene generation it was planned against, the
//! element metadata the adapter reported for the target, and the hit test the
//! adapter ran at commit time. The engine judges only what is written here.
use super::{
    policy::Rule,
    redact::{PASSWORD, Redaction, redact_field, redact_url_with, redact_with},
};
use crate::Rights;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectOp {
    Click,
    DblClick,
    Fill,
    Press,
    KeyDown,
    KeyUp,
    Move,
    Drag,
    Scroll,
    Hover,
    Speak,
    Display,
    Announce,
    Capture,
    Navigate,
}

impl EffectOp {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DblClick => "dblclick",
            Self::Fill => "fill",
            Self::Press => "press",
            Self::KeyDown => "key_down",
            Self::KeyUp => "key_up",
            Self::Move => "move",
            Self::Drag => "drag",
            Self::Scroll => "scroll",
            Self::Hover => "hover",
            Self::Speak => "speak",
            Self::Display => "display",
            Self::Announce => "announce",
            Self::Capture => "capture",
            Self::Navigate => "navigate",
        }
    }

    /// Ops whose physical effect lands on the element under the pointer.
    pub const fn is_element_bound(self) -> bool {
        matches!(self, Self::Click | Self::DblClick | Self::Fill | Self::Drag)
    }

    pub const fn is_pointer(self) -> bool {
        matches!(
            self,
            Self::Click
                | Self::DblClick
                | Self::Fill
                | Self::Move
                | Self::Drag
                | Self::Scroll
                | Self::Hover
        )
    }

    pub const fn is_key(self) -> bool {
        matches!(self, Self::Press | Self::KeyDown | Self::KeyUp)
    }

    /// True when the effect can change page state or send data to the page:
    /// it activates, types, drags or navigates. Moving the pointer, hovering,
    /// scrolling, speaking, displaying and capturing do not.
    pub const fn is_state_changing(self) -> bool {
        matches!(
            self,
            Self::Click
                | Self::DblClick
                | Self::Fill
                | Self::Press
                | Self::KeyDown
                | Self::KeyUp
                | Self::Drag
                | Self::Navigate
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElementKind {
    Button,
    Link,
    TextInput,
    PasswordInput,
    TextArea,
    Checkbox,
    Radio,
    Select,
    FileInput,
    /// Browser chrome, not page content. Reaching it needs a window-level capability.
    AddressBar,
    Image,
    Canvas,
    Video,
    #[default]
    Other,
}

impl ElementKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::Link => "link",
            Self::TextInput => "text_input",
            Self::PasswordInput => "password_input",
            Self::TextArea => "text_area",
            Self::Checkbox => "checkbox",
            Self::Radio => "radio",
            Self::Select => "select",
            Self::FileInput => "file_input",
            Self::AddressBar => "address_bar",
            Self::Image => "image",
            Self::Canvas => "canvas",
            Self::Video => "video",
            Self::Other => "other",
        }
    }
}

/// What the adapter knows about the element an effect names.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Element {
    pub object_id: u64,
    pub kind: ElementKind,
    /// Accessible name or visible text.
    pub label: Option<String>,
    /// `name` attribute or identifier.
    pub name: Option<String>,
    pub role: Option<String>,
    pub href: Option<String>,
    /// The element asks the browser to download instead of navigate.
    pub download: bool,
    pub in_form: bool,
    pub form_action: Option<String>,
    /// Current value, as reported. Never keep the value of a password field.
    pub value: Option<String>,
}

impl Element {
    pub fn is_password(&self) -> bool {
        self.kind == ElementKind::PasswordInput
    }

    /// Lowercased text the dangerous-element keywords are searched in.
    pub fn searchable(&self) -> String {
        let extra = if self.kind == ElementKind::Button {
            self.value.as_deref().map_or(0, str::len)
        } else {
            0
        };
        let cap = self.label.as_deref().map_or(0, |s| s.len() + 5)
            + self.name.as_deref().map_or(0, |s| s.len() + 5)
            + self.role.as_deref().map_or(0, |s| s.len() + 5)
            + extra;
        let mut text = String::with_capacity(cap);
        for part in [self.label.as_deref(), self.name.as_deref(), self.role.as_deref()]
            .into_iter()
            .flatten()
        {
            push_camel_lower(&mut text, part);
            text.push(' ');
        }
        // For buttons the value is the caption; for inputs it is user content.
        if self.kind == ElementKind::Button
            && let Some(value) = &self.value
        {
            for c in value.chars() {
                for lc in c.to_lowercase() {
                    text.push(lc);
                }
            }
        }
        text
    }

    /// A copy that is safe to log, archive or send to a model.
    pub fn redacted(&self) -> Self {
        self.redacted_with(&Redaction::default())
    }

    /// A copy redacted under the given classes.
    pub fn redacted_with(&self, classes: &Redaction) -> Self {
        let value = if self.is_password() && self.value.is_some() {
            Some(PASSWORD.to_owned())
        } else {
            self.value
                .as_deref()
                .map(|value| redact_with(value, classes).into_owned())
        };
        Self {
            object_id: self.object_id,
            kind: self.kind,
            label: self
                .label
                .as_deref()
                .map(|label| redact_with(label, classes).into_owned()),
            name: self
                .name
                .as_deref()
                .map(|name| redact_with(name, classes).into_owned()),
            role: self
                .role
                .as_deref()
                .map(|role| redact_with(role, classes).into_owned()),
            // A URL can carry credentials in its userinfo, query and path.
            href: self
                .href
                .as_deref()
                .map(|href| redact_url_with(href, classes).into_owned()),
            download: self.download,
            in_form: self.in_form,
            form_action: self
                .form_action
                .as_deref()
                .map(|action| redact_url_with(action, classes).into_owned()),
            value,
        }
    }
}

/// The adapter's hit test at the commit point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HitTest {
    /// The candidate the point resolves to: the nearest identified ancestor
    /// or self of the element under the point. When set it must equal the
    /// target's object id. A different id means the point landed on another
    /// element, whatever the `hit` flag says.
    pub top_object_id: Option<u64>,
    /// The top element is the target or inside it.
    pub hit: bool,
    /// The top element is an overlay that is not part of the target.
    pub overlay: bool,
    pub visible: bool,
    pub connected: bool,
    pub in_viewport: bool,
    /// The target moved since it was observed.
    pub moved: bool,
}

impl HitTest {
    /// A hit test that reports success for `object_id`. This is a fixture for
    /// tests and examples. A real hit test is measured by the adapter at the
    /// commit point; building one here proves nothing.
    pub fn verified(object_id: u64) -> Self {
        Self {
            top_object_id: Some(object_id),
            hit: true,
            overlay: false,
            visible: true,
            connected: true,
            in_viewport: true,
            moved: false,
        }
    }

    pub fn passes(&self) -> bool {
        self.hit
            && !self.overlay
            && self.visible
            && self.connected
            && self.in_viewport
            && !self.moved
    }

    /// The flags, plus the identity cross-check: a named top element that is
    /// not the target fails.
    pub fn passes_for(&self, target: Option<u64>) -> bool {
        self.passes() && self.top_object_id.is_none_or(|top| Some(top) == target)
    }
}

/// A key press parsed from its text form.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    /// Key name or typed text, without modifiers.
    pub key: String,
    /// True when the text is typed characters rather than a named key.
    pub typed: bool,
}

const NAMED_KEYS: &[&str] = &[
    "enter",
    "numpadenter",
    "tab",
    "escape",
    "esc",
    "backspace",
    "delete",
    "del",
    "insert",
    "home",
    "end",
    "pageup",
    "pagedown",
    "arrowup",
    "arrowdown",
    "arrowleft",
    "arrowright",
    "up",
    "down",
    "left",
    "right",
    "space",
    "shift",
    "control",
    "ctrl",
    "alt",
    "meta",
    "capslock",
    "contextmenu",
    "printscreen",
    "scrolllock",
    "pause",
];

fn is_named_key(key: &str) -> bool {
    if NAMED_KEYS.iter().any(|named| key.eq_ignore_ascii_case(named))
        || key
            .as_bytes()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"numpad"))
    {
        return true;
    }
    key.strip_prefix(['f', 'F']).is_some_and(|digits| {
        !digits.is_empty() && digits.len() <= 2 && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

struct KeyParts<'a> {
    ctrl: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    key: &'a str,
    typed: bool,
}

fn parse_key_parts(text: &str) -> KeyParts<'_> {
    if text.is_empty() {
        return KeyParts {
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
            key: "",
            typed: false,
        };
    }
    if let Some((mods, key)) = text.rsplit_once('+') {
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut meta = false;
        let mut combo = true;
        for modifier in mods.split('+') {
            let trimmed = modifier.trim();
            if trimmed.eq_ignore_ascii_case("ctrl") || trimmed.eq_ignore_ascii_case("control") {
                ctrl = true;
            } else if trimmed.eq_ignore_ascii_case("alt") || trimmed.eq_ignore_ascii_case("option")
            {
                alt = true;
            } else if trimmed.eq_ignore_ascii_case("shift") {
                shift = true;
            } else if trimmed.eq_ignore_ascii_case("meta")
                || trimmed.eq_ignore_ascii_case("cmd")
                || trimmed.eq_ignore_ascii_case("command")
                || trimmed.eq_ignore_ascii_case("win")
                || trimmed.eq_ignore_ascii_case("super")
            {
                meta = true;
            } else {
                // `+` and `C++` are typed text, not a combination.
                combo = false;
                break;
            }
        }
        if combo {
            return KeyParts {
                ctrl,
                alt,
                shift,
                meta,
                key,
                typed: false,
            };
        }
    }
    KeyParts {
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
        key: text,
        typed: !is_named_key(text),
    }
}

/// Parse `Ctrl+Shift+Delete`, `Enter` or typed text into a key spec.
pub fn parse_key(text: &str) -> KeySpec {
    let parts = parse_key_parts(text);
    KeySpec {
        ctrl: parts.ctrl,
        alt: parts.alt,
        shift: parts.shift,
        meta: parts.meta,
        key: parts.key.to_owned(),
        typed: parts.typed,
    }
}

/// One effect, as the scheduler is about to hand it to the device adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectRequest {
    pub op: EffectOp,
    /// Pointer position, for pointer ops. For a drag this is where it ends.
    #[serde(default)]
    pub at: Option<Point>,
    /// Where a drag starts, in viewport CSS pixels. Only drag-like effects
    /// carry it. It takes no part in any rule; it is part of what an
    /// approval is bound to.
    #[serde(default)]
    pub from: Option<(i32, i32)>,
    #[serde(default)]
    pub object_id: Option<u64>,
    /// Text to fill, key to press, or text to speak or display.
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub button: Option<Button>,
    #[serde(default)]
    pub hold_ms: Option<u32>,
    #[serde(default)]
    pub count: Option<u32>,
    /// Target URL of a `navigate` effect.
    #[serde(default)]
    pub destination: Option<String>,
    /// Scene generation the effect was planned against.
    pub epoch: u64,
    pub revision: u64,
    /// Scene URL the effect was planned against.
    #[serde(default)]
    pub scene_url: Option<String>,
    /// Metadata of the element the effect names, as reported at commit time.
    #[serde(default)]
    pub target: Option<Element>,
    /// Where a drag ends, when the adapter knows.
    #[serde(default)]
    pub drop_target: Option<Element>,
    /// Hit test at the commit point, for element-bound pointer ops.
    #[serde(default)]
    pub hit: Option<HitTest>,
}

impl EffectRequest {
    pub fn new(op: EffectOp, epoch: u64, revision: u64) -> Self {
        Self {
            op,
            at: None,
            from: None,
            object_id: None,
            text: None,
            button: None,
            hold_ms: None,
            count: None,
            destination: None,
            epoch,
            revision,
            scene_url: None,
            target: None,
            drop_target: None,
            hit: None,
        }
    }

    /// The key a key op presses, if this is a key op with text.
    pub fn key(&self) -> Option<KeySpec> {
        self.op
            .is_key()
            .then_some(self.text.as_deref())
            .flatten()
            .map(parse_key)
    }

    fn key_parts(&self) -> Option<KeyParts<'_>> {
        self.op
            .is_key()
            .then_some(self.text.as_deref())
            .flatten()
            .map(parse_key_parts)
    }

    /// True when the effect sends characters to the page: a fill, or typed
    /// text through a key op.
    pub fn writes_text(&self) -> bool {
        match self.op {
            EffectOp::Fill => self.text.is_some(),
            op if op.is_key() => self.key_parts().is_some_and(|k| k.typed),
            _ => false,
        }
    }

    /// True when the effect triggers the default action of its target.
    pub fn is_activation(&self) -> bool {
        match self.op {
            EffectOp::Click | EffectOp::DblClick => true,
            op if op.is_key() => self.key_parts().is_some_and(|k| {
                k.key.eq_ignore_ascii_case("enter")
                    || k.key.eq_ignore_ascii_case("numpadenter")
                    || k.key.eq_ignore_ascii_case("space")
                    || k.key == " "
            }),
            _ => false,
        }
    }

    /// Text the effect sends to the device, where a secret would matter.
    pub fn payload(&self) -> Option<&str> {
        match self.op {
            EffectOp::Navigate => self.destination.as_deref().or(self.text.as_deref()),
            EffectOp::Fill => self.text.as_deref(),
            op if op.is_key() && self.key_parts().is_some_and(|k| k.typed) => self.text.as_deref(),
            _ => None,
        }
    }

    /// Capability bits the effect needs. The address bar is browser chrome,
    /// so reaching it takes the window-level capability on top of the pointer.
    pub fn required_rights(&self) -> Rights {
        let base = match self.op {
            EffectOp::Click
            | EffectOp::DblClick
            | EffectOp::Fill
            | EffectOp::Press
            | EffectOp::KeyDown
            | EffectOp::KeyUp
            | EffectOp::Move
            | EffectOp::Drag
            | EffectOp::Scroll
            | EffectOp::Hover => Rights::HID,
            EffectOp::Speak => Rights::TTS,
            EffectOp::Display => Rights::HUD,
            EffectOp::Announce => Rights::TTS | Rights::HUD,
            EffectOp::Capture => Rights::VIEW,
            EffectOp::Navigate => Rights::VIRTUAL,
        };
        if self
            .target
            .as_ref()
            .is_some_and(|t| t.kind == ElementKind::AddressBar)
        {
            base | Rights::VIRTUAL
        } else {
            base
        }
    }

    /// A copy that is safe to log, archive or send to a model. Text aimed at a
    /// password field is replaced as a whole.
    pub fn redacted(&self) -> Self {
        self.redacted_with(&Redaction::default())
    }

    /// A copy redacted under the given classes.
    pub fn redacted_with(&self, classes: &Redaction) -> Self {
        let password = self.target.as_ref().is_some_and(Element::is_password);
        Self {
            op: self.op,
            at: self.at,
            from: self.from,
            object_id: self.object_id,
            text: self.text.as_deref().map(|text| {
                if password {
                    redact_field(ElementKind::PasswordInput, text).into_owned()
                } else {
                    redact_with(text, classes).into_owned()
                }
            }),
            button: self.button,
            hold_ms: self.hold_ms,
            count: self.count,
            destination: self
                .destination
                .as_deref()
                .map(|destination| redact_url_with(destination, classes).into_owned()),
            epoch: self.epoch,
            revision: self.revision,
            // The planned scene URL can carry userinfo, query credentials or
            // path tokens like the scene URL it came from; clean it too.
            scene_url: self
                .scene_url
                .as_deref()
                .map(|url| redact_url_with(url, classes).into_owned()),
            target: self.target.as_ref().map(|t| t.redacted_with(classes)),
            drop_target: self.drop_target.as_ref().map(|t| t.redacted_with(classes)),
            hit: self.hit,
        }
    }

    /// Binding for a human approval of this exact effect under `rule`.
    pub fn confirmation_for(&self, rule: Rule) -> super::context::Confirmation {
        super::context::Confirmation {
            rule,
            epoch: self.epoch,
            revision: self.revision,
            op: self.op,
            object_id: self.object_id,
            scene_url: self.scene_url.clone(),
            digest: self.digest(),
        }
    }

    /// Non-cryptographic digest of everything that makes this effect what it
    /// is. It binds an approval to a request; it is not a secret.
    pub fn digest(&self) -> u64 {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut hash = OFFSET;
        let mut feed = |bytes: &[u8]| {
            for byte in bytes {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(PRIME);
            }
            hash ^= 0xff;
            hash = hash.wrapping_mul(PRIME);
        };
        feed(self.op.name().as_bytes());
        if let Some(at) = self.at {
            feed(&at.x.to_le_bytes());
            feed(&at.y.to_le_bytes());
        }
        // An absent origin contributes nothing, so the digest of every effect
        // that has no origin is the one it had before `from` existed.
        if let Some((x, y)) = self.from {
            feed(&x.to_le_bytes());
            feed(&y.to_le_bytes());
        }
        feed(&self.object_id.unwrap_or(u64::MAX).to_le_bytes());
        feed(match self.button {
            None | Some(Button::Left) => b"left",
            Some(Button::Right) => b"right",
            Some(Button::Middle) => b"middle",
        });
        feed(&self.hold_ms.unwrap_or_default().to_le_bytes());
        feed(&self.count.unwrap_or_default().to_le_bytes());
        feed(self.text.as_deref().unwrap_or_default().as_bytes());
        feed(self.destination.as_deref().unwrap_or_default().as_bytes());
        for element in [self.target.as_ref(), self.drop_target.as_ref()]
            .into_iter()
            .flatten()
        {
            feed(element.kind.name().as_bytes());
            feed(element.label.as_deref().unwrap_or_default().as_bytes());
            feed(element.name.as_deref().unwrap_or_default().as_bytes());
            feed(element.role.as_deref().unwrap_or_default().as_bytes());
            feed(element.href.as_deref().unwrap_or_default().as_bytes());
            feed(element.form_action.as_deref().unwrap_or_default().as_bytes());
            feed(&[u8::from(element.download), u8::from(element.in_form)]);
        }
        hash
    }
}

/// `btnDeleteAccount` becomes `btn delete account` directly in `out`, so that
/// a keyword inside an identifier is still found on its boundary without extra
/// intermediate allocations.
fn push_camel_lower(out: &mut String, text: &str) {
    let mut previous: Option<char> = None;
    for c in text.chars() {
        if c.is_uppercase() && previous.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit()) {
            out.push(' ');
        }
        for lc in c.to_lowercase() {
            out.push(lc);
        }
        previous = Some(c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keys() {
        let k = parse_key("Ctrl+Shift+Delete");
        assert!(k.ctrl && k.shift && !k.typed);
        assert_eq!(k.key, "Delete");
        assert!(!parse_key("Enter").typed);
        assert!(parse_key("a").typed);
        assert!(parse_key("hello").typed);
        assert!(!parse_key("F5").typed);
        assert!(parse_key("+").typed);
        assert!(parse_key("C++").typed);
        assert_eq!(parse_key("C++").key, "C++");
    }
}
