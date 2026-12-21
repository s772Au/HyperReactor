//! Publish-time validation: every rule that decides whether a definition may
//! become an immutable, callable macro version.
//!
//! `compile` checks a definition and, when it passes, returns the execution
//! plan the runner uses: step indices, the dependencies each step waits for
//! and the branch gates that may skip it. Nothing is registered unless the
//! whole definition passes. See `docs/MACROS.md`.

use std::collections::HashMap;

use serde_json::Value;

use super::def::{
    Capability, FIXED_ID_KEYS, MacroDef, Predicate, RefKind, RightsSpec, Step, StepBody,
    TemplateRef, ValueTemplate, ValueType, intrinsic_rights, is_label, is_name, is_target_type,
    MAX_COUNTER, MAX_DESCRIPTION_LEN, MAX_ID_LEN, MAX_INVOCATIONS, MAX_LABEL_LEN, MAX_NAME_LEN,
    MAX_PARAMS, MAX_STEPS, MAX_WALL_MS,
};
use crate::contract::config::Ring;

/// Why a definition may not be published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invalid {
    BadId(String),
    BadName(String),
    BadOwner(String),
    BadDescription,
    ZeroVersion,
    TooManyParams { count: usize, max: usize },
    BadParamName(String),
    DuplicateParam(String),
    RequiredWithDefault(String),
    DefaultType { param: String, declared: ValueType },
    /// A parameter that may carry an object or a collection must be supplied
    /// by the caller: a default would smuggle a fixed observation in.
    DefaultNotAllowed { param: String, ty: ValueType },
    NoSteps,
    TooManySteps { count: usize, max: usize },
    BadStepId(String),
    DuplicateStep(String),
    UnknownStep { step: String, reference: String },
    StepCycle { step: String },
    BadBudget { field: &'static str },
    /// The macro declares steps of this kind but its budget allows none.
    BudgetMissing { field: &'static str, steps: u32 },
    ModelStepWithoutBudget { step: String },
    ModelStepInReactor { step: String },
    EffectOutOfScope { step: String, op: String },
    ResourceOutOfScope { step: String, resource: String },
    HighRiskOutsideScope { step: String, op: String },
    /// The action is not one the kernel can bind to permission bits.
    UnknownAction { step: String, op: String },
    /// The step does not declare a permission bit its kind always needs.
    RightsMissing { step: String, missing: Capability },
    /// `required_rights` is not exactly the union of the step rights.
    RequiredRightsMismatch { declared: RightsSpec, union: RightsSpec },
    RightsOutsideScope { step: String, missing: Capability },
    FixedTarget { step: String },
    /// The target names a parameter that carries a default.
    TargetParamWithDefault { step: String, param: String },
    /// The target is not a position, a tracked object or a collection.
    TargetType { step: String, detail: String },
    BadTemplate { step: String, detail: String },
    UnknownParam { step: String, param: String },
    StepWithoutOutput { step: String, reference: String },
    BadPredicate { step: String, detail: String },
    BadBranch { step: String, detail: String },
    BadScope { detail: String },
    BadDataScope { detail: String },
    BadLifetime { detail: String },
    NoReturn,
    AmbiguousReturn { count: usize },
    ReturnType { declared: ValueType, found: ValueType },
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadId(id) => write!(f, "bad macro id `{id}`"),
            Self::BadName(name) => write!(f, "bad macro name `{name}`"),
            Self::BadOwner(owner) => write!(f, "bad owner label `{owner}`"),
            Self::BadDescription => f.write_str("the description is too long"),
            Self::ZeroVersion => f.write_str("a version starts at 1"),
            Self::TooManyParams { count, max } => {
                write!(f, "{count} parameters exceed the limit of {max}")
            }
            Self::BadParamName(name) => write!(f, "bad parameter name `{name}`"),
            Self::DuplicateParam(name) => write!(f, "parameter `{name}` is declared twice"),
            Self::RequiredWithDefault(name) => {
                write!(f, "required parameter `{name}` must not carry a default")
            }
            Self::DefaultType { param, declared } => {
                write!(f, "the default of `{param}` is not a {declared:?}")
            }
            Self::DefaultNotAllowed { param, ty } => {
                write!(f, "parameter `{param}` of type {ty:?} must be supplied by the caller and carries no default")
            }
            Self::NoSteps => f.write_str("a macro needs at least one step"),
            Self::TooManySteps { count, max } => write!(f, "{count} steps exceed the limit of {max}"),
            Self::BadStepId(id) => write!(f, "bad step id `{id}`"),
            Self::DuplicateStep(id) => write!(f, "step `{id}` is declared twice"),
            Self::UnknownStep { step, reference } => {
                write!(f, "step `{step}` refers to unknown step `{reference}`")
            }
            Self::StepCycle { step } => write!(f, "step `{step}` closes a dependency cycle"),
            Self::BadBudget { field } => write!(f, "budget field `{field}` is out of range"),
            Self::BudgetMissing { field, steps } => {
                write!(f, "{steps} steps of this kind, but the budget allows no `{field}`")
            }
            Self::ModelStepWithoutBudget { step } => {
                write!(f, "model step `{step}` needs a budget of at least one model round")
            }
            Self::ModelStepInReactor { step } => {
                write!(f, "model step `{step}` may not run in a Ring 2 macro")
            }
            Self::EffectOutOfScope { step, op } => {
                write!(f, "step `{step}` uses action `{op}` outside the effect scope")
            }
            Self::ResourceOutOfScope { step, resource } => {
                write!(f, "step `{step}` touches resource `{resource}` outside the effect scope")
            }
            Self::HighRiskOutsideScope { step, op } => {
                write!(f, "step `{step}` declares high-risk action `{op}` outside the effect scope")
            }
            Self::UnknownAction { step, op } => {
                write!(f, "step `{step}` uses action `{op}`, which the kernel cannot bind to permission bits")
            }
            Self::RightsMissing { step, missing } => {
                write!(f, "step `{step}` does not declare `{missing}`, which its kind always needs")
            }
            Self::RequiredRightsMismatch { declared, union } => {
                write!(
                    f,
                    "required_rights {declared:?} is not the union of the step rights {union:?}"
                )
            }
            Self::RightsOutsideScope { step, missing } => {
                write!(f, "step `{step}` needs `{missing}` which the macro does not declare")
            }
            Self::FixedTarget { step } => write!(
                f,
                "step `{step}` targets a fixed observation instead of a parameter, a tracking reference or a dynamic set"
            ),
            Self::TargetParamWithDefault { step, param } => {
                write!(f, "step `{step}` targets parameter `{param}`, which carries a default")
            }
            Self::TargetType { step, detail } => {
                write!(f, "step `{step}` has a target of the wrong type: {detail}")
            }
            Self::BadTemplate { step, detail } => write!(f, "step `{step}` has a bad template: {detail}"),
            Self::UnknownParam { step, param } => {
                write!(f, "step `{step}` refers to unknown parameter `{param}`")
            }
            Self::StepWithoutOutput { step, reference } => {
                write!(f, "step `{step}` reads the output of `{reference}`, which declares none")
            }
            Self::BadPredicate { step, detail } => write!(f, "step `{step}` has a bad predicate: {detail}"),
            Self::BadBranch { step, detail } => write!(f, "branch `{step}` is malformed: {detail}"),
            Self::BadScope { detail } => write!(f, "bad effect scope: {detail}"),
            Self::BadDataScope { detail } => write!(f, "bad data scope: {detail}"),
            Self::BadLifetime { detail } => write!(f, "bad lifetime: {detail}"),
            Self::NoReturn => f.write_str("a macro needs exactly one return step"),
            Self::AmbiguousReturn { count } => write!(f, "{count} return steps, expected one"),
            Self::ReturnType { declared, found } => {
                write!(f, "the return step delivers {found:?}, the macro declares {declared:?}")
            }
        }
    }
}

impl std::error::Error for Invalid {}

/// A branch gate: `branch` decides whether the step runs at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    pub branch: usize,
    /// `Some(true)` for the `then` side, `Some(false)` for `otherwise`, `None`
    /// when the step is named by both sides and runs either way.
    pub side: Option<bool>,
}

/// One step of a compiled macro.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedStep {
    pub id: String,
    /// Steps that must have succeeded before this one starts: `after` and every
    /// `{"$step": id}` this step reads.
    pub after: Vec<usize>,
    /// Steps that must have reached any terminal state: every
    /// `{"$step.ok": id}` this step reads.
    pub terminal: Vec<usize>,
    /// Branches that gate this step.
    pub gates: Vec<Gate>,
}

/// The validated shape of one macro version. Built once at publish time and
/// reused by every invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<PlannedStep>,
    pub index: HashMap<String, usize>,
    /// Index of the single return step.
    pub returns: usize,
    pub effect_steps: u32,
    pub program_steps: u32,
    pub model_steps: u32,
    /// Whether the macro may produce a high-risk effect.
    pub high_risk: bool,
}

impl Plan {
    pub fn step(&self, id: &str) -> Option<usize> {
        self.index.get(id).copied()
    }
}

/// Declared types, for template inference.
struct Types<'a> {
    params: HashMap<&'a str, &'a super::def::ParamSpec>,
    outputs: HashMap<&'a str, ValueType>,
}

/// Check a definition and build its execution plan.
pub fn compile(def: &MacroDef) -> Result<Plan, Invalid> {
    check_identity(def)?;
    let types = check_params(def)?;
    check_budget(def)?;
    check_scope(def)?;
    check_lifetime(def)?;

    if def.steps.is_empty() {
        return Err(Invalid::NoSteps);
    }
    if def.steps.len() > MAX_STEPS {
        return Err(Invalid::TooManySteps {
            count: def.steps.len(),
            max: MAX_STEPS,
        });
    }

    let mut index: HashMap<String, usize> = HashMap::new();
    for (position, step) in def.steps.iter().enumerate() {
        if !is_label(&step.id, MAX_LABEL_LEN) {
            return Err(Invalid::BadStepId(step.id.clone()));
        }
        if index.insert(step.id.clone(), position).is_some() {
            return Err(Invalid::DuplicateStep(step.id.clone()));
        }
    }

    let mut planned: Vec<PlannedStep> = Vec::with_capacity(def.steps.len());
    let mut returns: Vec<usize> = Vec::new();
    let mut effect_steps = 0u32;
    let mut program_steps = 0u32;
    let mut model_steps = 0u32;
    let mut high_risk = def.effects.allow_high_risk;
    let mut union = RightsSpec::default();

    for (position, step) in def.steps.iter().enumerate() {
        let mut refs: Vec<TemplateRef> = Vec::new();
        check_step(def, step, &types, &mut refs)?;
        // A step that touches anything outside the kernel declares the bits its
        // kind always needs, so an empty `rights` can never widen the caller.
        if let Some(missing) = intrinsic_missing(step) {
            return Err(Invalid::RightsMissing {
                step: step.id.clone(),
                missing,
            });
        }
        if let Some(missing) = def.required_rights.missing(&step.rights) {
            return Err(Invalid::RightsOutsideScope {
                step: step.id.clone(),
                missing,
            });
        }
        union = RightsSpec::new(union.bits().iter().copied().chain(step.rights.bits().iter().copied()));
        if let Some(output) = &step.output
            && !is_label(&output.name, MAX_LABEL_LEN)
        {
            return Err(Invalid::BadTemplate {
                step: step.id.clone(),
                detail: format!("bad output name `{}`", output.name),
            });
        }

        let mut after = Vec::new();
        for reference in &step.after {
            let Some(&target) = index.get(reference) else {
                return Err(Invalid::UnknownStep {
                    step: step.id.clone(),
                    reference: reference.clone(),
                });
            };
            push_unique(&mut after, target);
        }
        let mut terminal = Vec::new();
        for reference in &refs {
            let target = match reference.kind {
                RefKind::Param | RefKind::Set => continue,
                RefKind::Step | RefKind::StepOk => {
                    index.get(&reference.name).copied().ok_or_else(|| Invalid::UnknownStep {
                        step: step.id.clone(),
                        reference: reference.name.clone(),
                    })?
                }
            };
            if reference.kind == RefKind::Step {
                if !types.outputs.contains_key(reference.name.as_str()) {
                    return Err(Invalid::StepWithoutOutput {
                        step: step.id.clone(),
                        reference: reference.name.clone(),
                    });
                }
                push_unique(&mut after, target);
            } else {
                push_unique(&mut terminal, target);
            }
        }

        match &step.body {
            StepBody::Effect(effect) => {
                effect_steps += 1;
                high_risk |= effect.high_risk;
            }
            StepBody::Program(_) => program_steps += 1,
            StepBody::Model(_) => model_steps += 1,
            StepBody::Return(_) => returns.push(position),
            StepBody::Branch(_) | StepBody::Signal(_) => {}
        }

        planned.push(PlannedStep {
            id: step.id.clone(),
            after,
            terminal,
            gates: Vec::new(),
        });
    }

    // The macro declares exactly what its steps need: no more, no less.
    if !same_bits(&def.required_rights, &union) {
        return Err(Invalid::RequiredRightsMismatch {
            declared: def.required_rights.clone(),
            union,
        });
    }

    // A gated step waits for every branch that names it.
    for (branch, step) in def.steps.iter().enumerate() {
        let StepBody::Branch(body) = &step.body else {
            continue;
        };
        for reference in body.then.iter().chain(body.otherwise.iter()) {
            let Some(&gated) = index.get(reference) else {
                return Err(Invalid::UnknownStep {
                    step: step.id.clone(),
                    reference: reference.clone(),
                });
            };
            let side = branch_side(def, branch, gated);
            match planned[gated].gates.iter_mut().find(|gate| gate.branch == branch) {
                Some(gate) => {
                    if gate.side != side {
                        gate.side = None;
                    }
                }
                None => planned[gated].gates.push(Gate { branch, side }),
            }
        }
    }

    if let Some(step) = find_cycle(&planned) {
        return Err(Invalid::StepCycle { step });
    }

    match returns.len() {
        0 => return Err(Invalid::NoReturn),
        1 => {}
        count => return Err(Invalid::AmbiguousReturn { count }),
    }
    let returns = returns[0];
    if let StepBody::Return(step) = &def.steps[returns].body {
        let found = infer(&step.value, &def.steps[returns].id, &types)?;
        if !def.returns.accepts_type(found) {
            return Err(Invalid::ReturnType {
                declared: def.returns,
                found,
            });
        }
    }

    // Per-kind counters are enforced at run time, not by comparing the declared
    // step count: a branch may leave most of the declared steps unused, so the
    // static count is not what one invocation consumes. A kind the macro does
    // declare must still have a budget above zero.
    check_budget_covers(def, effect_steps, program_steps)?;

    Ok(Plan {
        steps: planned,
        index,
        returns,
        effect_steps,
        program_steps,
        model_steps,
        high_risk,
    })
}

/// Which side of `branch` the step at `gated` is on.
fn branch_side(def: &MacroDef, branch: usize, gated: usize) -> Option<bool> {
    let StepBody::Branch(step) = &def.steps[branch].body else {
        return None;
    };
    let id = &def.steps[gated].id;
    match (step.then.contains(id), step.otherwise.contains(id)) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        _ => None,
    }
}

fn push_unique(list: &mut Vec<usize>, value: usize) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn check_identity(def: &MacroDef) -> Result<(), Invalid> {
    if !is_label(&def.id, MAX_ID_LEN) {
        return Err(Invalid::BadId(def.id.clone()));
    }
    if !is_name(&def.name, MAX_NAME_LEN) {
        return Err(Invalid::BadName(def.name.clone()));
    }
    if !is_name(&def.owner, MAX_NAME_LEN) {
        return Err(Invalid::BadOwner(def.owner.clone()));
    }
    if def.description.len() > MAX_DESCRIPTION_LEN {
        return Err(Invalid::BadDescription);
    }
    if def.version == 0 {
        return Err(Invalid::ZeroVersion);
    }
    Ok(())
}

fn check_params(def: &MacroDef) -> Result<Types<'_>, Invalid> {
    if def.params.len() > MAX_PARAMS {
        return Err(Invalid::TooManyParams {
            count: def.params.len(),
            max: MAX_PARAMS,
        });
    }
    let mut params: HashMap<&str, &super::def::ParamSpec> = HashMap::new();
    for param in &def.params {
        if !is_label(&param.name, MAX_LABEL_LEN) {
            return Err(Invalid::BadParamName(param.name.clone()));
        }
        if params.insert(param.name.as_str(), param).is_some() {
            return Err(Invalid::DuplicateParam(param.name.clone()));
        }
        if param.required && param.default.is_some() {
            return Err(Invalid::RequiredWithDefault(param.name.clone()));
        }
        // A default of these types can carry an object or a collection, and a
        // target must never resolve to something the definition fixed.
        if param.default.is_some()
            && matches!(
                param.ty,
                ValueType::ObjectRef | ValueType::List | ValueType::Map | ValueType::Any
            )
        {
            return Err(Invalid::DefaultNotAllowed {
                param: param.name.clone(),
                ty: param.ty,
            });
        }
        if let Some(default) = &param.default
            && !param.ty.accepts(default)
        {
            return Err(Invalid::DefaultType {
                param: param.name.clone(),
                declared: param.ty,
            });
        }
    }
    let outputs = def
        .steps
        .iter()
        .filter_map(|step| step.output.as_ref().map(|output| (step.id.as_str(), output.ty)))
        .collect();
    Ok(Types { params, outputs })
}

fn check_budget(def: &MacroDef) -> Result<(), Invalid> {
    let budget = &def.budget;
    if budget.max_steps == 0 || budget.max_steps as usize > MAX_STEPS {
        return Err(Invalid::BadBudget { field: "max_steps" });
    }
    if budget.max_effects > MAX_COUNTER {
        return Err(Invalid::BadBudget { field: "max_effects" });
    }
    if budget.max_program_calls > MAX_COUNTER {
        return Err(Invalid::BadBudget { field: "max_program_calls" });
    }
    if budget.max_model_rounds > MAX_COUNTER {
        return Err(Invalid::BadBudget { field: "max_model_rounds" });
    }
    if budget.max_wall_ms == 0 || budget.max_wall_ms > MAX_WALL_MS {
        return Err(Invalid::BadBudget { field: "max_wall_ms" });
    }
    Ok(())
}

/// A macro that declares steps of a kind must be able to run at least one of
/// them: a budget of zero for a kind it uses is a definition error, not a
/// runtime surprise. A kind it does not use may leave its budget at zero.
fn check_budget_covers(def: &MacroDef, effects: u32, programs: u32) -> Result<(), Invalid> {
    if effects > 0 && def.effects.effect_limit(&def.budget) == 0 {
        return Err(Invalid::BudgetMissing {
            field: "max_effects",
            steps: effects,
        });
    }
    if programs > 0 && def.budget.max_program_calls == 0 {
        return Err(Invalid::BudgetMissing {
            field: "max_program_calls",
            steps: programs,
        });
    }
    Ok(())
}

fn check_scope(def: &MacroDef) -> Result<(), Invalid> {
    check_names(&def.effects.actions, "action")?;
    check_names(&def.effects.resources, "resource")?;
    if def.effects.max_effects > MAX_COUNTER {
        return Err(Invalid::BadScope {
            detail: format!("max_effects exceeds {MAX_COUNTER}"),
        });
    }
    let scope = &def.data_scope;
    check_names(&scope.services, "service")?;
    check_names(&scope.origins, "origin")?;
    check_names(&scope.denied_origins, "denied origin")?;
    if let Some(origin) = scope.origins.iter().find(|o| scope.denied_origins.contains(o)) {
        return Err(Invalid::BadDataScope {
            detail: format!("origin `{origin}` is both allowed and denied"),
        });
    }
    if scope.max_bytes == Some(0) {
        return Err(Invalid::BadDataScope {
            detail: "max_bytes must be greater than zero".to_string(),
        });
    }
    Ok(())
}

fn check_names(names: &[String], what: &str) -> Result<(), Invalid> {
    for (position, name) in names.iter().enumerate() {
        if !is_name(name, MAX_NAME_LEN) {
            return Err(Invalid::BadScope {
                detail: format!("bad {what} name `{name}`"),
            });
        }
        if names[..position].contains(name) {
            return Err(Invalid::BadScope {
                detail: format!("{what} `{name}` is listed twice"),
            });
        }
    }
    Ok(())
}

fn check_lifetime(def: &MacroDef) -> Result<(), Invalid> {
    if def.lifetime.ttl_ms == Some(0) {
        return Err(Invalid::BadLifetime {
            detail: "ttl_ms must be greater than zero".to_string(),
        });
    }
    match def.lifetime.max_invocations {
        Some(0) => Err(Invalid::BadLifetime {
            detail: "max_invocations must be greater than zero".to_string(),
        }),
        Some(max) if max > MAX_INVOCATIONS => Err(Invalid::BadLifetime {
            detail: format!("max_invocations exceeds {MAX_INVOCATIONS}"),
        }),
        _ => Ok(()),
    }
}

/// Collect the placeholders of one template and check that every one of them
/// names something real. `allow_set` admits `{"$set": ...}`, which only an
/// effect target may use.
fn collect(
    template: &ValueTemplate,
    path: &str,
    allow_set: bool,
    step: &str,
    types: &Types<'_>,
    refs: &mut Vec<TemplateRef>,
) -> Result<(), Invalid> {
    let found = template.references(path).map_err(|error| Invalid::BadTemplate {
        step: step.to_string(),
        detail: error.to_string(),
    })?;
    for reference in &found {
        match reference.kind {
            RefKind::Param => {
                if !types.params.contains_key(reference.name.as_str()) {
                    return Err(Invalid::UnknownParam {
                        step: step.to_string(),
                        param: reference.name.clone(),
                    });
                }
            }
            RefKind::Set if !allow_set => {
                return Err(Invalid::BadTemplate {
                    step: step.to_string(),
                    detail: format!(
                        "`$set` is only allowed in an effect target, found at {}",
                        reference.path
                    ),
                });
            }
            RefKind::Set | RefKind::Step | RefKind::StepOk => {}
        }
    }
    refs.extend(found);
    Ok(())
}

/// Check the rules that belong to one step and collect its placeholders.
fn check_step(
    def: &MacroDef,
    step: &Step,
    types: &Types<'_>,
    refs: &mut Vec<TemplateRef>,
) -> Result<(), Invalid> {
    let id = step.id.as_str();
    match &step.body {
        StepBody::Effect(effect) => {
            if !is_name(&effect.op, MAX_NAME_LEN) {
                return Err(Invalid::BadTemplate {
                    step: id.to_string(),
                    detail: format!("bad action name `{}`", effect.op),
                });
            }
            // Only an action the kernel can bind to permission bits may be
            // used; `rights` is then checked against the bits it needs.
            if intrinsic_rights(&effect.op).is_none() {
                return Err(Invalid::UnknownAction {
                    step: id.to_string(),
                    op: effect.op.clone(),
                });
            }
            if !def.effects.actions.contains(&effect.op) {
                return Err(Invalid::EffectOutOfScope {
                    step: id.to_string(),
                    op: effect.op.clone(),
                });
            }
            if effect.resources.is_empty() {
                return Err(Invalid::ResourceOutOfScope {
                    step: id.to_string(),
                    resource: "<none declared>".to_string(),
                });
            }
            for resource in &effect.resources {
                if !def.effects.resources.contains(resource) {
                    return Err(Invalid::ResourceOutOfScope {
                        step: id.to_string(),
                        resource: resource.clone(),
                    });
                }
            }
            if effect.high_risk && !def.effects.allow_high_risk {
                return Err(Invalid::HighRiskOutsideScope {
                    step: id.to_string(),
                    op: effect.op.clone(),
                });
            }
            if let Some(target) = &effect.target {
                check_target(target, id, types, refs)?;
            }
            collect(&effect.args, "args", false, id, types, refs)?;
        }
        StepBody::Program(program) => {
            if !is_name(&program.program, MAX_NAME_LEN) || !is_label(&program.function, MAX_LABEL_LEN) {
                return Err(Invalid::BadTemplate {
                    step: id.to_string(),
                    detail: "bad program or function name".to_string(),
                });
            }
            collect(&program.args, "args", false, id, types, refs)?;
        }
        StepBody::Signal(signal) => {
            collect(&signal.route, "route", false, id, types, refs)?;
            collect(&signal.payload, "payload", false, id, types, refs)?;
        }
        StepBody::Branch(branch) => {
            if branch.then.is_empty() && branch.otherwise.is_empty() {
                return Err(Invalid::BadBranch {
                    step: id.to_string(),
                    detail: "a branch needs at least one step on either side".to_string(),
                });
            }
            check_predicate(&branch.predicate, id, types, refs)?;
        }
        StepBody::Model(model) => {
            if def.budget.max_model_rounds == 0 {
                return Err(Invalid::ModelStepWithoutBudget {
                    step: id.to_string(),
                });
            }
            if def.ring == Ring::Reactor {
                return Err(Invalid::ModelStepInReactor {
                    step: id.to_string(),
                });
            }
            collect(&model.prompt, "prompt", false, id, types, refs)?;
            for (position, input) in model.inputs.iter().enumerate() {
                collect(input, &format!("inputs[{position}]"), false, id, types, refs)?;
            }
        }
        StepBody::Return(step) => collect(&step.value, "value", false, id, types, refs)?,
    }
    Ok(())
}

fn predicate_refs(
    template: &ValueTemplate,
    path: &str,
    step: &str,
    types: &Types<'_>,
    refs: &mut Vec<TemplateRef>,
) -> Result<Vec<TemplateRef>, Invalid> {
    let found = template.references(path).map_err(|error| Invalid::BadPredicate {
        step: step.to_string(),
        detail: error.to_string(),
    })?;
    for reference in &found {
        match reference.kind {
            RefKind::Param => {
                if !types.params.contains_key(reference.name.as_str()) {
                    return Err(Invalid::BadPredicate {
                        step: step.to_string(),
                        detail: format!("unknown parameter `{}`", reference.name),
                    });
                }
            }
            RefKind::Set => {
                return Err(Invalid::BadPredicate {
                    step: step.to_string(),
                    detail: "`$set` is only allowed in an effect target".to_string(),
                });
            }
            RefKind::Step | RefKind::StepOk => {}
        }
    }
    refs.extend(found.iter().cloned());
    Ok(found)
}

fn check_predicate(
    predicate: &Predicate,
    step: &str,
    types: &Types<'_>,
    refs: &mut Vec<TemplateRef>,
) -> Result<(), Invalid> {
    match predicate {
        Predicate::Cmp { op, left, right } => {
            let a = predicate_refs(left, "left", step, types, refs)?;
            let b = predicate_refs(right, "right", step, types, refs)?;
            if a.is_empty() && b.is_empty() && !op.is_equality() {
                let left_type = infer(left, step, types)?;
                let right_type = infer(right, step, types)?;
                if !ordered(left_type, right_type) {
                    return Err(Invalid::BadPredicate {
                        step: step.to_string(),
                        detail: format!(
                            "`{}` cannot order {left_type:?} against {right_type:?}",
                            op.as_str()
                        ),
                    });
                }
            }
        }
        Predicate::Exists { value } => {
            predicate_refs(value, "value", step, types, refs)?;
        }
        Predicate::And(items) | Predicate::Or(items) => {
            if items.is_empty() {
                return Err(Invalid::BadPredicate {
                    step: step.to_string(),
                    detail: "an empty conjunction or disjunction".to_string(),
                });
            }
            for item in items {
                check_predicate(item, step, types, refs)?;
            }
        }
        Predicate::Not(inner) => check_predicate(inner, step, types, refs)?,
    }
    Ok(())
}

fn ordered(left: ValueType, right: ValueType) -> bool {
    let numeric = |ty: ValueType| matches!(ty, ValueType::Int | ValueType::Float);
    (numeric(left) && numeric(right)) || (left == ValueType::Text && right == ValueType::Text)
}

/// The first permission bit a step must declare because of what it is.
fn intrinsic_missing(step: &Step) -> Option<Capability> {
    let needed = match &step.body {
        StepBody::Effect(effect) => intrinsic_rights(&effect.op)?,
        // Calling a program also signals its Trigger; the host enforces the
        // live caller's SIGNAL at invocation time, so the definition and its
        // publisher must declare it as well as RUN.
        StepBody::Program(_) => RightsSpec::new([Capability::Run, Capability::Signal]),
        StepBody::Signal(_) => RightsSpec::new([Capability::Signal]),
        StepBody::Model(_) => RightsSpec::new([Capability::Inference]),
        StepBody::Branch(_) | StepBody::Return(_) => return None,
    };
    step.rights.missing(&needed)
}

/// Whether two rights sets hold the same bits.
fn same_bits(left: &RightsSpec, right: &RightsSpec) -> bool {
    left.bits().len() == right.bits().len() && left.covers(right)
}

/// The structural rule for an effect target: the whole target is exactly one
/// placeholder object, and nothing inside it pins an observation.
fn check_target(
    target: &ValueTemplate,
    step: &str,
    types: &Types<'_>,
    refs: &mut Vec<TemplateRef>,
) -> Result<(), Invalid> {
    let fixed = || Invalid::FixedTarget {
        step: step.to_string(),
    };
    let bad = |detail: String| Invalid::BadTemplate {
        step: step.to_string(),
        detail,
    };
    let Value::Object(map) = target.as_value() else {
        return Err(fixed());
    };
    let Some((key, inner)) = map.iter().next() else {
        return Err(fixed());
    };
    if map.len() != 1 {
        return Err(fixed());
    }
    match key.as_str() {
        "$param" => {
            let name = inner
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| bad("`$param` takes a parameter name".to_string()))?;
            let Some(param) = types.params.get(name) else {
                return Err(Invalid::UnknownParam {
                    step: step.to_string(),
                    param: name.to_string(),
                });
            };
            if param.default.is_some() {
                return Err(Invalid::TargetParamWithDefault {
                    step: step.to_string(),
                    param: name.to_string(),
                });
            }
            if !is_target_type(param.ty) {
                return Err(Invalid::TargetType {
                    step: step.to_string(),
                    detail: format!(
                        "parameter `{name}` is {:?}; a target is a point, an object reference or a collection",
                        param.ty
                    ),
                });
            }
            refs.push(TemplateRef {
                kind: RefKind::Param,
                name: name.to_string(),
                path: "target".to_string(),
            });
            Ok(())
        }
        "$step" => {
            let name = inner
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| bad("`$step` takes a step id".to_string()))?;
            let Some(&ty) = types.outputs.get(name) else {
                return Err(Invalid::StepWithoutOutput {
                    step: step.to_string(),
                    reference: name.to_string(),
                });
            };
            if !is_target_type(ty) {
                return Err(Invalid::TargetType {
                    step: step.to_string(),
                    detail: format!(
                        "the output of `{name}` is {ty:?}; a target is a point, an object reference or a collection"
                    ),
                });
            }
            refs.push(TemplateRef {
                kind: RefKind::Step,
                name: name.to_string(),
                path: "target".to_string(),
            });
            Ok(())
        }
        "$set" => {
            refs.push(TemplateRef {
                kind: RefKind::Set,
                name: String::new(),
                path: "target".to_string(),
            });
            check_set_query(inner, step, types, refs)
        }
        "$step.ok" => Err(bad(
            "a target is a parameter, a step output or a dynamic set, not a step result flag"
                .to_string(),
        )),
        _ => Err(fixed()),
    }
}

/// A dynamic-set query may not pin an observation: no number, no string that
/// carries one, no id-shaped key, and it only reads collection parameters.
fn check_set_query(
    value: &Value,
    step: &str,
    types: &Types<'_>,
    refs: &mut Vec<TemplateRef>,
) -> Result<(), Invalid> {
    let fixed = || Invalid::FixedTarget {
        step: step.to_string(),
    };
    match value {
        Value::Number(_) => Err(fixed()),
        Value::String(text) => {
            if text.bytes().any(|b| b.is_ascii_digit()) {
                Err(fixed())
            } else {
                Ok(())
            }
        }
        Value::Bool(_) | Value::Null => Ok(()),
        Value::Array(items) => {
            for item in items {
                check_set_query(item, step, types, refs)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            if let Some((key, inner)) = map.iter().find(|(key, _)| key.starts_with('$')) {
                if map.len() != 1 {
                    return Err(Invalid::BadTemplate {
                        step: step.to_string(),
                        detail: format!("placeholder object `{key}` mixes other keys"),
                    });
                }
                if key != "$param" {
                    return Err(Invalid::BadTemplate {
                        step: step.to_string(),
                        detail: format!("`$set` may only read collection parameters, found `{key}`"),
                    });
                }
                let name = inner
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| Invalid::BadTemplate {
                        step: step.to_string(),
                        detail: "`$param` takes a parameter name".to_string(),
                    })?;
                let Some(param) = types.params.get(name) else {
                    return Err(Invalid::UnknownParam {
                        step: step.to_string(),
                        param: name.to_string(),
                    });
                };
                if !matches!(param.ty, ValueType::List | ValueType::Map) {
                    return Err(Invalid::TargetType {
                        step: step.to_string(),
                        detail: format!(
                            "`$set` may only read collection parameters, `{name}` is {:?}",
                            param.ty
                        ),
                    });
                }
                refs.push(TemplateRef {
                    kind: RefKind::Param,
                    name: name.to_string(),
                    path: "target.$set".to_string(),
                });
                return Ok(());
            }
            for (key, value) in map {
                if FIXED_ID_KEYS.contains(&key.as_str()) {
                    return Err(fixed());
                }
                check_set_query(value, step, types, refs)?;
            }
            Ok(())
        }
    }
}

/// The static type a template delivers once every placeholder is resolved.
fn infer(template: &ValueTemplate, step: &str, types: &Types<'_>) -> Result<ValueType, Invalid> {
    let bad = |detail: String| Invalid::BadTemplate {
        step: step.to_string(),
        detail,
    };
    match template.as_value() {
        Value::Null => Ok(ValueType::Any),
        Value::Bool(_) => Ok(ValueType::Bool),
        Value::Number(number) if number.is_i64() || number.is_u64() => Ok(ValueType::Int),
        Value::Number(_) => Ok(ValueType::Float),
        Value::String(_) => Ok(ValueType::Text),
        Value::Array(_) => Ok(ValueType::List),
        Value::Object(map) => {
            let Some((key, inner)) = map.iter().find(|(key, _)| key.starts_with('$')) else {
                // A literal `{"x": n, "y": n}` is a point, not a map.
                if is_point_object(map) {
                    return Ok(ValueType::Point);
                }
                return Ok(ValueType::Map);
            };
            if map.len() != 1 {
                return Err(bad(format!("placeholder object `{key}` mixes other keys")));
            }
            match key.as_str() {
                "$param" => inner
                    .as_str()
                    .and_then(|name| types.params.get(name).map(|param| param.ty))
                    .ok_or_else(|| bad("unknown parameter placeholder".to_string())),
                "$step" => inner
                    .as_str()
                    .and_then(|name| types.outputs.get(name).copied())
                    .ok_or_else(|| bad(format!("step `{inner}` declares no output"))),
                "$step.ok" => Ok(ValueType::Bool),
                "$set" => Ok(ValueType::Any),
                other => Err(bad(format!("unknown placeholder key `{other}`"))),
            }
        }
    }
}

fn is_point_object(map: &serde_json::Map<String, Value>) -> bool {
    let finite = |value: Option<&Value>| {
        matches!(value, Some(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite))
    };
    map.len() == 2 && finite(map.get("x")) && finite(map.get("y"))
}

/// The first step that closes a dependency cycle, if there is one.
fn find_cycle(steps: &[PlannedStep]) -> Option<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        Open,
        Active,
        Closed,
    }
    fn visit(at: usize, steps: &[PlannedStep], marks: &mut [Mark]) -> Option<usize> {
        marks[at] = Mark::Active;
        let edges = steps[at]
            .after
            .iter()
            .chain(steps[at].terminal.iter())
            .chain(steps[at].gates.iter().map(|gate| &gate.branch));
        for &next in edges {
            match marks[next] {
                Mark::Active => return Some(at),
                Mark::Open => {
                    if let Some(found) = visit(next, steps, marks) {
                        return Some(found);
                    }
                }
                Mark::Closed => {}
            }
        }
        marks[at] = Mark::Closed;
        None
    }
    let mut marks = vec![Mark::Open; steps.len()];
    for start in 0..steps.len() {
        if marks[start] == Mark::Open
            && let Some(found) = visit(start, steps, &mut marks)
        {
            return Some(steps[found].id.clone());
        }
    }
    None
}
