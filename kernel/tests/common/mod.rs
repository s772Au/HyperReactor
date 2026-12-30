//! Shared helpers for `kernel/tests` integration targets.

use hyperreactor_kernel::security::{Mode, Policy, Rule};

/// The element rules are off: the recording device used by scripted tests
/// reports no element metadata, so a plain coordinate click reaches the
/// adapter. Everything else keeps its default.
pub fn open_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}
