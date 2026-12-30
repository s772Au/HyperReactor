//! Observability: the event schema, the event bus, sinks (in-memory ring,
//! JSONL file, local panel server) and the panel-facing projections.
//!
//! Owned by task T-O1. See `docs/ARCHITECTURE.md` section 9 for the event
//! vocabulary and `docs/OBSERVABILITY.md` for the per-kind fields, the
//! projection definitions, the metric formulas and the panel API.

use serde_json::Value;

pub mod bus;
pub mod event;
pub mod panel;
pub mod projection;
pub mod report;
pub mod run;
pub mod sink;
pub mod voice;

pub use bus::{BusStats, DEFAULT_CAPACITY, EventBus, Subscription};
pub use event::{EventKind, ObsEvent, TriggerRef};
pub use panel::{DEFAULT_PANEL_PORT, EstopHandler, EstopRequest, PanelServer, PanelServerConfig};
pub use projection::{
    AdmissionRecord, AdmissionView, CancellationView, ConfigChangeView, Counts, EffectView,
    EstopView, FeedView, FieldChange, FrameStats, GrantView, LatencySeries, LatencyStats, Metrics,
    ProgramStats, ProgramView, Projection, ProjectionConfig, RoundView, Summary, TriggerView,
};
pub use run::{ClockDomain, RunManifest, manifest_path, new_run_id, valid_run_id, write_manifest};
pub use sink::{JsonlSink, JsonlSinkConfig, SinkPump, SinkStats};

/// Read `data[key]` as an owned string; an absent or non-string value is `None`.
pub(crate) fn text(data: &Value, key: &str) -> Option<String> {
    data.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Read `data[key]` as a non-negative integer: integers directly, finite
/// non-negative floats through an `as u64` cast.
pub(crate) fn number(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(|value| {
        value.as_u64().or_else(|| {
            value
                .as_f64()
                .filter(|number| number.is_finite() && *number >= 0.0)
                .map(|number| number as u64)
        })
    })
}

/// Nearest-rank percentile with integer arithmetic, the formula of
/// `docs/OBSERVABILITY.md` section 5: the `max(1, ceil(p% x n))`-th sample.
/// Computed in `u128` with `div_ceil`; exact integer arithmetic keeps the Rust
/// and JavaScript projections from disagreeing on rounding.
pub(crate) fn percentile(sorted: &[u64], percent: u64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let count = sorted.len() as u128;
    let rank = (u128::from(percent) * count).div_ceil(100).max(1) as usize;
    sorted.get(rank.min(sorted.len()) - 1).copied()
}
