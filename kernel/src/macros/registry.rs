//! The macro registry: what is published, which versions exist and which
//! versions are still callable.
//!
//! A published version is immutable. Publishing the same id with a new version
//! creates a separate entry; the new version inherits nothing, neither grants
//! nor in-flight invocations. Retiring a version stops new invocations and
//! cancels the invocations that are still running.

use std::sync::Arc;

use serde::Serialize;

use super::cancel::{Cancel, Token};
use super::def::{MacroDef, ParamSpec, RightsSpec, ValueType};
use super::grant::{GrantStore, Principal};
use super::validate::{Plan, compile};
use super::{Reject, principal_of};
use crate::Turn;
use crate::contract::config::Ring;
use crate::contract::perm::{Level, may_create, may_manage};

/// One published macro version.
#[derive(Debug)]
pub struct Published {
    pub def: Arc<MacroDef>,
    pub plan: Arc<Plan>,
    pub publisher: Principal,
    pub published_at_us: u64,
    /// A high-risk approval by a Ring 0 Trigger was withdrawn after this
    /// version was published. New invocations and grants are refused; the
    /// revocation is permanent for this immutable version.
    approval_revoked: bool,
    retired_at_us: Option<u64>,
    invocations: u64,
    token: Token,
}

impl Published {
    pub fn is_approval_revoked(&self) -> bool {
        self.approval_revoked
    }

    pub fn is_retired(&self) -> bool {
        self.retired_at_us.is_some()
    }

    pub fn retired_at_us(&self) -> Option<u64> {
        self.retired_at_us
    }

    /// Invocations accepted so far, counted against `lifetime.max_invocations`.
    pub fn invocations(&self) -> u64 {
        self.invocations
    }

    /// The retirement flag, shared with every invocation of this version.
    pub fn token(&self) -> Token {
        self.token.clone()
    }
}

/// What a caller may see of one published version.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MacroRef {
    pub id: String,
    pub version: u32,
    pub name: String,
    pub description: String,
    pub ring: Ring,
    pub returns: ValueType,
    pub params: Vec<ParamSpec>,
    pub required_rights: RightsSpec,
}

impl From<&Published> for MacroRef {
    fn from(entry: &Published) -> Self {
        Self {
            id: entry.def.id.clone(),
            version: entry.def.version,
            name: entry.def.name.clone(),
            description: entry.def.description.clone(),
            ring: entry.def.ring,
            returns: entry.def.returns,
            params: entry.def.params.clone(),
            required_rights: entry.def.required_rights.clone(),
        }
    }
}

/// Every published macro version, in publication order.
#[derive(Debug, Default)]
pub struct Registry {
    entries: Vec<Published>,
    /// Ring 0 Triggers the host authorized to approve a high-risk scope.
    approvers: Vec<Principal>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Authorize a Ring 0 Trigger to approve a scope with high-risk effects.
    /// This method takes no caller: only the trusted host can reach it, so no
    /// Trigger can approve itself. A Trigger that is not listed here can never
    /// publish a high-risk macro.
    pub fn set_approver(&mut self, principal: Principal, enabled: bool) -> bool {
        if !matches!(principal, Principal::Trigger(_)) {
            return false;
        }
        let present = self.approvers.contains(&principal);
        if enabled && !present {
            self.approvers.push(principal);
        } else if !enabled {
            self.approvers.retain(|entry| *entry != principal);
            // Removing the approver withdraws the approval it lent to every
            // high-risk version it published. Re-adding the approver later
            // does not silently revive those immutable versions; a fresh
            // version needs a fresh approval. The shared cancellation token
            // is withdrawn too, so invocations already admitted under the
            // old approval drain as cancelled instead of continuing to run.
            for entry in &mut self.entries {
                if entry.plan.high_risk && entry.publisher == principal {
                    entry.approval_revoked = true;
                    entry.token.cancel();
                }
            }
        }
        true
    }

    pub fn is_approver(&self, principal: Principal) -> bool {
        self.approvers.contains(&principal)
    }

    /// Publish one immutable version on behalf of a caller.
    ///
    /// Only Ring 0 and Ring 1 write macros, and nobody publishes a macro of a
    /// Ring above its own. A scope that may produce a high-risk effect is
    /// refused unless the host publishes it or an authorized Ring 0 Trigger
    /// does; there is no approval flag a caller could hand itself. Nothing is
    /// written unless the whole definition passes validation.
    pub fn publish(
        &mut self,
        caller: Option<&Turn>,
        def: MacroDef,
        now: u64,
    ) -> Result<(), Reject> {
        let (publisher, ring) = principal_of(caller);
        if ring == Ring::Reactor || !may_create(ring, def.ring) {
            return Err(Reject::RingNotAllowed {
                caller: ring,
                macro_ring: def.ring,
            });
        }
        let plan = compile(&def).map_err(Reject::Invalid)?;
        if plan.high_risk && !self.approved(caller, publisher, ring) {
            return Err(Reject::HighRiskUnapproved {
                id: def.id.clone(),
                version: def.version,
            });
        }
        self.insert(def, plan, publisher, now)
    }

    /// Publish one version as the trusted host. This method takes no caller, so
    /// a Trigger round can never reach it; the host's own publication carries
    /// the approval of a high-risk scope.
    pub fn publish_approved(&mut self, def: MacroDef, now: u64) -> Result<(), Reject> {
        let plan = compile(&def).map_err(Reject::Invalid)?;
        self.insert(def, plan, Principal::Host, now)
    }

    fn insert(
        &mut self,
        def: MacroDef,
        plan: Plan,
        publisher: Principal,
        now: u64,
    ) -> Result<(), Reject> {
        if self.get(&def.id, def.version).is_some() {
            return Err(Reject::Duplicate {
                id: def.id.clone(),
                version: def.version,
            });
        }
        self.entries.push(Published {
            def: Arc::new(def),
            plan: Arc::new(plan),
            publisher,
            published_at_us: now,
            approval_revoked: false,
            retired_at_us: None,
            invocations: 0,
            token: Token::fresh(),
        });
        Ok(())
    }

    fn approved(&self, caller: Option<&Turn>, publisher: Principal, ring: Ring) -> bool {
        match caller {
            None => true,
            Some(_) => ring == Ring::System && self.approvers.contains(&publisher),
        }
    }

    /// Take a version out of service: no new invocation, and the invocations
    /// still running are cancelled. The host may always retire; a Trigger needs
    /// a live `manage` grant on that exact version.
    pub fn retire(
        &mut self,
        caller: Option<&Turn>,
        grants: &GrantStore,
        id: &str,
        version: u32,
        now: u64,
    ) -> Result<(), Reject> {
        let (principal, _) = principal_of(caller);
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.def.id == id && entry.def.version == version)
        else {
            return Err(Reject::UnknownMacro {
                id: id.to_string(),
                version,
            });
        };
        if entry.is_retired() {
            return Err(Reject::Retired {
                id: id.to_string(),
                version,
            });
        }
        let allowed = principal == Principal::Host
            || grants.holds(principal, id, version, Level::Manage).is_some();
        if !allowed {
            return Err(Reject::NotRetirable {
                id: id.to_string(),
                version,
            });
        }
        entry.retired_at_us = Some(now);
        entry.token.cancel();
        Ok(())
    }

    pub fn get(&self, id: &str, version: u32) -> Option<&Published> {
        self.entries
            .iter()
            .find(|entry| entry.def.id == id && entry.def.version == version)
    }

    pub fn is_retired(&self, id: &str, version: u32) -> bool {
        self.get(id, version).is_some_and(Published::is_retired)
    }

    /// Every published version of one id, in publication order.
    pub fn versions(&self, id: &str) -> Vec<u32> {
        self.entries
            .iter()
            .filter(|entry| entry.def.id == id)
            .map(|entry| entry.def.version)
            .collect()
    }

    /// The versions a caller may see: what it was granted, what it published
    /// and what its Ring may manage. Retired versions are never listed.
    pub fn list_visible(&self, caller: Option<&Turn>, grants: &GrantStore) -> Vec<MacroRef> {
        let (principal, ring) = principal_of(caller);
        self.entries
            .iter()
            .filter(|entry| !entry.is_retired() && !entry.is_approval_revoked())
            .filter(|entry| {
                principal == Principal::Host
                    || entry.publisher == principal
                    || may_manage(ring, entry.def.ring)
                    || grants.any_live(principal, &entry.def.id, entry.def.version)
            })
            .map(MacroRef::from)
            .collect()
    }

    /// Check the lifetime of a version and count the invocation against it.
    pub(crate) fn admit(&mut self, id: &str, version: u32, now: u64) -> Result<&Published, Reject> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.def.id == id && entry.def.version == version)
            .ok_or_else(|| Reject::UnknownMacro {
                id: id.to_string(),
                version,
            })?;
        if entry.is_retired() {
            return Err(Reject::Retired {
                id: id.to_string(),
                version,
            });
        }
        if entry.is_approval_revoked() {
            return Err(Reject::ApprovalRevoked {
                id: id.to_string(),
                version,
            });
        }
        if let Some(ttl_ms) = entry.def.lifetime.ttl_ms
            && now.saturating_sub(entry.published_at_us) >= ttl_ms.saturating_mul(1_000)
        {
            return Err(Reject::Expired {
                id: id.to_string(),
                version,
            });
        }
        if let Some(max) = entry.def.lifetime.max_invocations
            && entry.invocations >= max
        {
            return Err(Reject::InvocationLimit {
                id: id.to_string(),
                version,
            });
        }
        entry.invocations = entry.invocations.saturating_add(1);
        Ok(entry)
    }
}

// --- P08 controlled macro registry export/import ---
pub(crate) fn checkpoint_principal(p: Principal) -> String {
    match p { Principal::Host => "H".to_owned(), Principal::Trigger(h) => format!("T:{}:{}:{}", h.kernel, h.slot, h.generation) }
}
pub(crate) fn restore_checkpoint_principal(s: &str) -> Result<Principal, String> {
    if s == "H" { return Ok(Principal::Host); }
    let mut it = s.strip_prefix("T:").ok_or_else(|| format!("unknown macro principal {s}"))?.split(':');
    let kernel = it.next().and_then(|v| v.parse::<u64>().ok()).ok_or_else(|| "bad macro principal kernel".to_owned())?;
    let slot = it.next().and_then(|v| v.parse::<usize>().ok()).ok_or_else(|| "bad macro principal slot".to_owned())?;
    let generation = it.next().and_then(|v| v.parse::<u64>().ok()).ok_or_else(|| "bad macro principal generation".to_owned())?;
    if it.next().is_some() { return Err("extra macro principal field".to_owned()); }
    Ok(Principal::Trigger(crate::Handle { kernel, slot, generation }))
}
impl Registry {
    pub fn checkpoint_export(&self, saved_at_us: u64) -> Result<crate::checkpoint::MacroRegistryCheckpoint, String> {
        let mut entries = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let expired_at_save = entry.def.lifetime.ttl_ms.is_some_and(|ttl| saved_at_us.saturating_sub(entry.published_at_us) >= ttl.saturating_mul(1_000));
            entries.push(crate::checkpoint::MacroPublishedCheckpoint {
                def: serde_json::to_value(&*entry.def).map_err(|e| e.to_string())?,
                publisher: checkpoint_principal(entry.publisher),
                published_at_us: entry.published_at_us,
                approval_revoked: entry.approval_revoked,
                retired_at_us: entry.retired_at_us,
                invocations: entry.invocations,
                expired_at_save,
            });
        }
        Ok(crate::checkpoint::MacroRegistryCheckpoint { entries, approvers: self.approvers.iter().map(|p| checkpoint_principal(*p)).collect() })
    }

    /// Replace the registry with validated immutable definitions. A version
    /// retired/approval-revoked/expired at save time stays uninvokable; a fresh
    /// Token is created because no old invocation is restored. Invalid definitions
    /// fail the whole import before any state is replaced.
    pub fn restore_checkpoint(&mut self, cp: &crate::checkpoint::MacroRegistryCheckpoint) -> Result<(), String> {
        let mut entries = Vec::with_capacity(cp.entries.len());
        for e in &cp.entries {
            let def: MacroDef = serde_json::from_value(e.def.clone()).map_err(|err| format!("invalid recovered macro definition: {err}"))?;
            if entries.iter().any(|old: &Published| old.def.id == def.id && old.def.version == def.version) { return Err(format!("duplicate recovered macro {} v{}", def.id, def.version)); }
            let plan = compile(&def).map_err(|invalid| format!("recovered macro {} v{} does not compile: {invalid:?}", def.id, def.version))?;
            let publisher = restore_checkpoint_principal(&e.publisher)?;
            let token = Token::fresh();
            let retired_at_us = if e.expired_at_save { Some(e.retired_at_us.unwrap_or(e.published_at_us.saturating_add(def.lifetime.ttl_ms.unwrap_or(0).saturating_mul(1_000)))) } else { e.retired_at_us };
            if retired_at_us.is_some() { token.cancel(); }
            entries.push(Published { def: Arc::new(def), plan: Arc::new(plan), publisher, published_at_us: e.published_at_us, approval_revoked: e.approval_revoked, retired_at_us, invocations: e.invocations, token });
        }
        let mut approvers = Vec::with_capacity(cp.approvers.len());
        for a in &cp.approvers { approvers.push(restore_checkpoint_principal(a)?); }
        self.entries = entries;
        self.approvers = approvers;
        Ok(())
    }
}
