//! Configuration change events.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::sync::Arc;

use super::config::TriggerConfig;
use super::delta::{FieldChange, leaves_of};
use super::field::FieldPath;
use super::version::{ConfigVersion, Snapshot};

/// What happened to the instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigEventKind {
    Created,
    Edited,
    Retargeted,
    Paused,
    Resumed,
    Stopped,
    Deleted,
    Expired,
    Exhausted,
    Revoked,
}

impl ConfigEventKind {
    pub const ALL: &'static [Self] = &[
        Self::Created,
        Self::Edited,
        Self::Retargeted,
        Self::Paused,
        Self::Resumed,
        Self::Stopped,
        Self::Deleted,
        Self::Expired,
        Self::Exhausted,
        Self::Revoked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Edited => "edited",
            Self::Retargeted => "retargeted",
            Self::Paused => "paused",
            Self::Resumed => "resumed",
            Self::Stopped => "stopped",
            Self::Deleted => "deleted",
            Self::Expired => "expired",
            Self::Exhausted => "exhausted",
            Self::Revoked => "revoked",
        }
    }
}

/// Who caused the event.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    /// The trusted host.
    Host,
    /// The scheduler itself, for expiry and exhaustion.
    System,
    /// A Trigger instance, named `T<n>` or `T<n>.<g>`.
    Trigger(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventError {
    /// `lifecycle.enabled` did not flip in the expected direction.
    NotToggled,
}

pub(crate) fn serialize_config<S: Serializer>(
    value: &Option<Arc<TriggerConfig>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.as_deref().serialize(serializer)
}

pub(crate) fn deserialize_config<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Arc<TriggerConfig>>, D::Error> {
    Ok(Option::<TriggerConfig>::deserialize(deserializer)?.map(Arc::new))
}

pub(crate) fn serialize_arc<S: Serializer>(
    value: &Arc<TriggerConfig>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.as_ref().serialize(serializer)
}

/// One observable change of an instance: who, when, and what differed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigEvent {
    pub kind: ConfigEventKind,
    pub at_us: u64,
    pub by: Actor,
    /// Configuration version after the event.
    pub version: ConfigVersion,
    #[serde(
        default,
        serialize_with = "serialize_config",
        deserialize_with = "deserialize_config"
    )]
    pub before: Option<Arc<TriggerConfig>>,
    #[serde(
        default,
        serialize_with = "serialize_config",
        deserialize_with = "deserialize_config"
    )]
    pub after: Option<Arc<TriggerConfig>>,
    /// Every leaf the delta named, with its value before and after.
    pub changes: Vec<FieldChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ConfigEvent {
    fn lifecycle(
        kind: ConfigEventKind,
        snapshot: &Snapshot,
        at_us: u64,
        by: Actor,
        note: Option<String>,
    ) -> Self {
        Self {
            kind,
            at_us,
            by,
            version: snapshot.version,
            before: Some(snapshot.config.clone()),
            after: Some(snapshot.config.clone()),
            changes: Vec::new(),
            note,
        }
    }

    /// A new instance: the difference is the whole tree.
    pub fn created(snapshot: &Snapshot) -> Self {
        let changes = leaves_of(&snapshot.config.to_value())
            .into_iter()
            .map(|(path, after)| FieldChange {
                path,
                before: None,
                after,
            })
            .collect();
        Self {
            kind: ConfigEventKind::Created,
            at_us: snapshot.at_us,
            by: snapshot.by.clone(),
            version: snapshot.version,
            before: None,
            after: Some(snapshot.config.clone()),
            changes,
            note: None,
        }
    }

    /// A successful delta. It is `retargeted` when the prefix anchor is the
    /// only leaf that differs.
    pub fn edited(before: &Snapshot, after: &Snapshot, changes: Vec<FieldChange>) -> Self {
        let anchor = FieldPath::parse("context.anchor").expect("registry path is canonical");
        let differing: Vec<&FieldChange> = changes.iter().filter(|c| c.changed()).collect();
        let retargeted = !differing.is_empty()
            && differing.iter().all(|c| c.path == anchor);
        Self {
            kind: if retargeted {
                ConfigEventKind::Retargeted
            } else {
                ConfigEventKind::Edited
            },
            at_us: after.at_us,
            by: after.by.clone(),
            version: after.version,
            before: Some(before.config.clone()),
            after: Some(after.config.clone()),
            changes,
            note: None,
        }
    }

    fn toggled(
        kind: ConfigEventKind,
        before: &Snapshot,
        after: &Snapshot,
        expected_after: bool,
    ) -> Result<Self, EventError> {
        let was = before.config.lifecycle.enabled;
        let now = after.config.lifecycle.enabled;
        if was == now || now != expected_after {
            return Err(EventError::NotToggled);
        }
        let mut event = Self::lifecycle(kind, after, after.at_us, after.by.clone(), None);
        event.before = Some(before.config.clone());
        event.changes = vec![FieldChange {
            path: FieldPath::parse("lifecycle.enabled").expect("registry path is canonical"),
            before: Some(Value::Bool(was)),
            after: Value::Bool(now),
        }];
        Ok(event)
    }

    pub fn paused(before: &Snapshot, after: &Snapshot) -> Result<Self, EventError> {
        Self::toggled(ConfigEventKind::Paused, before, after, false)
    }

    pub fn resumed(before: &Snapshot, after: &Snapshot) -> Result<Self, EventError> {
        Self::toggled(ConfigEventKind::Resumed, before, after, true)
    }

    /// `stop Tn [fire|all]`: the note records which scope was stopped.
    pub fn stopped(snapshot: &Snapshot, at_us: u64, by: Actor, note: Option<String>) -> Self {
        Self::lifecycle(ConfigEventKind::Stopped, snapshot, at_us, by, note)
    }

    /// `delete Tn`: every run permission of this generation is revoked.
    pub fn deleted(snapshot: &Snapshot, at_us: u64, by: Actor, note: Option<String>) -> Self {
        Self::lifecycle(ConfigEventKind::Deleted, snapshot, at_us, by, note)
    }

    /// A permission revocation took the instance out of service. The kind has
    /// two more uses, told apart by the note: `fire` is `stop Tn fire` (the
    /// instance stays and only stops emitting), a list of capability names is
    /// `revoke <Tn> <caps>` (the instance keeps running), and no note at all
    /// is the kernel's own terminal event (the instance was ended). See
    /// `docs/KERNEL.md`.
    pub fn revoked(snapshot: &Snapshot, at_us: u64, by: Actor, note: Option<String>) -> Self {
        Self::lifecycle(ConfigEventKind::Revoked, snapshot, at_us, by, note)
    }

    pub fn expired(snapshot: &Snapshot, at_us: u64) -> Self {
        Self::lifecycle(ConfigEventKind::Expired, snapshot, at_us, Actor::System, None)
    }

    pub fn exhausted(snapshot: &Snapshot, at_us: u64) -> Self {
        Self::lifecycle(ConfigEventKind::Exhausted, snapshot, at_us, Actor::System, None)
    }

    /// Whether any leaf value actually differs.
    pub fn changed(&self) -> bool {
        self.changes.iter().any(FieldChange::changed)
    }
}
