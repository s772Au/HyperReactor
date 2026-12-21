//! What the Trigger that produced an effect is allowed to do.
//!
//! The context is supplied by the trusted host at commit time. It is never
//! derived from model output, page content or a tool result.
use super::{
    effect::EffectRequest,
    policy::{HostPattern, Rule},
    risk::RiskLevel,
    scene::SceneState,
};
use crate::Rights;

/// The declared effect scope of a Trigger or macro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// Hosts the Trigger may operate on. Empty: inherit the host policy.
    pub allowed_hosts: Vec<HostPattern>,
    /// Highest risk level the Trigger may cause.
    pub max_risk: RiskLevel,
}

impl Default for Scope {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            max_risk: RiskLevel::Irreversible,
        }
    }
}

/// A human approval bound to one effect under one rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirmation {
    pub rule: Rule,
    pub epoch: u64,
    pub revision: u64,
    pub op: super::effect::EffectOp,
    pub object_id: Option<u64>,
    /// The scene URL the approved effect was planned on. An approval is for one
    /// document, never for whatever document happens to occupy the same
    /// generation numbers later.
    pub scene_url: Option<String>,
    pub digest: u64,
}

impl Confirmation {
    /// True when this approval answers `rule` for exactly this effect against
    /// exactly this scene: same generation, same revision, same document, same
    /// operation and object, and the same effect digest.
    ///
    /// An approval is deliberately narrow. It never makes an effect approved on
    /// another scene, and the engine only consults it for a rule that is in
    /// `confirm` mode.
    pub fn covers(&self, request: &EffectRequest, scene: &SceneState, rule: Rule) -> bool {
        self.rule == rule
            && self.epoch == scene.epoch
            && self.epoch == request.epoch
            && self.revision == scene.revision
            && self.revision == request.revision
            && self.op == request.op
            && self.object_id == request.object_id
            && self.scene_url == request.scene_url
            && request.scene_url.as_deref() == scene.url.as_deref()
            && self.digest == request.digest()
    }
}

/// Capabilities and scope of the Trigger, plus any approval already granted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityContext {
    /// Capability bits held right now. Revocation is reflected here because
    /// the host reads them again at commit time.
    pub rights: Rights,
    pub scope: Scope,
    pub confirmation: Option<Confirmation>,
}

impl SecurityContext {
    pub fn new(rights: Rights) -> Self {
        Self {
            rights,
            ..Self::default()
        }
    }

    pub fn with_scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    pub fn confirming(mut self, confirmation: Confirmation) -> Self {
        self.confirmation = Some(confirmation);
        self
    }
}

/// Names of the capability bits set in `rights`, for reasons and logs.
pub fn rights_names(rights: Rights) -> Vec<&'static str> {
    const BITS: &[(Rights, &str)] = &[
        (Rights::FIRE, "fire"),
        (Rights::HID, "hid"),
        (Rights::TTS, "tts"),
        (Rights::HUD, "hud"),
        (Rights::VIRTUAL, "virtual"),
        (Rights::COMMIT, "commit"),
        (Rights::REVOKE, "revoke"),
        (Rights::RENEW, "renew"),
        (Rights::CONDITION, "condition"),
        (Rights::MESSAGE, "message"),
        (Rights::FREQUENCY, "frequency"),
        (Rights::CAPTURE, "capture"),
        (Rights::VIEW, "view"),
        (Rights::INFERENCE, "inference"),
        (Rights::SIGNAL, "signal"),
        (Rights::RUN, "run"),
        (Rights::DELEGATE_FRAME, "delegate_frame"),
    ];
    BITS.iter()
        .filter(|(bit, _)| rights.contains(*bit))
        .map(|(_, name)| *name)
        .collect()
}
