//! Immutable execution inputs derived from the accepted Trigger contract.
//! Small scheduler fields are compiled once at activation. Large input and
//! output components borrow the effective snapshot, including for old turns.
use crate::{
    Slot,
    contract::{
        ConfigVersion, TriggerConfig,
        config::{
            Budget, Capture, Context, Input, MacroRef, Output, ProgramRef, RenewMode, SourceKind,
            TargetConfig, TargetKind, Validity,
        },
    },
};
use std::sync::Arc;

/// Values shared by Host wakeups and Kernel dispatch. Admission, rights,
/// active turns and live program revisions are deliberately absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DispatchPlan {
    pub source: SourceKind,
    pub priority: u8,
    pub jitter_span: u64,
    pub model: bool,
    max_inflight: u32,
    serial_follow: bool,
    pub lifetime: Lifetime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lifetime {
    pub enabled: bool,
    pub once: bool,
    pub grace: bool,
    pub max_fires: Option<u32>,
    pub expires_at_us: Option<u64>,
}

impl DispatchPlan {
    fn compile(config: &TriggerConfig) -> Self {
        let model = config.target.kind == TargetKind::Llm;
        Self {
            source: config.source.kind,
            priority: config.schedule.priority,
            jitter_span: super::jitter_span(&config.source),
            model,
            max_inflight: config.effective_max_inflight(),
            serial_follow: model
                && config.context.follow
                && config.source.kind == SourceKind::Periodic,
            lifetime: Lifetime {
                enabled: config.lifecycle.enabled,
                once: config.lifecycle.renew_mode == RenewMode::Once,
                grace: config.lifecycle.grace,
                max_fires: config.limits.max_fires,
                expires_at_us: config.limits.expires_at_us,
            },
        }
    }

    pub(crate) fn capped(&self, active: usize) -> bool {
        active >= self.max_inflight as usize
    }

    pub(crate) fn waits_for_prefix(&self, active: usize) -> bool {
        self.serial_follow && active > 0
    }
}

impl Slot {
    /// Shared by the kernel and Host when iterating the actual slot array.
    /// Public Handle lookups must validate the generation before calling this.
    pub(crate) fn scheduled_us(&self, index: usize) -> Option<u64> {
        use super::{Source, exhausted, halted, single_round, tick_due};
        use crate::State;
        if self.stopped {
            return None;
        }
        if let Some(plan) = &self.dispatch {
            if !matches!(plan.source, SourceKind::Once | SourceKind::Periodic) {
                return None;
            }
            // Pending catch-up debt or a coalesced trailing tick is the next
            // opportunity the scheduler must serve, even while the nominal
            // base has already moved past it.
            let due = self
                .runtime
                .owed_due
                .front()
                .copied()
                .or(self.runtime.trailing_due)
                .unwrap_or_else(|| {
                    tick_due(
                        index,
                        self.generation,
                        plan.jitter_span,
                        self.runtime.base,
                        self.runtime.tick,
                    )
                });
            return (!halted(self)
                && self.state == State::Running
                && !exhausted(self)
                && !single_round(self)
                && plan.lifetime.expires_at_us.is_none_or(|e| due < e))
            .then_some(due);
        }
        let p = self.schedule?;
        (!self.paused
            && self.awaiting.is_none()
            && self.state == State::Running
            && p.remaining > 0
            && p.due < p.config.expires_us
            && matches!(
                p.config.source,
                Source::Once { .. } | Source::Periodic { .. }
            ))
        .then_some(p.due)
    }

    /// Contract slots without a deadline never inherit a legacy timer.
    pub(crate) fn expiry_us(&self) -> Option<u64> {
        match &self.dispatch {
            Some(plan) => plan.lifetime.expires_at_us,
            None => self.schedule.as_ref().map(|p| p.config.expires_us),
        }
    }

    pub(super) fn event_deadline(&self, now: u64) -> u64 {
        self.dispatch
            .as_ref()
            .and_then(|p| p.lifetime.expires_at_us)
            .unwrap_or(u64::MAX)
            .min(now.saturating_add(super::EVENT_PENDING_MAX_US))
    }

    /// Never called for a parked edit. Restore and resume use the same
    /// publication path, without serializing any derived state.
    pub(crate) fn activate_config(&mut self, config: Arc<TriggerConfig>, version: ConfigVersion) {
        self.dispatch = Some(DispatchPlan::compile(&config));
        self.config = Some(config);
        self.version = version;
    }
}

pub(super) enum Executor<'a> {
    Model,
    Program(&'a ProgramRef),
    Macro(&'a MacroRef),
}

impl TargetConfig {
    pub(super) fn executor(&self) -> Option<Executor<'_>> {
        match self.kind {
            TargetKind::Llm => Some(Executor::Model),
            TargetKind::Program => self.program.as_ref().map(Executor::Program),
            TargetKind::Macro => self.r#macro.as_ref().map(Executor::Macro),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RecipeInputs<'a> {
    pub input: &'a Input,
    pub capture: &'a Capture,
    pub context: &'a Context,
}

#[derive(Clone, Copy)]
pub(crate) struct EffectPolicy<'a> {
    pub output: &'a Output,
    pub validity: &'a Validity,
}

/// Resource request for the prospective version. The owner and available
/// quotas are checked against live admission state at the time of the edit.
#[derive(Clone, Copy)]
pub(crate) struct BudgetRequest<'a> {
    pub budget: &'a Budget,
    pub external_model: bool,
}

impl TriggerConfig {
    pub(crate) fn budget_request(&self) -> BudgetRequest<'_> {
        BudgetRequest {
            budget: &self.limits.budget,
            external_model: self.target.kind == TargetKind::Llm
                && self.source.kind == SourceKind::External,
        }
    }

    pub(crate) fn recipe_inputs(&self) -> RecipeInputs<'_> {
        RecipeInputs {
            input: &self.input,
            capture: &self.capture,
            context: &self.context,
        }
    }

    pub(crate) fn effect_policy(&self) -> EffectPolicy<'_> {
        EffectPolicy {
            output: &self.output,
            validity: &self.validity,
        }
    }
}

impl EffectPolicy<'_> {
    pub(crate) fn bind(self, slot: &mut Slot) {
        use crate::{contract::config::GuardSpec, entries::Builtin};
        slot.freshness = crate::tools::Freshness {
            max_age_us: self
                .validity
                .max_age_ms
                .and_then(|ms| std::num::NonZeroU64::new(ms.saturating_mul(1000))),
            skip_after_newer_success: self.validity.skip_after_newer_success,
        };
        let mut specs: Vec<(Builtin, GuardSpec)> = Vec::new();
        for guard in &self.validity.guards {
            for method in Builtin::ALL {
                if guard.entry == "*" || guard.entry == method.name() {
                    specs.push((*method, guard.clone()));
                }
            }
        }
        slot.guard_specs = specs;
    }
}

pub(crate) fn profile(inference: &crate::contract::config::Inference) -> crate::inference::Profile {
    use crate::{
        contract::config::{Effort, Protocol as ConfigProtocol},
        inference::Protocol,
    };
    crate::inference::Profile {
        effort: match inference.effort {
            Effort::None => crate::inference::Effort::None,
            Effort::Low => crate::inference::Effort::Low,
            Effort::Medium => crate::inference::Effort::Medium,
            Effort::High => crate::inference::Effort::High,
            Effort::Xhigh => crate::inference::Effort::Xhigh,
            Effort::Max => crate::inference::Effort::Max,
        },
        protocol: match inference.protocol {
            ConfigProtocol::Functions => Protocol::Functions,
            ConfigProtocol::Compact => Protocol::Compact,
            ConfigProtocol::Symbols => Protocol::Symbols,
        },
        target_ms: inference.target_ttfa_ms.and_then(std::num::NonZeroU32::new),
    }
}
