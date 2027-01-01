//! Context budget: token, image, tool and output-reserve estimation, branch
//! cost, compaction planning and archive expiry.
//!
//! Owned by task T-B1.
//!
//! Everything here is a pure function of its arguments: nothing sends a
//! request, edits a checkpoint, evicts a node or reads a clock.
//!
//! * [`estimate`] turns a [`RequestShape`] plus [`ModelLimits`] into a
//!   [`BudgetReport`] with per-item, per-segment and per-section detail.
//! * [`plan_compaction`] turns a report plus a [`HistoryShape`] into an
//!   ordered [`CompactionPlan`] of `Keep` / `Delete` / `Edit` operations,
//!   each marked with the authorization it needs, or into a stated failure.
//! * [`plan_expiry`] turns archive metadata into an [`ExpiryPlan`].
//!
//! The formulas, their sources and their known error are in `docs/BUDGET.md`.

mod compaction;
mod estimate;
mod expiry;
mod limits;
mod shape;

pub use compaction::{
    Authorization, Blocker, CompactionPlan, CompactionPolicy, Failure, Op, Outcome, Privilege,
    Step, StepKind, plan_compaction,
};
pub(crate) use estimate::{
    CachedSegmentCost, RequestExtras, assemble_report, fit_status, score_segment_items,
    score_tool_values,
};
pub use estimate::{
    BlockCost, BranchCost, BudgetReport, ImageCost, ItemCost, Section, SectionKind, SegmentCost,
    ToolCost, estimate,
};
pub use expiry::{EvictReason, Eviction, ExpiryPlan, ExpiryPolicy, NodeMeta, plan_expiry};
pub use limits::{ImageRule, ModelLimits, TextRule};
pub use shape::{Detail, HistoryShape, ImageShape, Item, Part, RequestShape, Role, Segment, ToolShape};
