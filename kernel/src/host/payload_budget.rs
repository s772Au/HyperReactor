//! Per-Host accepted-payload budget ledger.
//!
//! Two model-stream pools already bound accepted payload bytes per Host:
//! ordinary LLM rounds (`llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES`, 12 MiB)
//! and pending macro model steps (`macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES`,
//! 12 MiB). This module records both in one ledger and gives them one explicit
//! total boundary, `HOST_ACCEPTED_PAYLOAD_MAX_BYTES` = 24 MiB. The pool limits
//! and the per-pool refusal messages do not change; with the built-in limits
//! the total gate is exactly the sum of the two pools, so it can never be the
//! first bound to refuse (the existing behaviour is preserved).
//!
//! Every accepted event charges its pool and the total in one critical
//! section; a refused charge commits neither. Release subtracts the pool and
//! the total in the same call. The ledger is per Host, in memory only, and
//! starts at zero for every new Host: it is not persisted, not process-global,
//! and it does not cover upstream queued payload, parser/round copies or
//! producer allocations. Any future model-stream producer must charge through
//! this ledger (choose a `PayloadPool`) instead of a private counter.

use serde_json::{Value, json};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Hard total of accepted model-stream payload bytes one Host may reserve at
/// once across its normal and macro pools. Built-in policy: no HostConfig
/// field and no environment switch can raise it.
pub const HOST_ACCEPTED_PAYLOAD_MAX_BYTES: u64 = 24 * 1024 * 1024;

// The total freezes the existing invariant (12 MiB + 12 MiB = 24 MiB); it
// must never silently become a stricter single shared pool.
const _: () = assert!(
    HOST_ACCEPTED_PAYLOAD_MAX_BYTES
        == crate::host::llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES
            + crate::host::macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
    "the Host accepted-payload total must equal the sum of the normal and macro pool limits"
);

/// The accepted-payload pool a reservation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadPool {
    /// Ordinary (non-macro) LLM model streams.
    Normal,
    /// Pending macro model child steps.
    Macro,
}

impl PayloadPool {
    /// The scope name a per-pool refusal carries.
    pub const fn scope(self) -> PayloadBudgetScope {
        match self {
            Self::Normal => PayloadBudgetScope::NormalPool,
            Self::Macro => PayloadBudgetScope::MacroPool,
        }
    }
}

/// Which bound refused an accepted-payload charge. `as_str` is the `scope`
/// value of the additive `payload_budget` event receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadBudgetScope {
    /// The ordinary-stream pool limit refused it.
    NormalPool,
    /// The macro-step pool limit refused it.
    MacroPool,
    /// The Host-wide total limit refused it while the pool still had room.
    HostTotal,
}

impl PayloadBudgetScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NormalPool => "normal_pool",
            Self::MacroPool => "macro_pool",
            Self::HostTotal => "host_total",
        }
    }
}

/// A refused accepted-payload charge: the bound that refused it and the limit
/// in force. This is the typed payload of the additive `payload_budget` receipt
/// `{scope, limit_bytes}` on `round.aborted` / `macro.finished`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadBudgetRefusal {
    pub scope: PayloadBudgetScope,
    pub limit_bytes: u64,
}

impl PayloadBudgetRefusal {
    /// The additive receipt object.
    pub fn to_json(self) -> Value {
        json!({"scope": self.scope.as_str(), "limit_bytes": self.limit_bytes})
    }

    /// Attach the receipt as `payload_budget` without touching existing keys.
    pub fn attach_to(self, data: &mut Value) {
        if let Some(object) = data.as_object_mut() {
            object.insert("payload_budget".to_owned(), self.to_json());
        }
    }
}

/// Bytes currently reserved in the three views of one Host ledger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Reserved {
    normal: u64,
    macro_pool: u64,
    total: u64,
}

/// One Host's accepted-payload ledger: the normal pool, the macro pool and
/// their total. All three limits and reservations are updated under one lock,
/// so a charge or a release is one step and a snapshot is consistent
/// (`total == normal + macro`).
#[derive(Debug)]
pub struct HostAcceptedPayloadBudget {
    normal_limit: u64,
    macro_limit: u64,
    total_limit: u64,
    reserved: Mutex<Reserved>,
}

impl Default for HostAcceptedPayloadBudget {
    fn default() -> Self {
        Self::new()
    }
}

impl HostAcceptedPayloadBudget {
    /// The built-in Host ledger: 12 MiB normal, 12 MiB macro, 24 MiB total.
    pub fn new() -> Self {
        Self {
            normal_limit: crate::host::llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
            macro_limit: crate::host::macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES,
            total_limit: HOST_ACCEPTED_PAYLOAD_MAX_BYTES,
            reserved: Mutex::new(Reserved::default()),
        }
    }

    /// Explicit limits for tests. Each limit is clamped to its built-in
    /// ceiling: this constructor can only tighten a Host budget, never raise
    /// it above the product defaults. Production hosts use [`Self::new`].
    #[doc(hidden)]
    pub fn with_limits(normal_limit: u64, macro_limit: u64, total_limit: u64) -> Self {
        Self {
            normal_limit: normal_limit.min(crate::host::llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES),
            macro_limit: macro_limit.min(crate::host::macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES),
            total_limit: total_limit.min(HOST_ACCEPTED_PAYLOAD_MAX_BYTES),
            reserved: Mutex::new(Reserved::default()),
        }
    }

    fn locked(&self) -> MutexGuard<'_, Reserved> {
        self.reserved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserve `bytes` of one accepted event in `pool` and in the Host total.
    ///
    /// The pool bound is checked before the total bound, so the existing
    /// per-pool refusal (and its unchanged reason text) wins when both would
    /// be crossed. On `Err` neither the pool nor the total changes: the
    /// refused event is not charged. A zero-byte event is always accepted.
    pub fn try_charge(&self, pool: PayloadPool, bytes: u64) -> Result<(), PayloadBudgetRefusal> {
        let mut reserved = self.locked();
        let (used, limit) = match pool {
            PayloadPool::Normal => (reserved.normal, self.normal_limit),
            PayloadPool::Macro => (reserved.macro_pool, self.macro_limit),
        };
        if used.checked_add(bytes).is_none_or(|next| next > limit) {
            return Err(PayloadBudgetRefusal { scope: pool.scope(), limit_bytes: limit });
        }
        if reserved.total.checked_add(bytes).is_none_or(|next| next > self.total_limit) {
            return Err(PayloadBudgetRefusal { scope: PayloadBudgetScope::HostTotal, limit_bytes: self.total_limit });
        }
        match pool {
            PayloadPool::Normal => reserved.normal += bytes,
            PayloadPool::Macro => reserved.macro_pool += bytes,
        }
        reserved.total += bytes;
        Ok(())
    }

    /// Release a previously charged amount from its pool and the total in the
    /// same call. Callers guarantee exactly-once release (normal:
    /// `take_budget_reserved`; macro: cleared `reserved_bytes`).
    pub fn release(&self, pool: PayloadPool, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut reserved = self.locked();
        let used = match pool {
            PayloadPool::Normal => reserved.normal,
            PayloadPool::Macro => reserved.macro_pool,
        };
        let released = bytes.min(used);
        debug_assert_eq!(released, bytes, "accepted-payload release must not exceed the pool reservation");
        debug_assert!(reserved.total >= released, "the Host accepted-payload total must cover every pool reservation");
        match pool {
            PayloadPool::Normal => reserved.normal -= released,
            PayloadPool::Macro => reserved.macro_pool -= released,
        }
        reserved.total = reserved.total.saturating_sub(released);
    }

    pub fn reserved_normal(&self) -> u64 {
        self.locked().normal
    }

    pub fn reserved_macro(&self) -> u64 {
        self.locked().macro_pool
    }

    pub fn reserved_total(&self) -> u64 {
        self.locked().total
    }

    pub fn normal_limit(&self) -> u64 {
        self.normal_limit
    }

    pub fn macro_limit(&self) -> u64 {
        self.macro_limit
    }

    pub fn total_limit(&self) -> u64 {
        self.total_limit
    }

    /// Whether nothing is reserved (a test replacement must not orphan a
    /// charge held by an open stream).
    pub fn is_idle(&self) -> bool {
        let reserved = self.locked();
        reserved.total == 0 && reserved.normal == 0 && reserved.macro_pool == 0
    }

    /// Read-only snapshot:
    /// `{"total":{"reserved","limit"},"normal":{...},"macro":{...}}`.
    pub fn snapshot_json(&self) -> Value {
        let reserved = self.locked();
        json!({
            "total": {"reserved": reserved.total, "limit": self.total_limit},
            "normal": {"reserved": reserved.normal, "limit": self.normal_limit},
            "macro": {"reserved": reserved.macro_pool, "limit": self.macro_limit},
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const NORMAL: u64 = crate::host::llm::NORMAL_MODEL_GLOBAL_PAYLOAD_MAX_BYTES;
    const MACRO: u64 = crate::host::macro_host::MODEL_GLOBAL_PAYLOAD_MAX_BYTES;

    #[test]
    fn defaults_are_the_sum_of_the_existing_pools() {
        assert_eq!(HOST_ACCEPTED_PAYLOAD_MAX_BYTES, 24 * 1024 * 1024);
        assert_eq!(HOST_ACCEPTED_PAYLOAD_MAX_BYTES, NORMAL + MACRO);
        let budget = HostAcceptedPayloadBudget::new();
        assert_eq!(budget.normal_limit(), NORMAL);
        assert_eq!(budget.macro_limit(), MACRO);
        assert_eq!(budget.total_limit(), HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
        assert_eq!(budget.reserved_total(), 0);
    }

    #[test]
    fn limits_can_only_tighten() {
        let budget = HostAcceptedPayloadBudget::with_limits(u64::MAX, u64::MAX, u64::MAX);
        assert_eq!(budget.normal_limit(), NORMAL);
        assert_eq!(budget.macro_limit(), MACRO);
        assert_eq!(budget.total_limit(), HOST_ACCEPTED_PAYLOAD_MAX_BYTES);
    }

    #[test]
    fn pool_bound_is_checked_before_the_total_and_refusal_changes_nothing() {
        let budget = HostAcceptedPayloadBudget::with_limits(4, 4, 4);
        assert_eq!(budget.try_charge(PayloadPool::Normal, 4), Ok(()));
        // Both the normal pool and the total would be crossed: the pool wins.
        assert_eq!(budget.try_charge(PayloadPool::Normal, 1), Err(PayloadBudgetRefusal { scope: PayloadBudgetScope::NormalPool, limit_bytes: 4 }));
        // Only the total would be crossed: the total is named.
        assert_eq!(budget.try_charge(PayloadPool::Macro, 1), Err(PayloadBudgetRefusal { scope: PayloadBudgetScope::HostTotal, limit_bytes: 4 }));
        assert_eq!((budget.reserved_normal(), budget.reserved_macro(), budget.reserved_total()), (4, 0, 4));
    }

    #[test]
    fn exact_boundary_is_accepted_and_zero_byte_events_never_refuse() {
        let budget = HostAcceptedPayloadBudget::with_limits(NORMAL, MACRO, 5);
        assert_eq!(budget.try_charge(PayloadPool::Normal, 3), Ok(()));
        assert_eq!(budget.try_charge(PayloadPool::Macro, 2), Ok(()));
        assert_eq!(budget.try_charge(PayloadPool::Normal, 0), Ok(()));
        assert_eq!(budget.try_charge(PayloadPool::Macro, 0), Ok(()));
        assert_eq!(budget.reserved_total(), 5);
        assert_eq!(budget.try_charge(PayloadPool::Normal, 1), Err(PayloadBudgetRefusal { scope: PayloadBudgetScope::HostTotal, limit_bytes: 5 }));
        assert_eq!(budget.try_charge(PayloadPool::Macro, 1), Err(PayloadBudgetRefusal { scope: PayloadBudgetScope::HostTotal, limit_bytes: 5 }));
        assert_eq!((budget.reserved_normal(), budget.reserved_macro(), budget.reserved_total()), (3, 2, 5));
    }

    #[test]
    fn release_decrements_pool_and_total_in_one_call() {
        let budget = HostAcceptedPayloadBudget::with_limits(NORMAL, MACRO, 10);
        assert_eq!(budget.try_charge(PayloadPool::Normal, 4), Ok(()));
        assert_eq!(budget.try_charge(PayloadPool::Macro, 3), Ok(()));
        budget.release(PayloadPool::Normal, 4);
        assert_eq!((budget.reserved_normal(), budget.reserved_macro(), budget.reserved_total()), (0, 3, 3));
        budget.release(PayloadPool::Macro, 3);
        assert!(budget.is_idle());
        assert_eq!(budget.reserved_total(), 0);
        assert_eq!(budget.snapshot_json(), json!({"total":{"reserved":0,"limit":10},"normal":{"reserved":0,"limit":NORMAL},"macro":{"reserved":0,"limit":MACRO}}));
    }

    #[test]
    fn concurrent_charges_never_cross_the_total() {
        let budget = Arc::new(HostAcceptedPayloadBudget::with_limits(10, 10, 10));
        let threads: Vec<_> = (0..32).map(|i| {
            let budget = budget.clone();
            std::thread::spawn(move || {
                let pool = if i % 2 == 0 { PayloadPool::Normal } else { PayloadPool::Macro };
                budget.try_charge(pool, 1)
            })
        }).collect();
        let successes = threads.into_iter().map(|t| t.join().unwrap()).filter(Result::is_ok).count();
        assert_eq!(successes, 10, "exactly the total budget is handed out, with no partial charge");
        assert_eq!(budget.reserved_total(), 10);
        assert_eq!(budget.reserved_normal() + budget.reserved_macro(), budget.reserved_total());
        assert!(budget.try_charge(PayloadPool::Normal, 1).is_err());
        budget.release(PayloadPool::Normal, budget.reserved_normal());
        budget.release(PayloadPool::Macro, budget.reserved_macro());
        assert!(budget.is_idle());
    }
}
