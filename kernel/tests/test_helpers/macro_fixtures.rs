//! Shared fixtures for macro tests: a standard scope, budget, definition,
//! parameter and step dependency list.

use hyperreactor_kernel::contract::config::Ring;
use hyperreactor_kernel::macros::{
    DataScope, EffectScope, MacroBudget, MacroDef, MacroLifetime, ParamSpec, RightsSpec, Step,
    ValueType,
};

pub fn budget() -> MacroBudget {
    MacroBudget {
        max_model_rounds: 0,
        max_program_calls: 4,
        max_effects: 8,
        max_wall_ms: 1_000,
        max_steps: 16,
    }
}

pub fn scope() -> EffectScope {
    EffectScope {
        actions: vec!["click".into(), "speak".into()],
        resources: vec!["pointer".into(), "voice".into()],
        max_effects: 8,
        allow_high_risk: false,
    }
}

/// A definition whose `required_rights` is exactly the union of its steps.
pub fn definition(id: &str, version: u32, steps: Vec<Step>) -> MacroDef {
    let required_rights = RightsSpec::new(
        steps
            .iter()
            .flat_map(|step| step.rights.bits().iter().copied()),
    );
    MacroDef {
        id: id.to_string(),
        version,
        name: id.to_string(),
        description: "a test macro".to_string(),
        owner: "T1".to_string(),
        ring: Ring::Supervisor,
        params: Vec::new(),
        returns: ValueType::Text,
        steps,
        effects: scope(),
        data_scope: DataScope::default(),
        budget: budget(),
        lifetime: MacroLifetime::default(),
        required_rights,
    }
}

pub fn param(name: &str, ty: ValueType, required: bool) -> ParamSpec {
    ParamSpec {
        name: name.to_string(),
        ty,
        required,
        default: None,
        description: String::new(),
    }
}

pub fn after(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}
