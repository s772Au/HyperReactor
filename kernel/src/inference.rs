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

    pub(crate) fn request_with_renewal(self, input: Value, tools: Vec<Value>, hint: bool) -> Value {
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
                let renew = if hint { "Renew R; " } else { "" };
                body["instructions"] = Value::String([
                    "Actions first. Commands only. End each with ; Click C x y; Speak S text; Run listed macro A id; ",
                    renew, "No commentary.",
                ].concat());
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
