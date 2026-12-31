//! Trigger contract: field tree, configuration, runtime state, validation,
//! versioning and snapshots, permissions, the `tg` language and change events.
//!
//! Owned by tasks T01 and T02. See `docs/ARCHITECTURE.md` section 3 and 4.
//! T01 provides the data and rules layer: `config`, `field`, `state`,
//! `validate`, `delta`, `version`, `event`, `docgen` and `compat`. Permission
//! storage and the `tg` grammar belong to T02.

pub mod compat;
mod components;
pub mod config;
pub mod delta;
pub mod docgen;
pub mod event;
pub mod field;
pub mod manage;
pub mod perm;
pub mod state;
pub mod tg;
pub mod validate;
pub mod version;

pub use config::TriggerConfig;
pub use delta::{
    FieldChange, PatchMode, Reject, apply_delta, apply_patch, MAX_APPEND_AHEAD, MAX_CHANGED_LEAVES,
    MAX_PATCH_BYTES,
};
pub use event::{Actor, ConfigEvent, ConfigEventKind};
pub use field::{ChangeClass, FieldPath, FieldSpec, FieldType};
pub use manage::{Effect, Host, Outcome, World, apply};
pub use perm::{
    Grant, GrantId, GrantView, Level, PermSnapshot, PermStore, Principal, Right, Rings, Verb,
};
pub use state::{StateParts, Status, TriggerState};
pub use tg::{ErrorCode, Exposure, TgCommand, TgError};
pub use validate::{Violation, validate, validate_at};
pub use version::{ConfigStore, ConfigVersion, EditError, Snapshot};
