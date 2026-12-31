//! Version-pinned authorization for macros.
//!
//! A grant binds one holder to one macro version at one of three independent
//! levels: `use` exercises the macro, `manage` grants and revokes the `use`
//! grants the holder issued itself, `manage_manage` grants and revokes
//! `manage` and is only ever issued by the host. Managing never includes
//! exercising. The semantics follow `contract::perm`: a Trigger never
//! authorizes itself, never grants against the Ring direction, only takes back
//! what it issued itself, and revoking a grant invalidates every grant issued
//! under it in the same pass.
//!
//! Every record keeps its own cancellation token, and a token is never reused:
//! an invocation binds to the token of the grant it started under, so
//! re-granting cannot revive it.

use super::cancel::{Cancel, Token};
use super::registry::Registry;
use crate::Handle;
use crate::contract::config::Ring;
use crate::contract::perm::{Level, may_manage};

/// Who holds or issues a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Principal {
    /// The trusted host.
    Host,
    /// A Trigger instance, identified by its generation-scoped handle.
    Trigger(Handle),
}

/// Who issues a grant, with the Ring the kernel knows it by. The host has no
/// Ring: it is trusted and may issue root grants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grantor {
    pub principal: Principal,
    pub ring: Option<Ring>,
}

impl Grantor {
    pub fn host() -> Self {
        Self {
            principal: Principal::Host,
            ring: None,
        }
    }

    pub fn trigger(handle: Handle, ring: Ring) -> Self {
        Self {
            principal: Principal::Trigger(handle),
            ring: Some(ring),
        }
    }
}

/// Identity of one grant. Ids are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GrantId(u64);

impl GrantId {
    pub fn get(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for GrantId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// One issued grant. Records are never removed, only revoked.
#[derive(Clone, Debug)]
pub struct MacroGrant {
    pub id: GrantId,
    pub holder: Principal,
    pub macro_id: String,
    pub version: u32,
    pub level: Level,
    pub issuer: Principal,
    /// The management grant this one was issued under; `None` for a host root.
    pub upstream: Option<GrantId>,
    pub issued_at_us: u64,
    token: Token,
}

impl MacroGrant {
    pub fn is_live(&self) -> bool {
        !self.token.cancelled()
    }

    /// The revocation flag, shared with whoever holds a clone of it.
    pub fn token(&self) -> Token {
        self.token.clone()
    }

    /// Issued by the host itself, with nothing above it.
    pub fn is_root(&self) -> bool {
        self.issuer == Principal::Host && self.upstream.is_none()
    }
}

/// A grant with its provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantView {
    pub id: GrantId,
    pub holder: Principal,
    pub macro_id: String,
    pub version: u32,
    pub level: Level,
    pub issuer: Principal,
    pub root: bool,
    /// Immediate upstream first, the host root last.
    pub upstream: Vec<GrantId>,
    pub issued_at_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantDenied {
    /// A Trigger tried to authorize itself.
    SelfGrant,
    /// The host cannot hold a macro grant.
    HostHolder,
    /// The issuer's Ring may not manage the Ring of the macro.
    RingDirection { issuer: Ring, target: Ring },
    /// The issuer holds no live grant of the needed management level.
    NoManagement { needed: Level },
    /// The requested level is not below the issuer's own level.
    AboveIssuer,
    /// A live grant with the same holder, macro version and level exists.
    Duplicate,
    /// No grant has this id.
    UnknownGrant(GrantId),
    /// The grant was issued by somebody else, the host included.
    NotIssuer,
    /// The grant is already revoked.
    AlreadyRevoked(GrantId),
    /// The registry does not know this macro version.
    UnknownMacro { id: String, version: u32 },
}

impl std::fmt::Display for GrantDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SelfGrant => f.write_str("a Trigger cannot authorize itself"),
            Self::HostHolder => f.write_str("the host cannot hold a macro grant"),
            Self::RingDirection { issuer, target } => {
                write!(f, "Ring {issuer} may not manage Ring {target}")
            }
            Self::NoManagement { needed } => write!(f, "the issuer lacks {needed} on this macro version"),
            Self::AboveIssuer => f.write_str("the level is not below the issuer's own level"),
            Self::Duplicate => f.write_str("the same grant is already live"),
            Self::UnknownGrant(id) => write!(f, "unknown grant {id}"),
            Self::NotIssuer => f.write_str("the grant was issued by somebody else"),
            Self::AlreadyRevoked(id) => write!(f, "grant {id} is already revoked"),
            Self::UnknownMacro { id, version } => write!(f, "unknown macro {id} v{version}"),
        }
    }
}

impl std::error::Error for GrantDenied {}

/// Every grant the host and the Triggers have issued.
#[derive(Debug, Default)]
pub struct GrantStore {
    /// In issue order: a grant always follows the grant it was issued under.
    grants: Vec<MacroGrant>,
    next_id: u64,
}

impl GrantStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.grants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    pub fn get(&self, id: GrantId) -> Option<&MacroGrant> {
        self.grants.iter().find(|grant| grant.id == id)
    }

    /// Issue a grant on one macro version.
    ///
    /// The issuer is the host, or a Trigger that holds the management level
    /// above the requested one on the same macro version. A Trigger never
    /// authorizes itself, never grants at or above its own level and never
    /// grants against the Ring direction. The Ring the grant is checked
    /// against is read from the registry, never supplied by the caller. The
    /// host is trusted.
    #[expect(
        clippy::too_many_arguments,
        reason = "issuer, holder, macro id, version, level, registry and time are all part of one grant"
    )]
    pub fn grant(
        &mut self,
        issuer: Grantor,
        holder: Principal,
        macro_id: &str,
        version: u32,
        level: Level,
        registry: &Registry,
        at_us: u64,
    ) -> Result<GrantId, GrantDenied> {
        if !matches!(holder, Principal::Trigger(_)) {
            return Err(GrantDenied::HostHolder);
        }
        let Some(entry) = registry.get(macro_id, version) else {
            return Err(GrantDenied::UnknownMacro {
                id: macro_id.to_string(),
                version,
            });
        };
        let macro_ring = entry.def.ring;
        let mut upstream = None;
        if let Some(issuer_ring) = issuer.ring {
            if holder == issuer.principal {
                return Err(GrantDenied::SelfGrant);
            }
            if !may_manage(issuer_ring, macro_ring) {
                return Err(GrantDenied::RingDirection {
                    issuer: issuer_ring,
                    target: macro_ring,
                });
            }
            let Some(needed) = level.above() else {
                return Err(GrantDenied::AboveIssuer);
            };
            // The three levels are independent: `manage_manage` does not stand
            // in for `manage`.
            let Some(id) = self.holds(issuer.principal, macro_id, version, needed) else {
                return Err(GrantDenied::NoManagement { needed });
            };
            upstream = Some(id);
        }
        if self
            .live(holder, macro_id, version)
            .any(|grant| grant.level == level)
        {
            return Err(GrantDenied::Duplicate);
        }

        self.next_id = self.next_id.saturating_add(1);
        let id = GrantId(self.next_id);
        self.grants.push(MacroGrant {
            id,
            holder,
            macro_id: macro_id.to_string(),
            version,
            level,
            issuer: issuer.principal,
            upstream,
            issued_at_us: at_us,
            token: Token::fresh(),
        });
        Ok(id)
    }

    /// Revoke one grant and every grant that was issued under it. The host may
    /// revoke anything; a Trigger only what it issued itself, and only while
    /// it still holds the management level above it.
    ///
    /// Returns every grant this call revoked, in issue order.
    pub fn revoke(&mut self, issuer: Principal, id: GrantId) -> Result<Vec<GrantId>, GrantDenied> {
        let grant = self.get(id).ok_or(GrantDenied::UnknownGrant(id))?;
        if !grant.is_live() {
            return Err(GrantDenied::AlreadyRevoked(id));
        }
        if issuer != Principal::Host {
            if grant.issuer != issuer {
                return Err(GrantDenied::NotIssuer);
            }
            let needed = grant.level.above().ok_or(GrantDenied::AboveIssuer)?;
            if self
                .holds(issuer, &grant.macro_id, grant.version, needed)
                .is_none()
            {
                return Err(GrantDenied::NoManagement { needed });
            }
        }
        let doomed = self.closure_of(id);
        for id in &doomed {
            if let Some(grant) = self.grants.iter().find(|grant| grant.id == *id) {
                grant.token.cancel();
            }
        }
        Ok(doomed)
    }

    /// Take back every grant of one holder, whatever issued it. The host calls
    /// this when an instance is destroyed.
    pub fn revoke_holder(&mut self, holder: Principal) -> Vec<GrantId> {
        let mut doomed = Vec::new();
        for grant in &self.grants {
            if grant.is_live() && grant.holder == holder {
                grant.token.cancel();
                doomed.push(grant.id);
            }
        }
        if doomed.is_empty() {
            return doomed;
        }
        // Checkpoint restore validates that every upstream exists, but it
        // intentionally does not require records to be in issue order. Walk
        // the discovered closure until it stops growing so a descendant that
        // appears before its parent is still revoked. The normal issue-order
        // path completes in one pass, while restored or legacy orderings get
        // the same closure semantics as `revoke`.
        let mut cursor = 0;
        while cursor < doomed.len() {
            let parent = doomed[cursor];
            for grant in &self.grants {
                if grant.is_live() && grant.upstream == Some(parent) && !doomed.contains(&grant.id)
                {
                    grant.token.cancel();
                    doomed.push(grant.id);
                }
            }
            cursor += 1;
        }
        doomed
    }

    /// The first live `use` grant of the holder on this macro version.
    pub fn check_use(&self, holder: Principal, macro_id: &str, version: u32) -> Option<&MacroGrant> {
        self.live(holder, macro_id, version)
            .find(|grant| grant.level == Level::Use)
    }

    /// Whether the holder has any live grant on this macro version.
    pub fn any_live(&self, holder: Principal, macro_id: &str, version: u32) -> bool {
        self.live(holder, macro_id, version).next().is_some()
    }

    /// The first live grant of the holder on this macro version at exactly
    /// `level`.
    pub fn holds(
        &self,
        holder: Principal,
        macro_id: &str,
        version: u32,
        level: Level,
    ) -> Option<GrantId> {
        self.live(holder, macro_id, version)
            .find(|grant| grant.level == level)
            .map(|grant| grant.id)
    }

    /// Live grants of the holder on this macro version, in issue order.
    pub fn list(&self, holder: Principal, macro_id: &str, version: u32) -> Vec<GrantView> {
        self.live(holder, macro_id, version)
            .map(|grant| self.view_of(grant))
            .collect()
    }

    /// Live grants of the holder on every macro version without view cloning.
    pub fn live_of(&self, holder: Principal) -> impl Iterator<Item = &MacroGrant> {
        self.grants
            .iter()
            .filter(move |grant| grant.is_live() && grant.holder == holder)
    }

    /// Live grants of the holder on every macro version, in issue order.
    pub fn list_all(&self, holder: Principal) -> Vec<GrantView> {
        self.live_of(holder)
            .map(|grant| self.view_of(grant))
            .collect()
    }

    /// The provenance of one grant.
    pub fn view(&self, id: GrantId) -> Option<GrantView> {
        self.get(id).map(|grant| self.view_of(grant))
    }

    fn live(&self, holder: Principal, macro_id: &str, version: u32) -> impl Iterator<Item = &MacroGrant> {
        self.grants.iter().filter(move |grant| {
            grant.is_live() && grant.holder == holder && grant.macro_id == macro_id && grant.version == version
        })
    }

    fn view_of(&self, grant: &MacroGrant) -> GrantView {
        GrantView {
            id: grant.id,
            holder: grant.holder,
            macro_id: grant.macro_id.clone(),
            version: grant.version,
            level: grant.level,
            issuer: grant.issuer,
            root: grant.is_root(),
            upstream: self.chain(grant),
            issued_at_us: grant.issued_at_us,
        }
    }

    /// Upstream grants from the immediate parent to the host root.
    fn chain(&self, grant: &MacroGrant) -> Vec<GrantId> {
        let mut out = Vec::new();
        let mut next = grant.upstream;
        while let Some(id) = next {
            let Some(parent) = self.get(id) else {
                break;
            };
            if out.contains(&id) {
                break;
            }
            out.push(id);
            next = parent.upstream;
        }
        out
    }

    /// The grant and every live grant issued under it. Grants follow their
    /// upstream in issue order, so one forward pass finds the closure.
    fn closure_of(&self, id: GrantId) -> Vec<GrantId> {
        let mut doomed = vec![id];
        for grant in &self.grants {
            if grant.is_live()
                && grant.upstream.is_some_and(|parent| doomed.contains(&parent))
                && !doomed.contains(&grant.id)
            {
                doomed.push(grant.id);
            }
        }
        doomed
    }
}

impl GrantStore {
    /// P08 export of all macro grants, including revoked ones, with provenance.
    pub fn checkpoint_export(&self) -> crate::checkpoint::MacroGrantsCheckpoint {
        use super::registry::checkpoint_principal;
        crate::checkpoint::MacroGrantsCheckpoint {
            grants: self.grants.iter().map(|g| crate::checkpoint::MacroGrantCheckpoint {
                id: g.id.0, holder: checkpoint_principal(g.holder), macro_id: g.macro_id.clone(), version: g.version,
                level: g.level.as_str().to_owned(), issuer: checkpoint_principal(g.issuer), upstream: g.upstream.map(|u| u.0),
                issued_at_us: g.issued_at_us, revoked: !g.is_live(),
            }).collect(),
            next_id: self.next_id,
        }
    }
    /// Replace with a validated export. Revoked grants get a fresh cancelled
    /// token (never live again); live grants get a fresh live token. Nothing is
    /// installed if any row is malformed.
    pub fn restore_checkpoint(&mut self, cp: &crate::checkpoint::MacroGrantsCheckpoint) -> Result<(), String> {
        use super::registry::restore_checkpoint_principal;
        let mut grants = Vec::with_capacity(cp.grants.len());
        for g in &cp.grants {
            let holder = restore_checkpoint_principal(&g.holder)?;
            let issuer = restore_checkpoint_principal(&g.issuer)?;
            let level = Level::parse(&g.level).ok_or_else(|| format!("unknown macro grant level {}", g.level))?;
            if g.id == 0 || grants.iter().any(|old: &MacroGrant| old.id.0 == g.id) { return Err("invalid or duplicate macro grant id".to_owned()); }
            let token = Token::fresh(); if g.revoked { token.cancel(); }
            grants.push(MacroGrant { id: GrantId(g.id), holder, macro_id: g.macro_id.clone(), version: g.version, level, issuer, upstream: g.upstream.map(GrantId), issued_at_us: g.issued_at_us, token });
        }
        if grants.iter().any(|g| g.upstream.is_some_and(|up| !grants.iter().any(|other| other.id == up))) { return Err("checkpoint macro grant references missing upstream".to_owned()); }
        if grants.iter().any(|g| g.id.0 > cp.next_id) { return Err("checkpoint next macro grant id is behind existing grants".to_owned()); }
        self.grants = grants; self.next_id = cp.next_id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macros::def::{
        DataScope, EffectScope, MacroBudget, MacroDef, MacroLifetime, ReturnStep, RightsSpec, Step,
        StepBody, ValueTemplate, ValueType,
    };

    #[test]
    fn live_of_and_revoke_holder_cancel_downstream_closure() {
        let mut registry = Registry::new();
        let def = MacroDef {
            id: "m".to_owned(),
            version: 1,
            name: "m".to_owned(),
            description: String::new(),
            owner: "host".to_owned(),
            ring: Ring::Supervisor,
            params: Vec::new(),
            returns: ValueType::Text,
            required_rights: RightsSpec::default(),
            steps: vec![Step {
                id: "s".to_owned(),
                after: Vec::new(),
                output: None,
                rights: RightsSpec::default(),
                body: StepBody::Return(ReturnStep {
                    value: ValueTemplate::new(serde_json::json!("ok")),
                }),
            }],
            effects: EffectScope::default(),
            data_scope: DataScope::default(),
            lifetime: MacroLifetime::default(),
            budget: MacroBudget {
                max_steps: 4,
                ..MacroBudget::default()
            },
        };
        registry.publish(None, def, 1).unwrap();

        let h1 = Handle { kernel: 1, slot: 0, generation: 1 };
        let h2 = Handle { kernel: 1, slot: 1, generation: 1 };
        let mut store = GrantStore::new();
        let root_use = store
            .grant(Grantor::host(), Principal::Trigger(h1), "m", 1, Level::Use, &registry, 2)
            .unwrap();
        let _mgr = store
            .grant(Grantor::host(), Principal::Trigger(h1), "m", 1, Level::Manage, &registry, 3)
            .unwrap();
        let child = store
            .grant(
                Grantor::trigger(h1, Ring::Supervisor),
                Principal::Trigger(h2),
                "m",
                1,
                Level::Use,
                &registry,
                4,
            )
            .unwrap();
        assert_eq!(store.live_of(Principal::Trigger(h1)).count(), 2);
        let revoked = store.revoke_holder(Principal::Trigger(h1));
        assert!(revoked.contains(&root_use) && revoked.contains(&child));
        assert_eq!(store.live_of(Principal::Trigger(h1)).count(), 0);
        assert_eq!(store.live_of(Principal::Trigger(h2)).count(), 0);
    }

    #[test]
    fn revoke_holder_walks_descendants_when_checkpoint_grants_are_out_of_order() {
        let mut registry = Registry::new();
        let def = MacroDef {
            id: "m".to_owned(),
            version: 1,
            name: "m".to_owned(),
            description: String::new(),
            owner: "host".to_owned(),
            ring: Ring::Supervisor,
            params: Vec::new(),
            returns: ValueType::Text,
            required_rights: RightsSpec::default(),
            steps: vec![Step {
                id: "s".to_owned(),
                after: Vec::new(),
                output: None,
                rights: RightsSpec::default(),
                body: StepBody::Return(ReturnStep {
                    value: ValueTemplate::new(serde_json::json!("ok")),
                }),
            }],
            effects: EffectScope::default(),
            data_scope: DataScope::default(),
            lifetime: MacroLifetime::default(),
            budget: MacroBudget {
                max_steps: 4,
                ..MacroBudget::default()
            },
        };
        registry.publish(None, def, 1).unwrap();

        let h1 = Handle {
            kernel: 1,
            slot: 0,
            generation: 1,
        };
        let h2 = Handle {
            kernel: 1,
            slot: 1,
            generation: 1,
        };
        let h3 = Handle {
            kernel: 1,
            slot: 2,
            generation: 1,
        };
        let mut store = GrantStore::new();
        let root = store
            .grant(
                Grantor::host(),
                Principal::Trigger(h1),
                "m",
                1,
                Level::ManageManage,
                &registry,
                2,
            )
            .unwrap();
        let child = store
            .grant(
                Grantor::trigger(h1, Ring::Supervisor),
                Principal::Trigger(h2),
                "m",
                1,
                Level::Manage,
                &registry,
                3,
            )
            .unwrap();
        let grandchild = store
            .grant(
                Grantor::trigger(h2, Ring::Supervisor),
                Principal::Trigger(h3),
                "m",
                1,
                Level::Use,
                &registry,
                4,
            )
            .unwrap();

        let mut checkpoint = store.checkpoint_export();
        checkpoint.grants.reverse();
        let mut restored = GrantStore::new();
        restored.restore_checkpoint(&checkpoint).unwrap();

        let revoked = restored.revoke_holder(Principal::Trigger(h1));
        assert!(revoked.contains(&root));
        assert!(revoked.contains(&child));
        assert!(revoked.contains(&grandchild));
        assert!(!restored.get(grandchild).unwrap().is_live());
    }
}
