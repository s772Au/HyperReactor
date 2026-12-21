//! Read-only runtime state of a Trigger instance.
//!
//! The runtime owns a [`StateParts`] and mutates it freely; the contract only
//! exposes the [`TriggerState`] view. Runtime state is never part of a delta.

use serde::{Deserialize, Serialize};

use super::version::ConfigVersion;

/// Lifecycle status of an instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Running,
    Paused,
    PendingGrace,
    InGrace,
    Draining,
    Exhausted,
    Expired,
    Revoked,
}

impl Status {
    pub const ALL: &'static [Self] = &[
        Self::Running,
        Self::Paused,
        Self::PendingGrace,
        Self::InGrace,
        Self::Draining,
        Self::Exhausted,
        Self::Expired,
        Self::Revoked,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::PendingGrace => "pending_grace",
            Self::InGrace => "in_grace",
            Self::Draining => "draining",
            Self::Exhausted => "exhausted",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }

    /// No further round will start from the instance.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Exhausted | Self::Expired | Self::Revoked)
    }
}

/// Mutable state kept by the runtime.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StateParts {
    pub status: Status,
    /// Rounds started so far.
    pub fires: u64,
    /// Rounds left, `None` when `limits.max_fires` is unset.
    pub remaining_fires: Option<u64>,
    pub last_fire_us: Option<u64>,
    /// Next timer deadline, `None` for event-driven sources.
    pub next_due_us: Option<u64>,
    pub inflight: u32,
    pub created_at_us: u64,
    pub updated_at_us: u64,
    pub version: ConfigVersion,
    /// Instance generation inside its slot: 1 for `T1`, 2 for `T1.2`.
    pub generation: u64,
    pub last_error: Option<String>,
}

/// The observable state. Fields are private so that nothing edits them in place.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct TriggerState {
    parts: StateParts,
}

impl TriggerState {
    pub fn new(parts: StateParts) -> Self {
        Self { parts }
    }

    pub fn parts(&self) -> &StateParts {
        &self.parts
    }

    pub fn status(&self) -> Status {
        self.parts.status
    }

    pub fn fires(&self) -> u64 {
        self.parts.fires
    }

    pub fn remaining_fires(&self) -> Option<u64> {
        self.parts.remaining_fires
    }

    pub fn last_fire_us(&self) -> Option<u64> {
        self.parts.last_fire_us
    }

    pub fn next_due_us(&self) -> Option<u64> {
        self.parts.next_due_us
    }

    pub fn inflight(&self) -> u32 {
        self.parts.inflight
    }

    pub fn created_at_us(&self) -> u64 {
        self.parts.created_at_us
    }

    pub fn updated_at_us(&self) -> u64 {
        self.parts.updated_at_us
    }

    pub fn version(&self) -> ConfigVersion {
        self.parts.version
    }

    pub fn generation(&self) -> u64 {
        self.parts.generation
    }

    pub fn last_error(&self) -> Option<&str> {
        self.parts.last_error.as_deref()
    }
}

impl From<StateParts> for TriggerState {
    fn from(parts: StateParts) -> Self {
        Self::new(parts)
    }
}

impl Default for TriggerState {
    fn default() -> Self {
        Self::new(StateParts::default())
    }
}

/// Field, type and meaning of every `TriggerState` entry, for the field table.
pub const STATE_FIELDS: &[(&str, &str, &str)] = &[
    ("status", "enum(running|paused|pending_grace|in_grace|draining|exhausted|expired|revoked)", "运行状态"),
    ("fires", "uint", "已发射轮数"),
    ("remaining_fires", "uint | null", "剩余轮数；limits.max_fires 未设时为 null"),
    ("last_fire_us", "uint | null", "最近一次发射的单调微秒时刻"),
    ("next_due_us", "uint | null", "下一次定时到期时刻；事件型来源为 null"),
    ("inflight", "uint", "在途轮次数"),
    ("created_at_us", "uint", "创建时刻（单调微秒）"),
    ("updated_at_us", "uint", "最近一次状态或配置变更时刻（单调微秒）"),
    ("version", "uint", "当前配置版本号"),
    ("generation", "uint", "实例代际：T1 为 1，T1.2 为 2"),
    ("last_error", "string | null", "最近一次错误说明"),
];
