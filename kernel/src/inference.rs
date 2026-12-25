use crate::{Handle, Kernel, Rights, Turn, timing::Timing};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    #[default]
    None,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Functions,
    Compact,
    Symbols,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub effort: Effort,
    pub protocol: Protocol,
    pub target_ms: Option<NonZeroU32>,
}
impl Profile {
    /// Advisory only. The host selects statistics for this exact route and profile.
    pub fn p95_overrun_us(self, timing: Timing) -> Option<u64> {
        let target = u64::from(self.target_ms?.get()) * 1000;
        Some(timing.ttfa?.p95_us.saturating_sub(target))
    }

    /// The caller supplies the full immutable history followed by this turn's input.
    pub fn request(self, input: Value, tools: Vec<Value>) -> Value {
        self.request_with_renewal(input, tools, true)
    }

    pub(crate) fn request_with_renewal(self, mut input: Value, tools: Vec<Value>, hint: bool) -> Value {
        // History carries host-only pinned-image identity for archive/compaction.
        // The provider copy is owned; strip it here without touching cache points.
        crate::prompt::strip_host_only_image_fields(&mut input);
        let mut body = json!({"model":"deepseek-flash","stream":true,"reasoning":{"effort":self.effort}});
        // json! serializes interpolated Values again, including all history and frames.
        body["input"] = input;
        if self.protocol == Protocol::Functions || !tools.is_empty() {
            body["tools"] = Value::Array(tools);
            if self.protocol != Protocol::Functions {
                body["tool_choice"] = json!("none");
            }
        }
        match self.protocol {
            Protocol::Functions => (),
            Protocol::Compact => {
                // Describe only the parser's raw wire grammar. Do not put English
                // command labels (Click/Speak/Run/Renew) next to the examples: a
                // real model copied "Speak S ACK;" from the old wording, while the
                // Compact parser accepts only the single-letter forms below.
                let renew = if hint { " R;" } else { "" };
                body["instructions"] = Value::String(format!(
                    "Actions first. Commands only. No labels or commentary. Each command ends with ;. Raw grammar: C x y; S text; A id;{renew}"
                ));
            }
            Protocol::Symbols => {
                let renew = if hint { " Append + to renew." } else { "" };
                body["instructions"] = Value::String([
                    "Output only listed single-character actions, concatenated. Each occurrence executes once. No spaces or commentary.",
                    renew,
                ].concat());
            }
        }
        body
    }
}

impl Kernel {
    /// Trusted host supplies the current ACL check. Edits affect future dispatches only.
    pub fn configure_inference(
        &mut self,
        caller: Option<&Turn>,
        target: Handle,
        profile: Profile,
        allow: impl FnOnce(Option<Handle>, Handle, Profile) -> bool,
    ) -> bool {
        let source = caller.map(Turn::source);
        if caller.is_some_and(|t| !self.may_manage(t, target))
            || self
                .lookup(target)
                .and_then(|s| s.recipe.as_ref())
                .is_some_and(|r| r.protocol() != profile.protocol)
            || self.target(target) != Some(crate::triggers::Target::Llm)
            || source.is_some_and(|h| !self.permits(h, Rights::INFERENCE))
            || !allow(source, target, profile)
        {
            return false;
        }
        self.slots[target.slot].inference = profile;
        true
    }
}

#[cfg(test)]
mod compact_instruction_tests {
    use super::*;
    use crate::host::{
        intent::{Effect, IntentKind, Op, Target},
        parser::{Event, ParseError, Parser},
    };

    fn compact_instructions(hint: bool) -> String {
        let profile = Profile { effort: Effort::Low, protocol: Protocol::Compact, target_ms: None };
        let body = profile.request_with_renewal(json!([]), Vec::new(), hint);
        assert_eq!(body["protocol"], Value::Null, "instructions must not add unrelated body fields");
        assert_eq!(body["reasoning"]["effort"], json!("low"));
        assert_eq!(body["stream"], json!(true));
        body["instructions"].as_str().expect("Compact carries instructions").to_owned()
    }

    fn fx(op: Op, target: Target, text: Option<&str>, count: Option<u32>) -> IntentKind {
        IntentKind::Effect(Effect::new(op, target, text.map(str::to_owned), count))
    }

    fn only_intent(raw: &str) -> Result<IntentKind, ParseError> {
        let mut parser = Parser::new(Protocol::Compact);
        let step = parser.feed(1, &Event::TextDelta(raw.to_owned()));
        if let Some(error) = step.error() {
            return Err(error.clone());
        }
        assert_eq!(step.intents().len(), 1, "{raw} seals exactly one intent");
        let kind = step.intents()[0].kind.clone();
        assert!(parser.feed(2, &Event::Completed { usage: None }).is_ok(), "{raw}");
        assert_eq!(parser.finish(), Ok(()), "{raw}");
        Ok(kind)
    }

    #[test]
    fn compact_instructions_are_unambiguous_raw_grammar_and_include_renew_only_with_hint() {
        let with_hint = compact_instructions(true);
        let without_hint = compact_instructions(false);
        assert_eq!(
            with_hint,
            "Actions first. Commands only. No labels or commentary. Each command ends with ;. Raw grammar: C x y; S text; A id; R;"
        );
        assert_eq!(
            without_hint,
            "Actions first. Commands only. No labels or commentary. Each command ends with ;. Raw grammar: C x y; S text; A id;"
        );
        // The former wording named each operation in English before its code. A
        // real model copied "Speak " into its output and Host rejected it as a
        // malformed Compact command; those labels must not return.
        for forbidden in ["Click", "Speak", "Run listed macro", "Renew R", "No commentary"] {
            assert!(!with_hint.contains(forbidden), "label {forbidden:?} leaked into hint=true: {with_hint}");
            assert!(!without_hint.contains(forbidden), "label {forbidden:?} leaked into hint=false: {without_hint}");
        }
        assert!(with_hint.ends_with(" A id; R;"));
        assert!(without_hint.ends_with(" A id;"));
        assert_eq!(with_hint.strip_suffix(" R;"), Some(without_hint.as_str()));
        assert!(!without_hint.split_ascii_whitespace().any(|token| token == "R;"), "R grammar requires renewal hint");
    }

    #[test]
    fn raw_compact_grammar_examples_are_accepted_unchanged_but_english_labelled_commands_still_malformed() {
        // These are the exact four raw shapes shown by the new instructions.
        let raw_cases = [
            ("C 3 4;", fx(Op::Click, Target::Point { x: 3, y: 4 }, None, None)),
            ("S ACK;", fx(Op::Speak, Target::None, Some("ACK"), None)),
            ("A 7;", IntentKind::Macro { id: "7".into(), args: vec![] }),
            ("R;", IntentKind::Renew),
        ];
        for (raw, expected) in raw_cases {
            assert_eq!(only_intent(raw).unwrap_or_else(|e| panic!("{raw}: {e:?}")), expected, "raw grammar {raw}");
        }
        // The instruction fix must not widen the wire parser: the old ambiguous
        // English labels (including the real model's "Speak S ACK;") are invalid.
        for labelled in ["Click C 3 4;", "Speak S ACK;", "Run listed macro A 7;", "Renew R;", "Click;"] {
            assert_eq!(only_intent(labelled), Err(ParseError::Malformed), "labelled command must stay malformed: {labelled}");
        }
    }
}
