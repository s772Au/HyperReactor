//! PHASE52 G1 operator-only offline Goals core. Default OFF: this module is not
//! wired into Host, Trigger, Program, Macro, model tools, iterations or effects.
pub mod canonical;
pub mod schema;
pub mod ledger;
pub use ledger::{GoalLedger,GoalAuditEvent};
pub use schema::*;
