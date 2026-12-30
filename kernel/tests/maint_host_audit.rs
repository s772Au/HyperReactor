//! Regression tests for the Host runtime maintenance audit (2026-12-30).
//! Public checkpoint and Goals ledger surfaces only; each test pins one
//! concrete fail-closed correctness fix from the audit.

#[test]
fn checkpoint_schema_version_outside_u32_does_not_truncate_into_v0() {
    use hyperreactor_kernel::checkpoint::{CheckpointPayload, HarnessCheckpoint, decode_envelope, hex_bytes};
    use serde_json::json;
    let payload = CheckpointPayload {
        schema_version: 1,
        revision: 1,
        saved_at_us: 0,
        archive: Default::default(),
        kernel: Default::default(),
        harness: HarnessCheckpoint {
            configs: Vec::new(),
            states: Vec::new(),
            clearance: Default::default(),
            classes: None,
            extra: Vec::new(),
            clock: 0,
        },
        permissions: Default::default(),
        macros: Default::default(),
        host: Default::default(),
        pending: Default::default(),
    };
    let envelope = payload.seal().expect("seals");
    let mut value = serde_json::to_value(&envelope).unwrap();
    value["payload"]["schema_version"] = json!(4_294_967_296u64);
    let canonical = serde_json::to_vec(&value["payload"]).unwrap();
    value["checksum"] = json!(hex_bytes(&hyperreactor_kernel::native::sha256(&canonical)));
    let raw = serde_json::to_vec(&value).unwrap();
    let decoded = decode_envelope(&raw);
    assert!(decoded.is_err(), "schema_version 2^32 must be rejected, not truncated to v0: {:?}", decoded.map(|e| e.payload.schema_version));
}

#[cfg(feature = "sqlite")]
#[test]
fn an_invalid_goal_command_id_is_refused_before_it_poisons_the_ledger() {
    use hyperreactor_kernel::host::goals::{
        AcceptancePolicy, Criterion, Deliverable, EvaluationPlan, EvaluatorRef, EvidenceRequirements,
        GoalBudget, GoalCommandEnvelope, GoalDefinition, GOAL_COMMAND, GOAL_DEFINITION, GoalLedger,
        Lineage, Objective, Origin, Rule, Scope, seal_definition, seal_plan,
    };
    const NOW: u64 = 1_000_000;
    let plan = EvaluationPlan {
        plan_id: "plan-operator-1".into(),
        plan_version: 1,
        evaluator: EvaluatorRef::Operator,
        criteria: vec![Criterion {
            id: "exact_ok".into(),
            statement: "operator attests exact acceptance".into(),
            required: true,
            rule: Rule::Exact { expected: true },
            evidence_requirements: EvidenceRequirements {
                min_refs: 1,
                allowed_kinds: vec!["operator_attestation".into()],
                allowed_trust: vec!["operator_attested".into()],
                max_age_us: None,
                independent_of_candidate: false,
            },
        }],
        acceptance_policy: AcceptancePolicy {
            mode: "operator_only".into(),
            auto_accept: false,
            authorized_acceptors: vec!["operator".into()],
            require_all_required: true,
            require_single_report: true,
            max_report_age_us: None,
        },
        protected_refs: None,
        plan_hash: String::new(),
    };
    let plan = seal_plan(plan).expect("valid plan");
    let def = GoalDefinition {
        record_type: GOAL_DEFINITION.into(),
        goal_id: "goal:phase52-demo".into(),
        version: 1,
        parent_version: None,
        lineage: Lineage { parent_goal_id: None },
        created_at_us: NOW,
        created_by: "operator".into(),
        origin: Origin { kind: "operator".into(), actor: "operator".into(), ref_: None },
        owner: "operator".into(),
        scope: Scope { namespace: "local".into(), entries: Vec::new() },
        objective: Objective {
            statement: "operator attested offline goal".into(),
            deliverables: vec![Deliverable { id: "d1".into(), description: "deliverable".into(), required: true }],
            non_goals: None,
        },
        evaluation: plan,
        budget: GoalBudget {
            max_iterations: 1,
            max_active_wall_ms: 1_000,
            max_tokens: 1,
            max_cost_micros: None,
            max_attempts_per_iteration: 1,
            max_concurrent_bindings: 1,
            max_no_progress_iterations: 1,
        },
        stop_conditions: Some(Vec::new()),
        definition_hash: String::new(),
    };
    let def = seal_definition(def).expect("valid sealed definition");
    let command = GoalCommandEnvelope {
        record_type: GOAL_COMMAND.into(),
        command_id: "bad command id".into(),
        actor: "operator".into(),
        expected_revision: 0,
        expected_epoch: Some(0),
        action: "CreateProposal".into(),
        payload: serde_json::to_value(&def).unwrap(),
    };
    let root = std::env::temp_dir().join(format!(
        "hr-maint-host-goals-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let path = root.join("goals.sqlite");
    let mut ledger = GoalLedger::open(&path, "operator").expect("open ledger");
    let error = ledger.apply(&command, NOW).expect_err("invalid command_id is refused");
    assert!(error.contains("invalid command_id"), "reason names command_id: {error}");
    assert!(ledger.audit_events().expect("audit").is_empty(), "nothing was recorded");
    drop(ledger);
    let reopened = GoalLedger::open(&path, "operator").expect("ledger remains valid after refusal");
    assert!(reopened.audit_events().expect("audit").is_empty(), "ledger still verifies clean");
    drop(reopened);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn corrupted_runtime_catch_up_debt_fails_closed_without_allocating() {
    use hyperreactor_kernel::{
        Kernel, Rights,
        checkpoint::{
            CheckpointError, KernelCheckpoint, RuntimeCheckpoint, SlotCheckpoint, export_kernel,
            restore_kernel,
        },
        contract::{TriggerConfig, config::{Missed, RpmClass, SourceKind}},
    };
    fn catch_up_config() -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Periodic;
        config.source.period_ms = Some(100);
        config.source.first_ms = Some(100);
        config.schedule.missed = Missed::CatchUp;
        config.schedule.max_catch_up = Some(4);
        config.limits.max_fires = Some(10);
        config.limits.budget.rpm_class = RpmClass::Reserved;
        config
    }
    fn checkpoint_for(config: &TriggerConfig, runtime: RuntimeCheckpoint, fires: u64) -> KernelCheckpoint {
        let slot = SlotCheckpoint {
            slot: 0,
            generation: 1,
            ring: "reactor".into(),
            rights: Rights::ALL.bits(),
            denied_entries: Vec::new(),
            config: serde_json::to_value(config).unwrap(),
            version: 1,
            fires,
            last_fire_us: None,
            created_at_us: 0,
            updated_at_us: 0,
            paused: false,
            pending_grace: false,
            stopped: false,
            naturally_ended: false,
            run_revoked: false,
            terminal: None,
            terminal_at: 0,
            runtime,
            recipe: None,
        };
        KernelCheckpoint { kernel_id: 1, capacity: 1, sequence: 1, clock: 0, slots: vec![slot] }
    }
    let restore = |config: &TriggerConfig, runtime: RuntimeCheckpoint, fires: u64| {
        let cp = checkpoint_for(config, runtime, fires);
        let mut kernel = Kernel::new(1);
        restore_kernel(&mut kernel, &cp)
    };
    let corrupt = |result: Result<Vec<_>, CheckpointError>, needle: &str| {
        let error = result.expect_err("corrupt snapshot is refused");
        assert!(matches!(error, CheckpointError::Corrupt(_)), "corrupt error: {error:?}");
        assert!(error.to_string().contains(needle), "message names {needle}: {error}");
    };

    // The reported OOM shape: owed = u32::MAX with the legacy empty list.
    // A non-catch_up schedule rejects it before any expansion.
    let catch_up = catch_up_config();
    let mut default_config = catch_up_config();
    default_config.schedule.missed = Missed::Skip;
    default_config.schedule.max_catch_up = None;
    corrupt(
        restore(&default_config, RuntimeCheckpoint { owed: u32::MAX, ..Default::default() }, 0),
        "non-catch_up",
    );
    // CatchUp: the hard format ceiling rejects u32::MAX without allocation.
    corrupt(
        restore(&catch_up, RuntimeCheckpoint { owed: u32::MAX, ..Default::default() }, 0),
        "format limit",
    );
    // Legacy empty owed_due list must stay within max_catch_up ...
    corrupt(
        restore(&catch_up, RuntimeCheckpoint { owed: 5, ..Default::default() }, 0),
        "max_catch_up",
    );
    // ... and within max_fires - fires.
    corrupt(
        restore(&catch_up, RuntimeCheckpoint { owed: 6, ..Default::default() }, 5),
        "remaining fires",
    );
    // Non-empty owed_due must agree with owed exactly.
    corrupt(
        restore(&catch_up, RuntimeCheckpoint { owed: 2, owed_due: vec![1], ..Default::default() }, 0),
        "does not match",
    );

    // A valid legacy snapshot (within both bounds) still restores and its
    // catch-up debt is rebuilt from base without rejection.
    let valid_cp = checkpoint_for(
        &catch_up,
        RuntimeCheckpoint { base: 12_345, owed: 3, ..Default::default() },
        0,
    );
    let mut restored = Kernel::new(1);
    restore_kernel(&mut restored, &valid_cp).expect("valid legacy catch-up debt restores");
    let exported = export_kernel(&restored).unwrap();
    assert_eq!(exported.slots.len(), 1);
    assert_eq!(exported.slots[0].runtime.owed, 3);
    assert_eq!(exported.slots[0].runtime.owed_due, vec![12_345; 3]);
}
