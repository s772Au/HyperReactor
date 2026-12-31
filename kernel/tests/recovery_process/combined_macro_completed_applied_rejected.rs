//! Terminal macro recovery matrix row for a rejected second click.
use super::*;

#[path = "combined_macro_completed_terminal.rs"]
pub(crate) mod terminal;
use terminal::{TerminalMacroOutcome, recover_terminal_case, terminal_macro_worker};

#[test]
fn macro_completed_applied_rejected_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MACRO_COMPLETED_APPLIED_REJECTED_DIR") else {
        return;
    };
    terminal_macro_worker(&PathBuf::from(dir), TerminalMacroOutcome::Rejected);
}

#[test]
fn combined_winner_committed_and_late_macro_completed_applied_rejected_hardkill_recovers_terminal_receipts_without_replay()
 {
    let dir = temp_dir("macro-completed-applied-rejected");
    recover_terminal_case(
        &dir,
        "combined_macro_completed_applied_rejected::macro_completed_applied_rejected_worker",
        "HR_COMBINED_MACRO_COMPLETED_APPLIED_REJECTED_DIR",
        "combined-macro-completed-applied-rejected",
        TerminalMacroOutcome::Rejected,
    );
}
