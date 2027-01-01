//! Effect-free advice for local OCR, detector and motion observations.
//!
//! This module is the Host-side counterpart of the Trigger observation
//! envelope. It validates provenance and freshness and returns advisory
//! `suggestion`, `defer` or `abstain` status. It never grants rights, creates a
//! device action or reports an execution receipt.

use serde::{Deserialize, Serialize};
use std::fmt;

pub const SCHEMA: &str = "hyperreactor.trigger.specialist-observation/1";

/// The only specialist sources admitted by the Host-side envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpecialistSource {
    Ocr,
    Detector,
    Motion,
}

/// Advisory lifecycle status. `Suggestion` still requires downstream Host
/// policy and rights checks before any other operation can be considered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObservationStatus {
    Suggestion,
    Defer,
    Abstain,
}

/// Input received from one local specialist. The booleans are Host-owned
/// lifecycle facts. They are not permissions and cannot authorize execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecialistObservation {
    pub schema: String,
    pub source: SpecialistSource,
    pub kind: String,
    pub confidence: f32,
    pub model_revision: String,
    pub input_revision: String,
    pub observation_id: u64,
    pub observed_at_us: u64,
    pub payload_sha256: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub revoked: bool,
    #[serde(default)]
    pub cancelled: bool,
}

/// Validated advisory output that can cross a Program Trigger boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationAdvice {
    pub schema: String,
    pub status: ObservationStatus,
    pub source: SpecialistSource,
    pub kind: String,
    pub confidence: f32,
    pub model_revision: String,
    pub input_revision: String,
    pub observation_id: u64,
    pub observed_at_us: u64,
    pub payload_sha256: String,
    pub execution_authorized: bool,
    pub reason: String,
}

/// Input validation failures. They fail closed before an advice record is
/// created. None of these errors are device or model receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationError {
    Invalid(&'static str),
}

impl fmt::Display for ObservationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for ObservationError {}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Validate one observation and produce an effect-free Host advice record.
///
/// Decision precedence intentionally matches the Trigger adapter. Revocation
/// and cancellation win over completeness, revision and confidence. A future
/// timestamp has zero observed age, while an older timestamp is rejected once
/// it exceeds `max_age_us`.
pub fn advise(
    observation: SpecialistObservation,
    current_revision: &str,
    now_us: u64,
    max_age_us: u64,
    threshold: f32,
) -> Result<ObservationAdvice, ObservationError> {
    if observation.schema != SCHEMA {
        return Err(ObservationError::Invalid("unsupported specialist schema"));
    }
    if observation.kind.is_empty() {
        return Err(ObservationError::Invalid("specialist kind is required"));
    }
    if observation.model_revision.is_empty() {
        return Err(ObservationError::Invalid("model_revision is required"));
    }
    if observation.input_revision.is_empty() {
        return Err(ObservationError::Invalid("input_revision is required"));
    }
    if observation.observation_id == 0 {
        return Err(ObservationError::Invalid("invalid observation identity"));
    }
    if !observation.confidence.is_finite() || !(0.0..=1.0).contains(&observation.confidence) {
        return Err(ObservationError::Invalid("confidence outside [0,1]"));
    }
    if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
        return Err(ObservationError::Invalid("invalid advisory threshold"));
    }
    if !valid_digest(&observation.payload_sha256) {
        return Err(ObservationError::Invalid(
            "payload_sha256 must be a SHA-256 hex digest",
        ));
    }

    let age = now_us.saturating_sub(observation.observed_at_us);
    let (status, reason) = if observation.revoked {
        (ObservationStatus::Abstain, "observation grant revoked")
    } else if observation.cancelled {
        (ObservationStatus::Abstain, "observation cancelled")
    } else if !observation.complete {
        (ObservationStatus::Defer, "specialist result is incomplete")
    } else if observation.input_revision != current_revision {
        (ObservationStatus::Abstain, "input revision is stale")
    } else if age > max_age_us {
        (
            ObservationStatus::Abstain,
            "observation age exceeded freshness bound",
        )
    } else if observation.confidence < threshold {
        (
            ObservationStatus::Abstain,
            "confidence below advisory threshold",
        )
    } else {
        (ObservationStatus::Suggestion, "candidate")
    };

    Ok(ObservationAdvice {
        schema: SCHEMA.to_owned(),
        status,
        source: observation.source,
        kind: observation.kind,
        confidence: observation.confidence,
        model_revision: observation.model_revision,
        input_revision: observation.input_revision,
        observation_id: observation.observation_id,
        observed_at_us: observation.observed_at_us,
        payload_sha256: observation.payload_sha256,
        execution_authorized: false,
        reason: reason.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation() -> SpecialistObservation {
        SpecialistObservation {
            schema: SCHEMA.to_owned(),
            source: SpecialistSource::Detector,
            kind: "target_regions".to_owned(),
            confidence: 0.91,
            model_revision: "detector@local".to_owned(),
            input_revision: "scene-1".to_owned(),
            observation_id: 1,
            observed_at_us: 990_000,
            payload_sha256: "a".repeat(64),
            complete: true,
            revoked: false,
            cancelled: false,
        }
    }

    #[test]
    fn current_complete_observation_is_effect_free_suggestion() {
        let advice = advise(observation(), "scene-1", 1_000_000, 100_000, 0.70).unwrap();
        assert_eq!(advice.status, ObservationStatus::Suggestion);
        assert_eq!(advice.reason, "candidate");
        assert!(!advice.execution_authorized);
    }

    #[test]
    fn lifecycle_precedence_covers_defer_stale_revoked_cancelled_and_late() {
        let mut incomplete = observation();
        incomplete.complete = false;
        assert_eq!(
            advise(incomplete, "scene-1", 1_000_000, 100_000, 0.70)
                .unwrap()
                .status,
            ObservationStatus::Defer
        );

        let mut stale = observation();
        stale.input_revision = "scene-0".to_owned();
        assert_eq!(
            advise(stale, "scene-1", 1_000_000, 100_000, 0.70)
                .unwrap()
                .reason,
            "input revision is stale"
        );

        let mut revoked = observation();
        revoked.revoked = true;
        revoked.complete = false;
        assert_eq!(
            advise(revoked, "scene-1", 1_000_000, 100_000, 0.70)
                .unwrap()
                .reason,
            "observation grant revoked"
        );

        let mut cancelled = observation();
        cancelled.cancelled = true;
        assert_eq!(
            advise(cancelled, "scene-1", 1_000_000, 100_000, 0.70)
                .unwrap()
                .reason,
            "observation cancelled"
        );

        let late = advise(observation(), "scene-1", 1_200_001, 100_000, 0.70).unwrap();
        assert_eq!(late.status, ObservationStatus::Abstain);
        assert_eq!(late.reason, "observation age exceeded freshness bound");
    }

    #[test]
    fn invalid_provenance_and_confidence_fail_closed() {
        let mut bad_schema = observation();
        bad_schema.schema = "other/1".to_owned();
        assert_eq!(
            advise(bad_schema, "scene-1", 1_000_000, 100_000, 0.70),
            Err(ObservationError::Invalid("unsupported specialist schema"))
        );

        let mut bad_digest = observation();
        bad_digest.payload_sha256 = "z".repeat(64);
        assert_eq!(
            advise(bad_digest, "scene-1", 1_000_000, 100_000, 0.70),
            Err(ObservationError::Invalid(
                "payload_sha256 must be a SHA-256 hex digest"
            ))
        );

        let mut bad_confidence = observation();
        bad_confidence.confidence = 1.5;
        assert_eq!(
            advise(bad_confidence, "scene-1", 1_000_000, 100_000, 0.70),
            Err(ObservationError::Invalid("confidence outside [0,1]"))
        );
    }

    #[test]
    fn serde_round_trip_preserves_status_and_effect_free_flag() {
        let advice = advise(observation(), "scene-1", 1_000_000, 100_000, 0.70).unwrap();
        let encoded = serde_json::to_string(&advice).unwrap();
        let decoded: ObservationAdvice = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, advice);
        assert!(encoded.contains("\"execution_authorized\":false"));
    }
}

