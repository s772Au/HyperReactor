//! Observability: the event schema, the event bus, sinks (in-memory ring,
//! JSONL file, local panel server) and the panel-facing projections.
//!
//! Owned by task T-O1. See `docs/ARCHITECTURE.md` section 9 for the event
//! vocabulary and `docs/OBSERVABILITY.md` for the per-kind fields, the
//! projection definitions, the metric formulas and the panel API.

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
