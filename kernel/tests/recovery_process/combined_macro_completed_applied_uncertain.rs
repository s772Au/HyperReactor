//! Terminal macro recovery matrix row for an uncertain second click.
use super::combined_macro_completed_applied_rejected::terminal::{
    TerminalMacroOutcome, recover_terminal_case, terminal_macro_worker,
};
use super::*;

#[test]
fn macro_completed_applied_uncertain_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MACRO_COMPLETED_APPLIED_UNCERTAIN_DIR") else {
        return;
    };
    terminal_macro_worker(&PathBuf::from(dir), TerminalMacroOutcome::Uncertain);
}

#[test]
fn combined_winner_committed_and_late_macro_completed_applied_uncertain_hardkill_recovers_terminal_receipts_without_replay()
 {
    let dir = temp_dir("macro-completed-applied-uncertain");
    recover_terminal_case(
        &dir,
        "combined_macro_completed_applied_uncertain::macro_completed_applied_uncertain_worker",
        "HR_COMBINED_MACRO_COMPLETED_APPLIED_UNCERTAIN_DIR",
        "combined-macro-completed-applied-uncertain",
        TerminalMacroOutcome::Uncertain,
    );
}
