//! Permission storage: three levels, cascade revocation, provenance, Ring
//! direction, host ceilings and per-field read filtering.
//!
//! A permission object is a verb with an optional field path prefix. A grant
//! binds one holder to one target Trigger at one level. The host issues root
//! grants; a Trigger may only pass on what it manages, never to itself and
//! never against the Ring direction. Revoking a grant invalidates every grant
//! that was issued under it in the same pass, through a revocation flag the
//! record shares with whoever holds a clone of it.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::config::Ring;
use super::field::{FieldPath, NodeKind, classify, resolve_alias};

/// What a grant lets its holder do to its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    // Field verbs: the path prefix says which leaves.
    Read,
    Write,
    // Lifecycle verbs.
    Fire,
    Renew,
    Pause,
    Resume,
    Stop,
    Delete,
    Copy,
    New,
    Reincarnate,
    // Capability verbs: the kernel permission bits.
    Hid,
    Tts,
    Hud,
    Virtual,
    Commit,
    Revoke,
    Signal,
    Run,
    View,
    DelegateFrame,
}

impl Verb {
    pub const ALL: &'static [Self] = &[
        Self::Read,
        Self::Write,
        Self::Fire,
        Self::Renew,
        Self::Pause,
        Self::Resume,
        Self::Stop,
        Self::Delete,
        Self::Copy,
        Self::New,
        Self::Reincarnate,
        Self::Hid,
        Self::Tts,
        Self::Hud,
        Self::Virtual,
        Self::Commit,
        Self::Revoke,
        Self::Signal,
        Self::Run,
        Self::View,
        Self::DelegateFrame,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Fire => "fire",
            Self::Renew => "renew",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Stop => "stop",
            Self::Delete => "delete",
            Self::Copy => "copy",
            Self::New => "new",
            Self::Reincarnate => "reincarnate",
            Self::Hid => "hid",
            Self::Tts => "tts",
            Self::Hud => "hud",
            Self::Virtual => "virtual",
            Self::Commit => "commit",
            Self::Revoke => "revoke",
            Self::Signal => "signal",
            Self::Run => "run",
            Self::View => "view",
            Self::DelegateFrame => "delegate_frame",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|verb| verb.as_str() == text)
    }

    /// Only the two field verbs take a path prefix.
    pub fn takes_path(self) -> bool {
        matches!(self, Self::Read | Self::Write)
    }

    /// The kernel permission bits, as opposed to field and lifecycle verbs.
    pub fn is_capability(self) -> bool {
        matches!(
            self,
            Self::Hid
                | Self::Tts
                | Self::Hud
                | Self::Virtual
                | Self::Commit
                | Self::Revoke
                | Self::Signal
                | Self::Run
                | Self::View
                | Self::DelegateFrame
        )
    }
}

impl fmt::Display for Verb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How far a grant reaches. The three levels are independent: managing a
/// right never includes exercising it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Exercise the right.
    Use,
    /// Grant and revoke the `use` grants the holder issued itself.
    Manage,
    /// Grant and revoke `manage`. Only the host issues it.
    ManageManage,
}

impl Level {
    pub const ALL: &'static [Self] = &[Self::Use, Self::Manage, Self::ManageManage];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Use => "use",
            Self::Manage => "manage",
            Self::ManageManage => "manage_manage",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|level| level.as_str() == text)
    }

    /// The level an issuer must hold on the same target and right to issue
    /// this one: `use` needs `manage`, `manage` needs `manage_manage`, and
    /// `manage_manage` has no issuer but the host.
    pub fn above(self) -> Option<Self> {
        match self {
            Self::Use => Some(Self::Manage),
            Self::Manage => Some(Self::ManageManage),
            Self::ManageManage => None,
        }
    }

    /// How `tg` spells the level after the right: nothing, `@` or `@@`.
    pub fn mark(self) -> &'static str {
        match self {
            Self::Use => "",
            Self::Manage => "@",
            Self::ManageManage => "@@",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RightError {
    UnknownVerb(String),
    BadPath(String),
    UnknownField(String),
    /// Only `read` and `write` take a path prefix.
    PathNotAllowed(Verb),
}

impl fmt::Display for RightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownVerb(verb) => write!(f, "unknown permission verb `{verb}`"),
            Self::BadPath(detail) => write!(f, "bad path prefix: {detail}"),
            Self::UnknownField(path) => write!(f, "unknown field `{path}`"),
            Self::PathNotAllowed(verb) => write!(f, "`{verb}` takes no path prefix"),
        }
    }
}

impl std::error::Error for RightError {}

/// A permission object: a verb, with a field path prefix for `read` and
/// `write`. A prefix covers its sub-paths; no prefix covers the whole target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Right {
    pub verb: Verb,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<FieldPath>,
}

impl Right {
    /// A right on the whole target.
    pub fn whole(verb: Verb) -> Self {
        Self { verb, path: None }
    }

    pub fn read(path: FieldPath) -> Self {
        Self { verb: Verb::Read, path: Some(path) }
    }

    pub fn write(path: FieldPath) -> Self {
        Self { verb: Verb::Write, path: Some(path) }
    }

    /// `verb[:path]`, or one of the eight short names of the field registry,
    /// which stand for `write:<prefix>`.
    pub fn parse(text: &str) -> Result<Self, RightError> {
        let text = text.trim();
        let (verb_text, path_text) = match text.split_once(':') {
            Some((verb, path)) => (verb, Some(path)),
            None => (text, None),
        };
        // A short name stands for `write:<prefix>` as a whole.
        if path_text.is_none()
            && let Some(path) = resolve_alias(text)
        {
            return Ok(Self { verb: Verb::Write, path: Some(path) });
        }
        let verb = Verb::parse(verb_text).ok_or_else(|| RightError::UnknownVerb(verb_text.to_string()))?;
        match path_text {
            None => Ok(Self { verb, path: None }),
            Some(path_text) => {
                if !verb.takes_path() {
                    return Err(RightError::PathNotAllowed(verb));
                }
                let path = FieldPath::parse(path_text).map_err(|e| RightError::BadPath(e.to_string()))?;
                if matches!(classify(&path), NodeKind::Unknown) {
                    return Err(RightError::UnknownField(path.to_string()));
                }
                Ok(Self { verb, path: Some(path) })
            }
        }
    }

    /// Whether a grant of this right authorizes `verb` + `path`: the same
    /// verb, and a prefix that covers the other path.
    pub fn covers_parts(&self, verb: Verb, path: Option<&FieldPath>) -> bool {
        self.verb == verb
            && match (&self.path, path) {
                (None, _) => true,
                (Some(prefix), Some(path)) => prefix.covers(path),
                (Some(_), None) => false,
            }
    }

    /// Whether a grant of this right authorizes `other`: the same verb, and a
    /// prefix that covers the other path.
    pub fn covers(&self, other: &Self) -> bool {
        self.covers_parts(other.verb, other.path.as_ref())
    }
}

impl fmt::Display for Right {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{}:{path}", self.verb),
            None => f.write_str(self.verb.as_str()),
        }
    }
}

/// Who holds or issues a grant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Principal {
    /// The trusted host.
    Host,
    /// A Trigger instance, named `T<n>` or `T<n>.<g>`.
    Trigger(String),
}

impl Principal {
    pub fn trigger(id: impl Into<String>) -> Self {
        Self::Trigger(id.into())
    }

    pub fn as_trigger(&self) -> Option<&str> {
        match self {
            Self::Host => None,
            Self::Trigger(id) => Some(id),
        }
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host => f.write_str("host"),
            Self::Trigger(id) => f.write_str(id),
        }
    }
}

/// Identity of a grant inside one store. Never reused: a new grant after a
/// revocation is a new id, so nothing revives the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GrantId(u64);

impl GrantId {
    pub fn get(self) -> u64 {
        self.0
    }

    /// Rebuild a grant identity from a validated durable checkpoint record.
    /// Grant id 0 is never a valid identity.
    pub fn from_raw(value: u64) -> Option<Self> { (value > 0).then_some(Self(value)) }
}

impl fmt::Display for GrantId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// The revocation flag of one grant, shared with every clone of it. The store
/// flips it; a consumer that kept a clone sees the revocation at once.
#[derive(Debug, Clone, Default)]
pub struct Revocation(Arc<AtomicBool>);

impl Revocation {
    pub fn is_revoked(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Returns whether this call is the one that revoked the grant.
    fn revoke(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

/// One issued grant. Records are never removed, only revoked.
#[derive(Debug, Clone)]
pub struct Grant {
    pub id: GrantId,
    pub holder: Principal,
    pub target: String,
    pub right: Right,
    pub level: Level,
    pub issuer: Principal,
    /// The management grant this one was issued under; `None` for a host root.
    pub upstream: Option<GrantId>,
    pub issued_at_us: u64,
    revocation: Revocation,
}

impl Grant {
    pub fn revocation(&self) -> Revocation {
        self.revocation.clone()
    }

    pub fn is_live(&self) -> bool {
        !self.revocation.is_revoked()
    }

    /// Issued by the host itself, with nothing above it.
    pub fn is_root(&self) -> bool {
        self.issuer == Principal::Host && self.upstream.is_none()
    }
}

/// A grant with its provenance: who issued it, whether it is a host root,
/// the chain of upstream grants and when it was issued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GrantView {
    pub id: GrantId,
    pub holder: Principal,
    pub target: String,
    pub right: Right,
    pub level: Level,
    pub issuer: Principal,
    pub root: bool,
    /// Immediate upstream first, the host root last.
    pub upstream: Vec<GrantId>,
    pub issued_at_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Denied {
    /// The directory does not know this Trigger.
    UnknownTrigger(String),
    /// A model tried to authorize itself.
    SelfGrant,
    /// The issuer's Ring may not manage the target's Ring.
    RingDirection { issuer: Ring, target: Ring },
    /// The issuer holds no live grant of the needed management level.
    NoManagement { needed: Level },
    /// The requested level is not below the issuer's own level.
    AboveIssuer,
    /// The host capped what this holder may hold on this target and right.
    AboveCeiling { ceiling: Level },
    /// A live grant with the same holder, target, right and level exists.
    Duplicate,
    /// No grant has this id.
    UnknownGrant(GrantId),
    /// The grant was issued by somebody else, the host included.
    NotIssuer,
    /// The grant is already revoked.
    AlreadyRevoked(GrantId),
    /// A derived grant would exceed the grant it derives from.
    ExceedsUpstream,
}

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTrigger(id) => write!(f, "unknown Trigger {id}"),
            Self::SelfGrant => f.write_str("a Trigger cannot authorize itself"),
            Self::RingDirection { issuer, target } => {
                write!(f, "Ring {issuer} may not manage Ring {target}")
            }
            Self::NoManagement { needed } => write!(f, "the issuer lacks {needed} on this right"),
            Self::AboveIssuer => f.write_str("the level is not below the issuer's own level"),
            Self::AboveCeiling { ceiling } => write!(f, "the host caps this holder at {ceiling}"),
            Self::Duplicate => f.write_str("the same grant is already live"),
            Self::UnknownGrant(id) => write!(f, "unknown grant {id}"),
            Self::NotIssuer => f.write_str("the grant was issued by somebody else"),
            Self::AlreadyRevoked(id) => write!(f, "grant {id} is already revoked"),
            Self::ExceedsUpstream => {
                f.write_str("the grant is wider than the grant it derives from")
            }
        }
    }
}

impl std::error::Error for Denied {}

/// One grant of a batch the host issues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seed {
    /// A host root: nothing above it.
    Root {
        holder: Principal,
        target: String,
        right: Right,
        level: Level,
    },
    /// Issued by the host, but tied to an existing live grant: it may not
    /// exceed that grant, and it is revoked with it.
    Derived {
        holder: Principal,
        target: String,
        right: Right,
        level: Level,
        upstream: GrantId,
    },
}

/// What the store needs to know about the Triggers it is asked about.
pub trait Rings {
    /// Ring of a live Trigger; `None` when it does not exist.
    fn ring(&self, trigger: &str) -> Option<Ring>;
}

/// Position of a Ring in the management order: 0 for Ring 0 (`system`),
/// 1 for Ring 1 (`supervisor`), 2 for Ring 2 (`reactor`).
pub fn ring_rank(ring: Ring) -> u8 {
    match ring {
        Ring::System => 0,
        Ring::Supervisor => 1,
        Ring::Reactor => 2,
    }
}

/// Ring 0 manages all three Rings, Ring 1 manages Ring 1 and Ring 2, Ring 2
/// manages Ring 2 only.
pub fn may_manage(issuer: Ring, target: Ring) -> bool {
    ring_rank(issuer) <= ring_rank(target)
}

/// Whether a Trigger of the `operator` Ring may create an instance of the
/// `child` Ring: nobody raises a Ring above its own.
pub fn may_create(operator: Ring, child: Ring) -> bool {
    ring_rank(child) >= ring_rank(operator)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ceiling {
    holder: Principal,
    target: String,
    right: Right,
    level: Level,
}

/// Every grant the host and the Triggers have issued.
#[derive(Debug, Default)]
pub struct PermStore {
    /// In issue order: a grant always follows the grant it was issued under.
    grants: Vec<Grant>,
    index: HashMap<GrantId, usize>,
    ceilings: Vec<Ceiling>,
    next_id: u64,
}

/// A copy of a whole store, taken so that a caller can put it back.
#[derive(Debug, Clone)]
pub struct PermSnapshot {
    grants: Vec<Grant>,
    revoked: Vec<bool>,
    index: HashMap<GrantId, usize>,
    ceilings: Vec<Ceiling>,
    next_id: u64,
}

impl PermStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of every grant with its revocation flag, the ceilings and the id
    /// counter. Restoring it makes the store exactly what it was.
    pub fn snapshot(&self) -> PermSnapshot {
        PermSnapshot {
            grants: self.grants.clone(),
            revoked: self
                .grants
                .iter()
                .map(|grant| grant.revocation.is_revoked())
                .collect(),
            index: self.index.clone(),
            ceilings: self.ceilings.clone(),
            next_id: self.next_id,
        }
    }

    /// Put back a snapshot taken from this store: every grant returns with its
    /// id, its issuer and its revocation flag as they were, and the id counter
    /// returns with them. The flags are shared with the clones that were handed
    /// out, so a grant revoked after the snapshot is live again for every
    /// holder of a clone.
    pub fn restore(&mut self, snapshot: PermSnapshot) {
        let PermSnapshot {
            grants,
            revoked,
            index,
            ceilings,
            next_id,
        } = snapshot;
        for (grant, flag) in grants.iter().zip(revoked) {
            grant.revocation.0.store(flag, Ordering::Release);
        }
        self.grants = grants;
        self.index = index;
        self.ceilings = ceilings;
        self.next_id = next_id;
    }

    pub fn len(&self) -> usize {
        self.grants.len()
    }

    pub fn is_empty(&self) -> bool {
        self.grants.is_empty()
    }

    pub fn get(&self, id: GrantId) -> Option<&Grant> {
        self.index.get(&id).map(|&i| &self.grants[i])
    }

    pub fn is_live(&self, id: GrantId) -> bool {
        self.get(id).is_some_and(Grant::is_live)
    }

    /// Issue a grant.
    ///
    /// The issuer is the host, or a Trigger that holds the management level
    /// above the requested one on the same target and right. A Trigger never
    /// authorizes itself, never grants at or above its own level, never
    /// grants against the Ring direction and never above the host's ceiling
    /// for this holder, target and right. The host is trusted: its own root
    /// grants are checked neither against the directory nor against the
    /// ceilings it sets.
    #[expect(clippy::too_many_arguments, reason = "issuer, holder, target, right, level, time, directory")]
    pub fn grant<R: Rings + ?Sized>(
        &mut self,
        issuer: Principal,
        holder: Principal,
        target: impl Into<String>,
        right: Right,
        level: Level,
        at_us: u64,
        rings: &R,
    ) -> Result<GrantId, Denied> {
        let target = target.into();
        let Principal::Trigger(holder_id) = &holder else {
            return Err(Denied::UnknownTrigger("host".to_string()));
        };
        let mut upstream = None;
        if let Principal::Trigger(issuer_id) = &issuer {
            if holder == issuer {
                return Err(Denied::SelfGrant);
            }
            let issuer_ring = rings
                .ring(issuer_id)
                .ok_or_else(|| Denied::UnknownTrigger(issuer_id.clone()))?;
            let target_ring = rings
                .ring(&target)
                .ok_or_else(|| Denied::UnknownTrigger(target.clone()))?;
            if !may_manage(issuer_ring, target_ring) {
                return Err(Denied::RingDirection { issuer: issuer_ring, target: target_ring });
            }
            if rings.ring(holder_id).is_none() {
                return Err(Denied::UnknownTrigger(holder_id.clone()));
            }
            let Some(needed) = level.above() else {
                return Err(Denied::AboveIssuer);
            };
            match self.own_level(&issuer, &target, &right) {
                None => return Err(Denied::NoManagement { needed }),
                Some((own, _)) if own <= level => return Err(Denied::AboveIssuer),
                Some(_) => {}
            }
            // The three levels are independent: manage_manage does not
            // stand in for manage.
            let Some(id) = self.holds(&issuer, &target, &right, needed) else {
                return Err(Denied::NoManagement { needed });
            };
            upstream = Some(id);
            if let Some(ceiling) = self.ceiling(&holder, &target, &right)
                && level > ceiling
            {
                return Err(Denied::AboveCeiling { ceiling });
            }
        }
        if self
            .live(&holder, &target)
            .any(|grant| grant.right == right && grant.level == level)
        {
            return Err(Denied::Duplicate);
        }

        self.next_id += 1;
        let id = GrantId(self.next_id);
        self.index.insert(id, self.grants.len());
        self.grants.push(Grant {
            id,
            holder,
            target,
            right,
            level,
            issuer,
            upstream,
            issued_at_us: at_us,
            revocation: Revocation::default(),
        });
        Ok(id)
    }

    /// Issue a batch of host grants, all or nothing.
    ///
    /// Every seed is checked against the store and against the other seeds
    /// before the first one is written: the holder is a Trigger, no live or
    /// planned grant has the same holder, target, right and level, and a
    /// derived grant has a live upstream that covers it. A refused batch
    /// leaves the store exactly as it was.
    pub fn grant_batch(&mut self, seeds: Vec<Seed>, at_us: u64) -> Result<Vec<GrantId>, Denied> {
        type Planned = (Principal, String, Right, Level, Option<GrantId>);
        let mut planned: Vec<Planned> = Vec::with_capacity(seeds.len());
        for seed in seeds {
            let (holder, target, right, level, upstream) = match seed {
                Seed::Root { holder, target, right, level } => (holder, target, right, level, None),
                Seed::Derived { holder, target, right, level, upstream } => {
                    (holder, target, right, level, Some(upstream))
                }
            };
            if !matches!(holder, Principal::Trigger(_)) {
                return Err(Denied::UnknownTrigger("host".to_string()));
            }
            if let Some(upstream) = upstream {
                let parent = self.get(upstream).ok_or(Denied::UnknownGrant(upstream))?;
                if !parent.is_live() {
                    return Err(Denied::AlreadyRevoked(upstream));
                }
                if !parent.right.covers(&right) || parent.level < level {
                    return Err(Denied::ExceedsUpstream);
                }
            }
            let same = |other: &Planned| {
                other.0 == holder && other.1 == target && other.2 == right && other.3 == level
            };
            let duplicate = planned.iter().any(same)
                || self.grants.iter().any(|grant| {
                    grant.is_live()
                        && grant.holder == holder
                        && grant.target == target
                        && grant.right == right
                        && grant.level == level
                });
            if duplicate {
                return Err(Denied::Duplicate);
            }
            planned.push((holder, target, right, level, upstream));
        }

        let mut ids = Vec::with_capacity(planned.len());
        for (holder, target, right, level, upstream) in planned {
            self.next_id += 1;
            let id = GrantId(self.next_id);
            self.index.insert(id, self.grants.len());
            self.grants.push(Grant {
                id,
                holder,
                target,
                right,
                level,
                issuer: Principal::Host,
                upstream,
                issued_at_us: at_us,
                revocation: Revocation::default(),
            });
            ids.push(id);
        }
        Ok(ids)
    }

    /// Revoke one grant and every grant that was issued under it. The host
    /// may revoke anything; a Trigger only what it issued itself, and only
    /// while it still holds the management level above it.
    ///
    /// Returns every grant this call revoked, in issue order.
    pub fn revoke(&mut self, issuer: &Principal, id: GrantId) -> Result<Vec<GrantId>, Denied> {
        let grant = self.get(id).ok_or(Denied::UnknownGrant(id))?;
        if !grant.is_live() {
            return Err(Denied::AlreadyRevoked(id));
        }
        if issuer != &Principal::Host {
            if &grant.issuer != issuer {
                return Err(Denied::NotIssuer);
            }
            let needed = grant.level.above().ok_or(Denied::AboveIssuer)?;
            if self.holds(issuer, &grant.target, &grant.right, needed).is_none() {
                return Err(Denied::NoManagement { needed });
            }
        }
        let doomed = self.closure_of(id);
        for id in &doomed {
            self.grants[self.index[id]].revocation.revoke();
        }
        Ok(doomed)
    }

    /// Every grant in which the Trigger is the holder or the target, with
    /// everything issued under those grants. Used when an instance is deleted.
    pub fn revoke_all_for(&mut self, trigger: &str) -> Vec<GrantId> {
        let mut doomed: Vec<GrantId> = Vec::new();
        for grant in &self.grants {
            if !grant.is_live() {
                continue;
            }
            let direct = grant.holder.as_trigger() == Some(trigger) || grant.target == trigger;
            let dependent = grant.upstream.is_some_and(|parent| doomed.contains(&parent));
            if direct || dependent {
                doomed.push(grant.id);
            }
        }
        for id in &doomed {
            self.grants[self.index[id]].revocation.revoke();
        }
        doomed
    }

    /// The first live `use` grant of the holder on the target that covers the
    /// right. Managing a right does not exercise it.
    pub fn check(&self, holder: &Principal, target: &str, right: &Right) -> Option<GrantId> {
        self.live(holder, target)
            .find(|grant| grant.level == Level::Use && grant.right.covers(right))
            .map(|grant| grant.id)
    }

    /// Initial grants only. A withdrawn use right is part of the history
    /// of this generation. Authorization still requires a live grant.
    pub(crate) fn never_granted_use(&self, holder: &Principal, target: &str, right: &Right) -> bool {
        !self.grants.iter().any(|grant| {
            &grant.holder == holder
                && grant.target == target
                && grant.level == Level::Use
                && grant.right.covers(right)
        })
    }

    /// The first live grant of the holder on the target at exactly `level`
    /// that covers the right.
    pub fn holds(
        &self,
        holder: &Principal,
        target: &str,
        right: &Right,
        level: Level,
    ) -> Option<GrantId> {
        self.live(holder, target)
            .find(|grant| grant.level == level && grant.right.covers(right))
            .map(|grant| grant.id)
    }

    /// The highest level the holder holds on the target for the right, with
    /// the grant that carries it.
    pub fn own_level(
        &self,
        holder: &Principal,
        target: &str,
        right: &Right,
    ) -> Option<(Level, GrantId)> {
        self.live(holder, target)
            .filter(|grant| grant.right.covers(right))
            .max_by_key(|grant| grant.level)
            .map(|grant| (grant.level, grant.id))
    }

    /// Live grants of the holder on the target, in issue order.
    pub fn list(&self, holder: &Principal, target: &str) -> Vec<GrantView> {
        self.live(holder, target).map(|g| self.view_of(g)).collect()
    }

    /// Live grants of the holder on every target, in issue order.
    pub fn list_all(&self, holder: &Principal) -> Vec<GrantView> {
        self.grants
            .iter()
            .filter(|grant| grant.is_live() && &grant.holder == holder)
            .map(|grant| self.view_of(grant))
            .collect()
    }

    /// Live grants the issuer issued to the holder on the target, in issue
    /// order: what the issuer may take back.
    pub fn issued_by(
        &self,
        issuer: &Principal,
        holder: &Principal,
        target: &str,
    ) -> Vec<GrantView> {
        self.grants
            .iter()
            .filter(|grant| {
                grant.is_live()
                    && &grant.issuer == issuer
                    && &grant.holder == holder
                    && grant.target == target
            })
            .map(|grant| self.view_of(grant))
            .collect()
    }

    /// Every live `use` grant on the target that covers the right: who can
    /// exercise it, and where that grant came from.
    pub fn who_can(&self, target: &str, right: &Right) -> Vec<GrantView> {
        self.grants
            .iter()
            .filter(|grant| {
                grant.is_live()
                    && grant.target == target
                    && grant.level == Level::Use
                    && grant.right.covers(right)
            })
            .map(|grant| self.view_of(grant))
            .collect()
    }

    /// The paths the holder may read on the target, in the order given.
    pub fn visible_fields(
        &self,
        holder: &Principal,
        target: &str,
        all_paths: &[FieldPath],
    ) -> Vec<FieldPath> {
        let mut read_prefixes: Vec<&FieldPath> = Vec::new();
        for grant in self.live(holder, target) {
            if grant.level == Level::Use && grant.right.verb == Verb::Read {
                match &grant.right.path {
                    None => return all_paths.to_vec(),
                    Some(prefix) => read_prefixes.push(prefix),
                }
            }
        }
        if read_prefixes.is_empty() {
            return Vec::new();
        }
        all_paths
            .iter()
            .filter(|path| read_prefixes.iter().any(|prefix| prefix.covers(path)))
            .cloned()
            .collect()
    }

    /// The provenance of one grant.
    pub fn view(&self, id: GrantId) -> Option<GrantView> {
        self.get(id).map(|grant| self.view_of(grant))
    }

    /// Distinct targets of the holder's live grants, in issue order.
    pub fn targets_of(&self, holder: &Principal) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for grant in &self.grants {
            if grant.is_live() && &grant.holder == holder && !out.contains(&grant.target) {
                out.push(grant.target.clone());
            }
        }
        out
    }

    /// Whether any live grant names this Trigger as its target.
    pub fn has_target(&self, target: &str) -> bool {
        self.grants
            .iter()
            .any(|grant| grant.is_live() && grant.target == target)
    }

    /// Cap what the holder may ever hold on this target and right. `None`
    /// lifts the cap. A more specific prefix overrides a broader one. Only
    /// the host calls this; grants the host issues itself are not capped.
    pub fn set_ceiling(
        &mut self,
        holder: Principal,
        target: impl Into<String>,
        right: Right,
        level: Option<Level>,
    ) {
        let target = target.into();
        self.ceilings
            .retain(|c| !(c.holder == holder && c.target == target && c.right == right));
        if let Some(level) = level {
            self.ceilings.push(Ceiling { holder, target, right, level });
        }
    }

    /// The cap that applies to a grant of `right` to the holder on the
    /// target: the most specific ceiling entry that covers it.
    pub fn ceiling(&self, holder: &Principal, target: &str, right: &Right) -> Option<Level> {
        self.ceilings
            .iter()
            .filter(|c| {
                c.holder == *holder
                    && c.target == target
                    && c.right.verb == right.verb
                    && match (&c.right.path, &right.path) {
                        (None, _) => true,
                        (Some(prefix), Some(path)) => prefix.covers(path),
                        (Some(_), None) => false,
                    }
            })
            .max_by_key(|c| c.right.path.as_ref().map_or(0, FieldPath::len))
            .map(|c| c.level)
    }

    fn live<'a>(
        &'a self,
        holder: &'a Principal,
        target: &'a str,
    ) -> impl Iterator<Item = &'a Grant> {
        self.grants
            .iter()
            .filter(move |grant| grant.is_live() && &grant.holder == holder && grant.target == target)
    }

    fn view_of(&self, grant: &Grant) -> GrantView {
        GrantView {
            id: grant.id,
            holder: grant.holder.clone(),
            target: grant.target.clone(),
            right: grant.right.clone(),
            level: grant.level,
            issuer: grant.issuer.clone(),
            root: grant.is_root(),
            upstream: self.chain(grant),
            issued_at_us: grant.issued_at_us,
        }
    }

    /// Upstream grants from the immediate parent to the host root.
    fn chain(&self, grant: &Grant) -> Vec<GrantId> {
        let mut out = Vec::new();
        let mut next = grant.upstream;
        while let Some(id) = next {
            let Some(parent) = self.get(id) else { break };
            if out.contains(&id) {
                break;
            }
            out.push(id);
            next = parent.upstream;
        }
        out
    }

    /// The grant and every live grant issued under it. Grants follow their
    /// upstream in issue order, so one forward pass from `id` finds the closure.
    fn closure_of(&self, id: GrantId) -> Vec<GrantId> {
        let mut doomed = vec![id];
        let start = self.index.get(&id).map_or(0, |&pos| pos + 1);
        for grant in &self.grants[start..] {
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

// --- P08 controlled permission-graph export/restore ---
fn checkpoint_principal(p: &Principal) -> String { match p { Principal::Host => "H".to_owned(), Principal::Trigger(id) => format!("T:{id}") } }
fn restore_principal(s: &str) -> Result<Principal, String> {
    if s == "H" { Ok(Principal::Host) } else if let Some(id) = s.strip_prefix("T:") { Ok(Principal::Trigger(id.to_owned())) } else { Err(format!("unknown checkpoint principal {s}")) }
}
impl PermStore {
    /// Export every grant (including revoked tombstones so a later snapshot/restore
    /// or grant-ID reuse cannot make a revocation live), ceilings and next id.
    pub fn checkpoint_export(&self) -> crate::checkpoint::PermCheckpoint {
        crate::checkpoint::PermCheckpoint {
            grants: self.grants.iter().map(|g| crate::checkpoint::PermGrantCheckpoint {
                id: g.id.0, holder: checkpoint_principal(&g.holder), target: g.target.clone(),
                right: serde_json::to_value(&g.right).expect("right is plain data"), level: g.level.as_str().to_owned(),
                issuer: checkpoint_principal(&g.issuer), upstream: g.upstream.map(|u| u.0), issued_at_us: g.issued_at_us,
                revoked: g.revocation.is_revoked(),
            }).collect(),
            ceilings: self.ceilings.iter().map(|c| crate::checkpoint::PermCeilingCheckpoint {
                holder: checkpoint_principal(&c.holder), target: c.target.clone(), right: serde_json::to_value(&c.right).expect("right is plain data"), level: c.level.as_str().to_owned(),
            }).collect(),
            next_id: self.next_id,
        }
    }
    /// Replace the store with a validated export. Revoked grants keep their
    /// revoked flags; a malformed/unknown grant fails the whole restore (nothing
    /// is partially installed).
    pub fn restore_checkpoint(&mut self, cp: &crate::checkpoint::PermCheckpoint) -> Result<(), String> {
        let mut grants = Vec::with_capacity(cp.grants.len());
        let mut index = HashMap::new();
        for g in &cp.grants {
            let holder = restore_principal(&g.holder)?; let issuer = restore_principal(&g.issuer)?;
            let right: Right = serde_json::from_value(g.right.clone()).map_err(|e| format!("invalid grant right: {e}"))?;
            let level = Level::parse(&g.level).ok_or_else(|| format!("unknown grant level {}", g.level))?;
            if g.id == 0 { return Err("checkpoint grant id 0".to_owned()); }
            let id = GrantId(g.id);
            if index.insert(id, grants.len()).is_some() { return Err(format!("duplicate checkpoint grant id {}", g.id)); }
            let revocation = Revocation::default();
            revocation.0.store(g.revoked, Ordering::Release);
            grants.push(Grant { id, holder, target: g.target.clone(), right, level, issuer, upstream: g.upstream.map(GrantId), issued_at_us: g.issued_at_us, revocation });
        }
        for g in &grants { if let Some(up) = g.upstream && !index.contains_key(&up) { return Err("checkpoint grant references missing upstream".to_owned()); } }
        let mut ceilings = Vec::with_capacity(cp.ceilings.len());
        for c in &cp.ceilings {
            ceilings.push(Ceiling { holder: restore_principal(&c.holder)?, target: c.target.clone(), right: serde_json::from_value(c.right.clone()).map_err(|e| format!("invalid ceiling right: {e}"))?, level: Level::parse(&c.level).ok_or_else(|| format!("unknown ceiling level {}", c.level))? });
        }
        if grants.iter().any(|g| g.id.0 > cp.next_id) { return Err("checkpoint next grant id is behind existing grants".to_owned()); }
        self.grants = grants; self.index = index; self.ceilings = ceilings; self.next_id = cp.next_id;
        Ok(())
    }
}
