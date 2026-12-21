//! Macros: published, versioned functions that package triggers, programs,
//! model steps and branches for a lower ring to invoke.
//!
//! Ring 1 (or Ring 0) writes a macro, publishes it as an immutable version and
//! grants it; Ring 2 only invokes what is published and granted. A macro
//! declares its parameters, its return type, the effects it may produce, the
//! data it may touch, a budget and a lifetime, and it never widens what its
//! caller may do: every step runs under the caller's live rights intersected
//! with what the macro declared.
//!
//! Owned by task T-MAC1. See `docs/MACROS.md`.

pub mod cancel;
pub mod def;
pub mod grant;
pub mod registry;
pub mod run;
pub mod step_host;
pub mod validate;

pub use cancel::{Cancel, Token};
pub use def::{
    BranchStep, Capability, CmpOp, DataScope, EffectScope, EffectStep, MacroBudget, MacroDef,
    MacroLifetime, ModelStep, OutputSpec, ParamSpec, Predicate, ProgramStep, RefKind, ReturnStep,
    RightsSpec, SignalStep, Step, StepBody, TemplateError, TemplateRef, ValueTemplate, ValueType,
    intrinsic_rights, is_point, is_target_type,
};
pub use grant::{GrantDenied, GrantId, GrantStore, GrantView, Grantor, MacroGrant, Principal};
pub use registry::{MacroRef, Published, Registry};
pub use run::{
    ArgError, Authority, BudgetKind, CancelReason, Counters, EffectRequest, Failure, InvocationId,
    MacroRunner, ModelRequest, Outcome, ProgramRequest, Progress, Report, ResolvedTarget,
    SignalRequest, SkipReason, StepError, StepFailure, StepHost, StepRecord, StepStatus,
    StepTicket, Submission, TargetRequest, MAX_RETAINED_INVOCATIONS, RETENTION_US,
};
pub use step_host::{
    Directory, EffectOutcome, EffectSink, KernelCell, KernelStepHost, Lent, ModelBudget,
    ModelOutcome, ModelStep as ModelStepHost, Outbound, OutboundKind, StepExecutor, TargetResolver,
    Undispatched, intersect_scope, scope_within,
};
pub use validate::{Gate, Invalid, Plan, PlannedStep, compile};

use crate::Turn;
use crate::contract::config::Ring;

/// Why a publish, a grant, an invocation or a settle was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reject {
    /// The definition breaks a rule; nothing was registered.
    Invalid(Invalid),
    /// Only Ring 0 and Ring 1 write macros, and nobody raises a Ring.
    RingNotAllowed { caller: Ring, macro_ring: Ring },
    /// A scope with high-risk effects was not approved by the host or Ring 0.
    HighRiskUnapproved { id: String, version: u32 },
    /// The Ring 0 approval that allowed this high-risk version was withdrawn.
    ApprovalRevoked { id: String, version: u32 },
    /// This version is already published.
    Duplicate { id: String, version: u32 },
    UnknownMacro { id: String, version: u32 },
    Retired { id: String, version: u32 },
    /// The caller may not retire this version.
    NotRetirable { id: String, version: u32 },
    /// The lifetime of the version ran out.
    Expired { id: String, version: u32 },
    /// The version accepted as many invocations as it allows.
    InvocationLimit { id: String, version: u32 },
    /// The caller holds no live `use` grant on this exact version.
    NotGranted { id: String, version: u32 },
    /// A grant or a revocation was refused.
    Grant(GrantDenied),
    /// The calling round is already cancelled.
    CallerCancelled,
    /// The arguments do not fit the declared parameters.
    BadArgs(ArgError),
    UnknownInvocation(InvocationId),
    UnknownTicket(StepTicket),
    /// The step was already settled.
    AlreadySettled(StepTicket),
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "invalid macro definition: {reason}"),
            Self::RingNotAllowed { caller, macro_ring } => {
                write!(f, "Ring {caller} may not publish a Ring {macro_ring} macro")
            }
            Self::HighRiskUnapproved { id, version } => {
                write!(f, "macro {id} v{version} may produce high-risk effects without approval")
            }
            Self::ApprovalRevoked { id, version } => {
                write!(f, "high-risk approval for macro {id} v{version} was revoked")
            }
            Self::Duplicate { id, version } => write!(f, "macro {id} v{version} is already published"),
            Self::UnknownMacro { id, version } => write!(f, "unknown macro {id} v{version}"),
            Self::Retired { id, version } => write!(f, "macro {id} v{version} is retired"),
            Self::NotRetirable { id, version } => write!(f, "macro {id} v{version} may not be retired by this caller"),
            Self::Expired { id, version } => write!(f, "macro {id} v{version} has expired"),
            Self::InvocationLimit { id, version } => {
                write!(f, "macro {id} v{version} reached its invocation limit")
            }
            Self::NotGranted { id, version } => write!(f, "no live use grant on macro {id} v{version}"),
            Self::Grant(reason) => write!(f, "grant refused: {reason}"),
            Self::CallerCancelled => f.write_str("the calling round is cancelled"),
            Self::BadArgs(reason) => write!(f, "bad arguments: {reason}"),
            Self::UnknownInvocation(id) => write!(f, "unknown invocation {}", id.get()),
            Self::UnknownTicket(ticket) => write!(f, "unknown step ticket {}", ticket.get()),
            Self::AlreadySettled(ticket) => write!(f, "step ticket {} is already settled", ticket.get()),
        }
    }
}

impl std::error::Error for Reject {}

/// The kernel Ring as the contract spells it.
pub(crate) fn to_contract(ring: crate::Ring) -> Ring {
    match ring {
        crate::Ring::System => Ring::System,
        crate::Ring::Supervisor => Ring::Supervisor,
        crate::Ring::Reactor => Ring::Reactor,
    }
}

/// Who acts, and the Ring the kernel knows it by. The host counts as Ring 0.
pub(crate) fn principal_of(caller: Option<&Turn>) -> (Principal, Ring) {
    match caller {
        None => (Principal::Host, Ring::System),
        Some(turn) => (Principal::Trigger(turn.source()), to_contract(turn.ring())),
    }
}
