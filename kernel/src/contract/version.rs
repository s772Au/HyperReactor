//! Configuration versions, snapshots and optimistic concurrency.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::sync::Arc;

use super::config::TriggerConfig;
use super::delta::{Reject, apply_delta};
use super::event::{Actor, ConfigEvent, serialize_arc};
use super::validate::{Violation, validate};

/// Monotonic version of a configuration. Starts at 1 and grows by one per edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ConfigVersion(u64);

impl ConfigVersion {
    pub const FIRST: Self = Self(1);

    /// Version 0 is not a version.
    pub fn new(value: u64) -> Option<Self> {
        (value > 0).then_some(Self(value))
    }

    pub fn get(self) -> u64 {
        self.0
    }

    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl<'de> Deserialize<'de> for ConfigVersion {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = u64::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| serde::de::Error::custom("configuration version 0 is invalid"))
    }
}

impl Default for ConfigVersion {
    fn default() -> Self {
        Self::FIRST
    }
}

impl fmt::Display for ConfigVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// One immutable version of a configuration. Rounds keep the `Arc` they were
/// fired with, so an edit never reaches an in-flight round.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    pub version: ConfigVersion,
    pub at_us: u64,
    pub by: Actor,
    #[serde(serialize_with = "serialize_arc")]
    pub config: Arc<TriggerConfig>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EditError {
    /// The delta carried `"v": N` and the configuration is no longer at `N`.
    VersionMismatch {
        expected: ConfigVersion,
        actual: ConfigVersion,
    },
    /// The delta was refused; nothing changed. `Reject::NoChange` means the
    /// delta named no leaf that differs.
    Rejected(Reject),
    /// The version counter cannot grow any further.
    Overflow,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VersionMismatch { expected, actual } => {
                write!(f, "expected {expected}, configuration is at {actual}")
            }
            Self::Rejected(reject) => write!(f, "{reject}"),
            Self::Overflow => f.write_str("configuration version overflow"),
        }
    }
}

impl std::error::Error for EditError {}

/// The current configuration of one instance with its version.
#[derive(Debug, Clone)]
pub struct ConfigStore {
    config: Arc<TriggerConfig>,
    version: ConfigVersion,
    at_us: u64,
    by: Actor,
}

impl ConfigStore {
    /// P08: controlled export/import used only by durable recovery.
    pub(crate) fn checkpoint_export(&self, id: &str) -> crate::checkpoint::ConfigStoreCheckpoint {
        crate::checkpoint::ConfigStoreCheckpoint { id: id.to_owned(), config: self.config.to_value(), version: self.version.get(), at_us: self.at_us, by: crate::checkpoint::actor_checkpoint(&self.by) }
    }
    pub(crate) fn checkpoint_restore(cp: &crate::checkpoint::ConfigStoreCheckpoint) -> Result<Self, Vec<Violation>> {
        let config = TriggerConfig::from_value(&cp.config).map_err(|error| vec![Violation { path: "identity".to_owned(), rule: "checkpoint", message: error.to_string() }])?;
        validate(&config)?;
        let version = ConfigVersion::new(cp.version).ok_or_else(|| vec![Violation { path: "version".to_owned(), rule: "checkpoint", message: "configuration version 0".to_owned() }])?;
        let by = crate::checkpoint::parse_actor(&cp.by).map_err(|error| vec![Violation { path: "actor".to_owned(), rule: "checkpoint", message: error }])?;
        Ok(Self { config: Arc::new(config), version, at_us: cp.at_us, by })
    }

    /// Validate a whole configuration and start at version 1. Returns the
    /// store, its first snapshot and the `created` event.
    pub fn create(
        config: TriggerConfig,
        at_us: u64,
        by: Actor,
    ) -> Result<(Self, Snapshot, ConfigEvent), Vec<Violation>> {
        validate(&config)?;
        let store = Self {
            config: Arc::new(config),
            version: ConfigVersion::FIRST,
            at_us,
            by,
        };
        let snapshot = store.snapshot();
        let event = ConfigEvent::created(&snapshot);
        Ok((store, snapshot, event))
    }

    /// The current version as last written.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            version: self.version,
            at_us: self.at_us,
            by: self.by.clone(),
            config: self.config.clone(),
        }
    }

    pub fn version(&self) -> ConfigVersion {
        self.version
    }

    pub fn config(&self) -> &Arc<TriggerConfig> {
        &self.config
    }

    /// Apply a `set` delta. A top-level `"v": N` is the optimistic concurrency
    /// condition: the edit is refused unless the configuration is at `N`.
    /// A refused delta, including one that changes no leaf, leaves the
    /// version and the configuration untouched and produces no event.
    pub fn apply(
        &mut self,
        patch: &Value,
        at_us: u64,
        by: Actor,
    ) -> Result<(Snapshot, ConfigEvent), EditError> {
        let rejected = EditError::Rejected;
        let Some(map) = patch.as_object() else {
            return Err(rejected(Reject::NotAnObject {
                path: String::new(),
            }));
        };
        let expected = match map.get("v") {
            None => None,
            Some(Value::Number(n)) => Some(
                n.as_u64()
                    .and_then(ConfigVersion::new)
                    .ok_or_else(|| {
                        rejected(Reject::TypeMismatch {
                            path: "v".into(),
                            expected: "a positive integer version".into(),
                        })
                    })?,
            ),
            Some(_) => {
                return Err(rejected(Reject::TypeMismatch {
                    path: "v".into(),
                    expected: "a positive integer version".into(),
                }));
            }
        };
        if let Some(expected) = expected
            && expected != self.version
        {
            return Err(EditError::VersionMismatch {
                expected,
                actual: self.version,
            });
        }
        let next_patch = if expected.is_some() {
            let mut stripped = serde_json::Map::with_capacity(map.len().saturating_sub(1));
            for (k, v) in map {
                if k != "v" {
                    stripped.insert(k.clone(), v.clone());
                }
            }
            std::borrow::Cow::Owned(Value::Object(stripped))
        } else {
            std::borrow::Cow::Borrowed(patch)
        };
        let (config, changes) =
            apply_delta(&self.config, &next_patch).map_err(EditError::Rejected)?;
        let next_version = self.version.next().ok_or(EditError::Overflow)?;
        let before = self.snapshot();
        self.version = next_version;
        self.config = Arc::new(config);
        self.at_us = at_us;
        self.by = by;
        let after = self.snapshot();
        let event = ConfigEvent::edited(&before, &after, changes);
        Ok((after, event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::config::SourceKind;

    #[test]
    fn a_version_that_cannot_grow_is_an_error_not_a_panic() {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Once;
        config.source.at_ms = Some(1);
        config.limits.max_fires = Some(1);
        let mut store = ConfigStore {
            config: Arc::new(config),
            version: ConfigVersion(u64::MAX),
            at_us: 0,
            by: Actor::Host,
        };
        let err = store
            .apply(
                &serde_json::json!({"lifecycle": {"enabled": false}}),
                1,
                Actor::Host,
            )
            .expect_err("the version cannot grow");
        assert_eq!(err, EditError::Overflow);
        assert_eq!(store.version().get(), u64::MAX);
        assert!(store.config().lifecycle.enabled, "nothing was applied");
    }
}
