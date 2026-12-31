//! Direct model recovery row with a terminal uncertain first click and a pre-dispatch possible second click.
use super::combined_model_rejected_possible::shared::{
    ModelPossibleOutcome, model_possible_worker, recover_model_possible_case,
};
use super::*;

#[test]
fn model_uncertain_possible_worker() {
    let Ok(dir) = std::env::var("HR_COMBINED_MODEL_UNCERTAIN_POSSIBLE_DIR") else {
        return;
    };
    model_possible_worker(&PathBuf::from(dir), ModelPossibleOutcome::Uncertain);
}

#[test]
fn combined_winner_applied_and_late_model_uncertain_possible_hardkill_recovers_uncertain_possible_without_replay()
 {
    let dir = temp_dir("model-uncertain-possible");
    recover_model_possible_case(
        &dir,
        "combined_model_uncertain_possible::model_uncertain_possible_worker",
        "HR_COMBINED_MODEL_UNCERTAIN_POSSIBLE_DIR",
        "combined-model-uncertain-possible",
        ModelPossibleOutcome::Uncertain,
    );
}
