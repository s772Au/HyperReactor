//! Direct model recovery row with a terminal rejected first click and a pre-dispatch possible second click.
use super::*;

#[path = "combined_model_possible_shared.rs"]
pub(crate) mod shared;
use shared::{ModelPossibleOutcome, model_possible_worker, recover_model_possible_case};

#[test]
fn model_rejected_possible_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MODEL_REJECTED_POSSIBLE_DIR") else {
        return;
    };
    model_possible_worker(&PathBuf::from(dir), ModelPossibleOutcome::Rejected);
}

#[test]
fn combined_winner_applied_and_late_model_rejected_possible_hardkill_recovers_rejected_possible_without_replay()
 {
    let dir = temp_dir("model-rejected-possible");
    recover_model_possible_case(
        &dir,
        "combined_model_rejected_possible::model_rejected_possible_worker",
        "HR_COMBINED_MODEL_REJECTED_POSSIBLE_DIR",
        "combined-model-rejected-possible",
        ModelPossibleOutcome::Rejected,
    );
}
