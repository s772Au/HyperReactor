use hyperreactor_kernel::security::{Mode, Policy as SecurityPolicy, Rule};

pub fn open_policy() -> SecurityPolicy {
    let mut policy = SecurityPolicy::default();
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
