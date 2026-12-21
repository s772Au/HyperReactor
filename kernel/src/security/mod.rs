//! Security policy engine: synchronous, pure capability checks at commit time.
//!
//! [`evaluate`] decides whether one effect may be submitted to the device,
//! given the scene as the adapter reports it right now, the effect itself, the
//! capabilities of the Trigger that produced it and the host policy. It never
//! reads a page, a device, the clock or the network, and it never depends on
//! what a model was told. Security rests on this synchronous authorization
//! and on capability boundaries, not on prompts or on checks after the fact.
//!
//! Owned by task T-S1. See `docs/SECURITY.md` for the threat model, the rule
//! table and the limits of what the engine can prove.

mod context;
mod effect;
mod engine;
mod lookalike;
mod origin;
mod policy;
mod redact;
mod risk;
mod scene;
mod url;

pub use context::{Confirmation, Scope, SecurityContext, rights_names};
pub use effect::{
    Button, EffectOp, EffectRequest, Element, ElementKind, HitTest, KeySpec, Point, parse_key,
};
pub use engine::{Finding, evaluate, findings};
pub use lookalike::{Lookalike, LookalikeKind, brand_concat, lookalike};
pub use origin::{Classification, Origin, Role, Trust, classify_origin};
pub use policy::{DEFAULT_PROTECTED_DOMAINS, HostPattern, Mode, Policy, Rule};
pub use redact::{
    API_KEY, CARD, COOKIE, ID_CARD, PASSWORD, PRIVATE_KEY, Redaction, SECRET, SECURITY_CODE, TOKEN,
    URL_CREDENTIAL, URL_PARAM, URL_TOKEN, contains_secret, contains_secret_with, redact,
    redact_field, redact_url, redact_url_with, redact_value, redact_value_with, redact_with,
};
pub use risk::{Risk, RiskCategory, RiskLevel, classify_risk, element_risk, triggers_download};
pub use scene::{Dialog, DialogKind, Navigation, SceneState, Viewport};
pub use url::{
    ParsedUrl, UrlError, UrlOrigin, default_port, is_ip_literal, is_loopback_name, parse_url,
    resolve,
};

/// The outcome of evaluating one effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Submit the effect.
    Allow,
    /// Reject the effect. It is never submitted.
    Deny {
        reason: String,
        rule: Rule,
    },
    /// A human must approve this exact effect before it is submitted.
    Confirm {
        reason: String,
        rule: Rule,
    },
}

impl Verdict {
    pub fn rule(&self) -> Option<Rule> {
        match self {
            Self::Allow => None,
            Self::Deny { rule, .. } | Self::Confirm { rule, .. } => Some(*rule),
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Allow => None,
            Self::Deny { reason, .. } | Self::Confirm { reason, .. } => Some(reason),
        }
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rights;

    /// Deterministic garbage in, no panic out. The engine runs on adapter
    /// input and on page text, so every entry point has to survive bytes that
    /// mean nothing.
    #[test]
    fn random_input_never_panics_and_redaction_is_stable() {
        let alphabet: Vec<char> = "abc019 .-:/@?#%\\[]_=+&\"'密码令牌卡号 \t\n\u{0}\u{7f}é"
            .chars()
            .collect();
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let policy = Policy::default();
        let context = SecurityContext::new(Rights::ALL);
        let base = parse_url("https://example.com/a/b").unwrap();
        for round in 0..2_000 {
            let len = (next() % 48) as usize;
            let text: String = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let once = redact(&text).into_owned();
            assert_eq!(redact(&once), once, "round {round}: {text:?}");
            let url_once = redact_url(&text).into_owned();
            assert_eq!(redact_url(&url_once), url_once, "round {round}: {text:?}");
            let _ = parse_url(&text);
            let _ = resolve(&base, &text);
            let _ = lookalike(&text, &policy.protected_domains);
            let _ = brand_concat(&text, &policy.protected_domains);
            let _ = classify_origin(&text, Origin::PageText);
            let mut value = serde_json::Value::String(text.clone());
            redact_value(&mut value);

            let scene = SceneState {
                // Every other round the scene has no URL at all.
                url: (round % 2 == 0).then(|| text.clone()),
                title: Some(text.clone()),
                foreground: true,
                visible: true,
                viewport: Some(Viewport {
                    width: 100,
                    height: 100,
                }),
                epoch: 1,
                revision: 1,
                ..SceneState::default()
            };
            let op = [
                EffectOp::Click,
                EffectOp::Fill,
                EffectOp::Press,
                EffectOp::Drag,
                EffectOp::Navigate,
                EffectOp::Hover,
            ][round % 6];
            let mut request = EffectRequest::new(op, 1, 1);
            request.scene_url = scene.url.clone();
            request.text = Some(text.clone());
            request.destination = Some(text.clone());
            request.object_id = Some(1);
            request.target = Some(Element {
                object_id: 1,
                kind: ElementKind::Link,
                label: Some(text.clone()),
                name: Some(text.clone()),
                href: Some(text.clone()),
                form_action: Some(text.clone()),
                ..Element::default()
            });
            request.hit = Some(HitTest::verified(1));
            let first = evaluate(&request, &scene, &context, &policy);
            assert_eq!(first, evaluate(&request, &scene, &context, &policy));
        }
    }
}
