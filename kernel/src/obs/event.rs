//! Event schema for observability.
//!
//! `ObsEvent` is the single wire shape of every observation the host emits.
//! `EventKind` covers the vocabulary of `docs/ARCHITECTURE.md` section 9;
//! names outside the vocabulary round-trip unchanged through
//! `EventKind::Other`, so a newer producer can be read by an older consumer.
//!
//! See `docs/OBSERVABILITY.md` for the per-kind `data` fields.

use crate::Handle;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// Stable wire form of a kernel trigger handle.
///
/// The kernel keeps handle fields private, so the observability layer reads
/// them here and offers an explicit conversion in both directions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerRef {
    pub kernel: u64,
    pub slot: u64,
    pub generation: u64,
}

impl TriggerRef {
    pub fn from_handle(handle: Handle) -> Self {
        Self {
            kernel: handle.kernel,
            slot: handle.slot as u64,
            generation: handle.generation,
        }
    }

    pub fn to_handle(self) -> Handle {
        Handle {
            kernel: self.kernel,
            slot: usize::try_from(self.slot).unwrap_or(usize::MAX),
            generation: self.generation,
        }
    }

    /// Short human label: `T1` for the first generation of slot 0 and `T1.2`
    /// for its second generation.
    pub fn label(&self) -> String {
        // `slot` is a serialized u64 and can arrive from a journal/JSONL
        // record; saturate so a forged maximal slot cannot overflow a debug
        // build while formatting the label.
        let slot = self.slot.saturating_add(1);
        if self.generation <= 1 {
            format!("T{slot}")
        } else {
            format!("T{slot}.{}", self.generation)
        }
    }
}

/// Event vocabulary of `docs/ARCHITECTURE.md` section 9 plus `Other`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EventKind {
    TriggerCreated,
    TriggerConfigChanged,
    TriggerStateChanged,
    TriggerFired,
    TriggerPreRoll,
    TriggerFinished,
    RoundStarted,
    RoundAssembled,
    RoundFirstToken,
    RoundFirstAction,
    RoundCommitted,
    RoundFinished,
    RoundAborted,
    EffectQueued,
    EffectDispatched,
    EffectApplied,
    EffectRejected,
    EffectUncertain,
    GrantChanged,
    AdmissionWait,
    AdmissionDenied,
    FrameCaptured,
    FrameDropped,
    FrameSelected,
    FrameMissing,
    ProgramEnqueued,
    ProgramStarted,
    ProgramFinished,
    ProgramCancelled,
    Estop,
    /// A kind this build does not know. The name is preserved verbatim.
    Other(String),
}

impl EventKind {
    /// Every kind named by section 9, in document order.
    pub const ALL: [EventKind; 30] = [
        EventKind::TriggerCreated,
        EventKind::TriggerConfigChanged,
        EventKind::TriggerStateChanged,
        EventKind::TriggerFired,
        EventKind::TriggerPreRoll,
        EventKind::TriggerFinished,
        EventKind::RoundStarted,
        EventKind::RoundAssembled,
        EventKind::RoundFirstToken,
        EventKind::RoundFirstAction,
        EventKind::RoundCommitted,
        EventKind::RoundFinished,
        EventKind::RoundAborted,
        EventKind::EffectQueued,
        EventKind::EffectDispatched,
        EventKind::EffectApplied,
        EventKind::EffectRejected,
        EventKind::EffectUncertain,
        EventKind::GrantChanged,
        EventKind::AdmissionWait,
        EventKind::AdmissionDenied,
        EventKind::FrameCaptured,
        EventKind::FrameDropped,
        EventKind::FrameSelected,
        EventKind::FrameMissing,
        EventKind::ProgramEnqueued,
        EventKind::ProgramStarted,
        EventKind::ProgramFinished,
        EventKind::ProgramCancelled,
        EventKind::Estop,
    ];

    /// Wire name of the kind.
    pub fn as_str(&self) -> &str {
        match self {
            Self::TriggerCreated => "trigger.created",
            Self::TriggerConfigChanged => "trigger.config_changed",
            Self::TriggerStateChanged => "trigger.state_changed",
            Self::TriggerFired => "trigger.fired",
            Self::TriggerPreRoll => "trigger.pre_roll",
            Self::TriggerFinished => "trigger.finished",
            Self::RoundStarted => "round.started",
            Self::RoundAssembled => "round.assembled",
            Self::RoundFirstToken => "round.first_token",
            Self::RoundFirstAction => "round.first_action",
            Self::RoundCommitted => "round.committed",
            Self::RoundFinished => "round.finished",
            Self::RoundAborted => "round.aborted",
            Self::EffectQueued => "effect.queued",
            Self::EffectDispatched => "effect.dispatched",
            Self::EffectApplied => "effect.applied",
            Self::EffectRejected => "effect.rejected",
            Self::EffectUncertain => "effect.uncertain",
            Self::GrantChanged => "grant.changed",
            Self::AdmissionWait => "admission.wait",
            Self::AdmissionDenied => "admission.denied",
            Self::FrameCaptured => "frame.captured",
            Self::FrameDropped => "frame.dropped",
            Self::FrameSelected => "frame.selected",
            Self::FrameMissing => "frame.missing",
            Self::ProgramEnqueued => "program.enqueued",
            Self::ProgramStarted => "program.started",
            Self::ProgramFinished => "program.finished",
            Self::ProgramCancelled => "program.cancelled",
            Self::Estop => "estop",
            Self::Other(name) => name.as_str(),
        }
    }

    /// Parse a wire name; unknown names become `Other`.
    pub fn from_name(name: &str) -> Self {
        match name {
            "trigger.created" => Self::TriggerCreated,
            "trigger.config_changed" => Self::TriggerConfigChanged,
            "trigger.state_changed" => Self::TriggerStateChanged,
            "trigger.fired" => Self::TriggerFired,
            "trigger.pre_roll" => Self::TriggerPreRoll,
            "trigger.finished" => Self::TriggerFinished,
            "round.started" => Self::RoundStarted,
            "round.assembled" => Self::RoundAssembled,
            "round.first_token" => Self::RoundFirstToken,
            "round.first_action" => Self::RoundFirstAction,
            "round.committed" => Self::RoundCommitted,
            "round.finished" => Self::RoundFinished,
            "round.aborted" => Self::RoundAborted,
            "effect.queued" => Self::EffectQueued,
            "effect.dispatched" => Self::EffectDispatched,
            "effect.applied" => Self::EffectApplied,
            "effect.rejected" => Self::EffectRejected,
            "effect.uncertain" => Self::EffectUncertain,
            "grant.changed" => Self::GrantChanged,
            "admission.wait" => Self::AdmissionWait,
            "admission.denied" => Self::AdmissionDenied,
            "frame.captured" => Self::FrameCaptured,
            "frame.dropped" => Self::FrameDropped,
            "frame.selected" => Self::FrameSelected,
            "frame.missing" => Self::FrameMissing,
            "program.enqueued" => Self::ProgramEnqueued,
            "program.started" => Self::ProgramStarted,
            "program.finished" => Self::ProgramFinished,
            "program.cancelled" => Self::ProgramCancelled,
            "estop" => Self::Estop,
            other => Self::Other(other.to_string()),
        }
    }

    /// Whether the kind belongs to the section 9 vocabulary.
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Other(_))
    }
}

impl std::fmt::Display for EventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EventKind {
    type Err = std::convert::Infallible;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_name(name))
    }
}

impl Serialize for EventKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EventKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EventKindVisitor;

        impl<'de> serde::de::Visitor<'de> for EventKindVisitor {
            type Value = EventKind;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("event kind string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(EventKind::from_name(value))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                let kind = EventKind::from_name(&value);
                Ok(match kind {
                    EventKind::Other(_) => EventKind::Other(value),
                    known => known,
                })
            }
        }

        deserializer.deserialize_str(EventKindVisitor)
    }
}

/// One observation. `seq` is assigned by the bus; `at_us` is the monotonic
/// microsecond clock value injected by the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObsEvent {
    pub seq: u64,
    pub at_us: u64,
    pub kind: EventKind,
    #[serde(default, with = "trigger_wire")]
    pub trigger: Option<Handle>,
    #[serde(default)]
    pub round: Option<u64>,
    #[serde(default)]
    pub data: Value,
}

impl ObsEvent {
    /// A fresh event with `seq` 0; the bus assigns the real sequence number.
    pub fn new(at_us: u64, kind: EventKind) -> Self {
        Self {
            seq: 0,
            at_us,
            kind,
            trigger: None,
            round: None,
            data: Value::Null,
        }
    }

    pub fn with_trigger(mut self, trigger: Handle) -> Self {
        self.trigger = Some(trigger);
        self
    }

    pub fn with_round(mut self, round: u64) -> Self {
        self.round = Some(round);
        self
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }

    /// Wire form of the trigger handle, when the event carries one.
    pub fn trigger_ref(&self) -> Option<TriggerRef> {
        self.trigger.map(TriggerRef::from_handle)
    }
}

mod trigger_wire {
    use super::TriggerRef;
    use crate::Handle;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<Handle>, serializer: S) -> Result<S::Ok, S::Error> {
        value.map(TriggerRef::from_handle).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Handle>, D::Error> {
        Ok(Option::<TriggerRef>::deserialize(deserializer)?.map(TriggerRef::to_handle))
    }
}

#[cfg(test)]
mod tests {
    use super::TriggerRef;

    #[test]
    fn label_saturates_instead_of_overflowing_on_a_forged_maximal_slot() {
        let ordinary = TriggerRef { kernel: 0, slot: 0, generation: 1 };
        assert_eq!(ordinary.label(), "T1");
        let forged = TriggerRef { kernel: 0, slot: u64::MAX, generation: 2 };
        assert_eq!(forged.label(), "T18446744073709551615.2");
    }
}
