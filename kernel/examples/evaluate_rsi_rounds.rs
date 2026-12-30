//! A synthetic, offline, multi-round harness-side RSI MVP.
//!
//! The existing evaluate_program_routes example compares two fixed proposals
//! once. This example keeps that kind of pinned-program trial, adds a small
//! calibration-driven generator, per-candidate held-out slices, a single
//! shared measurement ledger, rollback confirmation, and a final audit that
//! is untouched until the run has stopped.
//!
//! Run with:
//!   cargo run --offline --locked --no-default-features --manifest-path kernel/Cargo.toml --example evaluate_rsi_rounds
//!   ... -- --budget 50
//!   ... -- --verify-report report.jsonl
//! The default emits one JSON object per round followed by one summary object.
//! This is a fixed synthetic fixture: it does not call a model, provider,
//! network or microphone, and it does not establish real recursive
//! self-improvement. Claims are limited to the unit "an admitted measurement
//! call"; there is no token, money or wall-clock budget model here.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        ConfigVersion,
        config::{SignalSpec, SourceKind, TriggerConfig},
    },
    entries::Access,
    host::{
        Host, HostDeps,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramFn, ProgramSpec},
        testing::{
            RecordingDevice,
            perf::{self, Probe, ProbeClock},
        },
    },
    obs::EventKind,
    programs::{Limits, Policy},
    triggers::{Event, ReplaceError, TargetError},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SCHEMA: u32 = 1;
const DRIVER: u64 = 10;
const ENTRY: &str = "classify";
const LIMIT: Duration = Duration::from_secs(5);
const CONFIRM_PROBE: Reading = (6, 2);
const WEIGHT_MAX: u8 = 3;
const THRESHOLD_MIN: i32 = 1;
const THRESHOLD_MAX: i32 = 10;
const DEFAULT_MAX_ROUNDS: u32 = 4;
/// 4 rounds x worst-case round (18) + final audit (2 x 8) = 88.
const DEFAULT_BUDGET: usize = 88;
const CLAIMS: &str = "synthetic_fixture_only";
const TIE_BREAK: &str = "ascending weight, then lowest threshold covering the calibration positives; first untried spec";

// ---------------------------------------------------------------------------
// Synthetic data. The program only ever receives (value, noise). The judge
// keeps ids and labels. Every id and (value, noise) pair is unique.
// ---------------------------------------------------------------------------

type Reading = (u8, u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Case {
    id: u32,
    value: u8,
    noise: u8,
    expected: bool,
}

const fn c(id: u32, value: u8, noise: u8, expected: bool) -> Case {
    Case {
        id,
        value,
        noise,
        expected,
    }
}

impl Case {
    fn reading(&self) -> Reading {
        (self.value, self.noise)
    }
}

#[derive(Clone, Debug)]
struct Dataset {
    calibration: Vec<Case>,
    gate_slices: Vec<Vec<Case>>,
    audit: Vec<Case>,
}

fn default_dataset() -> Dataset {
    Dataset {
        calibration: vec![
            c(1, 2, 1, false),
            c(2, 5, 1, true),
            c(3, 3, 2, false),
            c(4, 9, 2, true),
        ],
        gate_slices: vec![
            vec![
                c(10, 6, 5, false),
                c(11, 10, 3, true),
                c(12, 7, 6, false),
                c(13, 1, 0, false),
            ],
            vec![
                c(20, 5, 4, false),
                c(21, 7, 3, true),
                c(22, 4, 3, false),
                c(23, 11, 5, true),
            ],
            vec![
                c(30, 9, 4, true),
                c(31, 4, 2, false),
                c(32, 11, 8, false),
                c(33, 6, 0, true),
            ],
            vec![
                c(40, 8, 1, true),
                c(41, 3, 3, false),
                c(42, 10, 8, false),
                c(43, 5, 0, true),
            ],
            vec![
                c(50, 12, 7, true),
                c(51, 6, 4, false),
                c(52, 2, 0, false),
                c(53, 13, 4, true),
            ],
        ],
        audit: vec![
            c(100, 4, 0, true),
            c(101, 7, 2, true),
            c(102, 5, 3, false),
            c(103, 12, 6, true),
            c(104, 9, 7, false),
            c(105, 10, 5, true),
            c(106, 3, 1, false),
            c(107, 8, 4, false),
        ],
    }
}

#[cfg(test)]
fn all_cases(dataset: &Dataset) -> Vec<Case> {
    dataset
        .calibration
        .iter()
        .chain(dataset.gate_slices.iter().flatten())
        .chain(dataset.audit.iter())
        .copied()
        .collect()
}

fn check_dataset_disjoint(dataset: &Dataset) -> Result<(), String> {
    let mut ids = BTreeSet::new();
    let mut readings = BTreeSet::new();
    let mut duplicate = |case: Case, what: &str| -> Result<(), String> {
        if !ids.insert(case.id) {
            return Err(format!("{what}: duplicate id {}", case.id));
        }
        if !readings.insert(case.reading()) {
            return Err(format!("{what}: duplicate reading {:?}", case.reading()));
        }
        Ok(())
    };
    for case in &dataset.calibration {
        duplicate(*case, "calibration")?;
    }
    for (index, slice) in dataset.gate_slices.iter().enumerate() {
        for case in slice {
            duplicate(*case, &format!("gate_slice[{index}]"))?;
        }
    }
    for case in &dataset.audit {
        duplicate(*case, "audit")?;
    }
    if !readings.insert(CONFIRM_PROBE) {
        return Err(format!(
            "confirmation probe {:?} collides with a case",
            CONFIRM_PROBE
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pinned-program library. Every (weight, threshold) rule is a separately
// installed program id with its own version pin. Formula:
//     alert = value as i32 - weight as i32 * noise as i32 >= threshold
// No runtime code generation and no same-id hot revision are implied.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
struct Spec {
    program: u64,
    version: u64,
    weight: u8,
    threshold: i32,
}

fn span() -> i64 {
    (THRESHOLD_MAX - THRESHOLD_MIN + 1) as i64
}

fn spec_index(weight: u8, threshold: i32) -> Option<u64> {
    if weight > WEIGHT_MAX || threshold < THRESHOLD_MIN || threshold > THRESHOLD_MAX {
        return None;
    }
    Some(weight as u64 * span() as u64 + (threshold - THRESHOLD_MIN) as u64)
}

fn spec_for(weight: u8, threshold: i32) -> Option<Spec> {
    let index = spec_index(weight, threshold)?;
    Some(Spec {
        program: 100 + index,
        version: 200 + index,
        weight,
        threshold,
    })
}

fn spec_from_pin(program: u64, version: u64) -> Option<Spec> {
    let index = program.checked_sub(100)?;
    if index >= (WEIGHT_MAX as u64 + 1) * span() as u64 || version != 200 + index {
        return None;
    }
    let weight = (index / span() as u64) as u8;
    let threshold = THRESHOLD_MIN + (index % span() as u64) as i32;
    let spec = spec_for(weight, threshold)?;
    (spec.program == program && spec.version == version).then_some(spec)
}

fn all_specs() -> Vec<Spec> {
    let mut specs = Vec::new();
    for weight in 0..=WEIGHT_MAX {
        for threshold in THRESHOLD_MIN..=THRESHOLD_MAX {
            specs.push(spec_for(weight, threshold).expect("in range"));
        }
    }
    specs
}

fn baseline_spec() -> Spec {
    spec_for(0, 8).expect("baseline is installed")
}

fn detects(spec: &Spec, value: u8, noise: u8) -> bool {
    value as i32 - spec.weight as i32 * noise as i32 >= spec.threshold
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Score {
    correct: u8,
    false_alarms: u8,
}

fn score_spec(spec: &Spec, cases: &[Case]) -> Score {
    let mut score = Score::default();
    for case in cases {
        let alert = detects(spec, case.value, case.noise);
        score.correct += u8::from(alert == case.expected);
        score.false_alarms += u8::from(alert && !case.expected);
    }
    score
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CaseObservation {
    id: u32,
    expected: bool,
    alert: bool,
}

/// A score with its per-case evidence so a verifier can recount it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ScoreDetail {
    correct: u8,
    false_alarms: u8,
    cases: Vec<CaseObservation>,
}

impl ScoreDetail {
    fn from_observations(observations: Vec<CaseObservation>) -> Self {
        let mut correct = 0u8;
        let mut false_alarms = 0u8;
        for obs in &observations {
            correct += u8::from(obs.alert == obs.expected);
            false_alarms += u8::from(obs.alert && !obs.expected);
        }
        Self {
            correct,
            false_alarms,
            cases: observations,
        }
    }

    fn score(&self) -> Score {
        Score {
            correct: self.correct,
            false_alarms: self.false_alarms,
        }
    }
}

// ---------------------------------------------------------------------------
// Calibration-only generator.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CalibrationAttempt {
    round: u32,
    spec: Spec,
    score: Option<Score>,
    error: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct SearchState {
    tried: Vec<Spec>,
}

#[derive(Clone, Debug)]
struct CalibrationLedger<'a> {
    cases: &'a [Case],
    reference: Score,
    attempts: &'a [CalibrationAttempt],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GeneratorBasis {
    anchor: Spec,
    anchor_source: String,
    cases: u32,
    correct: u8,
    false_alarms: u8,
    misses: i32,
    reason: String,
    rule: String,
    candidate_weight: u8,
    candidate_threshold: i32,
    tried_before: u32,
    tie_break: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Proposal {
    round: u32,
    spec: Spec,
    generator_basis: GeneratorBasis,
}

fn lowest_positive_boundary(cases: &[Case], weight: u8) -> Option<i32> {
    cases
        .iter()
        .filter(|case| case.expected)
        .map(|case| case.value as i32 - weight as i32 * case.noise as i32)
        .min()
}

fn highest_negative_boundary_plus_one(cases: &[Case], weight: u8) -> Option<i32> {
    cases
        .iter()
        .filter(|case| !case.expected)
        .map(|case| case.value as i32 - weight as i32 * case.noise as i32)
        .max()
        .map(|highest| highest + 1)
}

// The generator receives only the calibration cases, the initial baseline's
// calibration record, and calibration outcomes of earlier proposals. It is
// never handed a gate slice, an audit case, a gate verdict, the champion, or
// a budget outcome. "round" is copied into the report and never compared.
fn propose(round: u32, ledger: &CalibrationLedger, state: &SearchState) -> Option<Proposal> {
    let tried: BTreeSet<Spec> = state
        .tried
        .iter()
        .copied()
        .chain(ledger.attempts.iter().map(|attempt| attempt.spec))
        .collect();

    let baseline = baseline_spec();
    let (anchor, anchor_source, anchor_score) = ledger
        .attempts
        .iter()
        .rev()
        .find_map(|attempt| attempt.score.map(|score| (attempt.spec, score)))
        .map(|(spec, score)| (spec, "last_scored_candidate", score))
        .unwrap_or((baseline, "baseline_reference", ledger.reference));

    let total = ledger.cases.len() as i32;
    let false_alarms = anchor_score.false_alarms as i32;
    let misses = total - anchor_score.correct as i32 - false_alarms;

    let mut candidates: Vec<(u8, i32)> = Vec::new();
    let reason: &str;
    let rule: &str;

    if anchor_score.correct as usize == ledger.cases.len() && anchor_score.false_alarms == 0 {
        reason = "calibration_saturated";
        rule = "switch_to_next_weight_and_lowest_positive_boundary";
        for weight in (anchor.weight + 1)..=WEIGHT_MAX {
            if let Some(boundary) = lowest_positive_boundary(ledger.cases, weight) {
                let separates = ledger
                    .cases
                    .iter()
                    .filter(|case| !case.expected)
                    .all(|case| {
                        (case.value as i32) - (weight as i32) * (case.noise as i32) < boundary
                    });
                if separates {
                    candidates.push((weight, boundary));
                }
            }
        }
    } else if misses > false_alarms {
        reason = "misses_dominate";
        rule = "lower_threshold_towards_lowest_positive_boundary";
        if let Some(boundary) = lowest_positive_boundary(ledger.cases, anchor.weight) {
            for threshold in boundary..anchor.threshold {
                candidates.push((anchor.weight, threshold));
            }
        }
    } else if false_alarms > misses {
        reason = "false_alarms_dominate";
        rule = "raise_threshold_above_highest_negative_boundary";
        if let Some(boundary) = highest_negative_boundary_plus_one(ledger.cases, anchor.weight) {
            for threshold in boundary.max(anchor.threshold + 1)..=THRESHOLD_MAX {
                candidates.push((anchor.weight, threshold));
            }
        }
    } else {
        reason = "balanced_errors";
        rule = "raise_threshold_by_one_then_lower";
        for threshold in (anchor.threshold + 1)..=THRESHOLD_MAX {
            candidates.push((anchor.weight, threshold));
        }
        for threshold in THRESHOLD_MIN..anchor.threshold {
            candidates.push((anchor.weight, threshold));
        }
    }

    let mut chosen: Option<Spec> = None;
    'candidates: for (weight, threshold) in candidates {
        let Some(spec) = spec_for(weight, threshold) else {
            continue;
        };
        if spec == anchor {
            continue;
        }
        let duplicate = tried.contains(&spec)
            || ledger.attempts.iter().any(|attempt| attempt.spec == spec)
            || state.tried.contains(&spec);
        if duplicate {
            continue;
        }
        // A proposed candidate must be a real calibration improvement over
        // the anchor's calibration record, unless the anchor is already
        // saturated on calibration: then the next weight must also reach a
        // perfect calibration score. This keeps the sequence cal-driven.
        let candidate_score = score_spec(&spec, ledger.cases);
        let anchor_saturated =
            anchor_score.correct as usize == ledger.cases.len() && anchor_score.false_alarms == 0;
        if anchor_saturated {
            if candidate_score.correct as usize != ledger.cases.len() {
                continue;
            }
        } else if candidate_score.correct <= anchor_score.correct {
            continue;
        }
        chosen = Some(spec);
        break 'candidates;
    }
    let chosen = chosen?;
    let basis = GeneratorBasis {
        anchor,
        anchor_source: anchor_source.to_owned(),
        cases: ledger.cases.len() as u32,
        correct: anchor_score.correct,
        false_alarms: anchor_score.false_alarms,
        misses,
        reason: reason.to_owned(),
        rule: rule.to_owned(),
        candidate_weight: chosen.weight,
        candidate_threshold: chosen.threshold,
        tried_before: tried.len() as u32,
        tie_break: TIE_BREAK.to_owned(),
    };
    Some(Proposal {
        round,
        spec: chosen,
        generator_basis: basis,
    })
}

// ---------------------------------------------------------------------------
// Single total ledger. One unit = one admitted measurement call. Checks and
// reservations happen before host.deliver; admission return 0 refunds.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChargeStage {
    CalibrationChampion,
    CalibrationCandidate,
    GateChampion,
    GateCandidate,
    ConfirmCandidate,
    ConfirmChampion,
    AuditBaseline,
    AuditChampion,
}

impl ChargeStage {
    fn is_audit(self) -> bool {
        matches!(
            self,
            ChargeStage::AuditBaseline | ChargeStage::AuditChampion
        )
    }

    fn is_round(self) -> bool {
        !self.is_audit()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Charge {
    round: Option<u32>,
    stage: ChargeStage,
    spec: Spec,
    units: u32,
}

struct Ledger {
    limit: usize,
    audit_reserve: usize,
    spent: usize,
    charges: Vec<Charge>,
}

impl Ledger {
    fn new(limit: usize, audit_reserve: usize) -> Self {
        Self {
            limit,
            audit_reserve,
            spent: 0,
            charges: Vec::new(),
        }
    }

    fn cap(&self, stage: ChargeStage) -> usize {
        if stage.is_audit() {
            self.limit
        } else {
            self.limit.saturating_sub(self.audit_reserve)
        }
    }

    /// Room left for round stages after keeping the final audit reserved.
    fn round_room(&self) -> usize {
        self.limit
            .saturating_sub(self.spent)
            .saturating_sub(self.audit_reserve)
    }

    // Check and reserve before the host is allowed to dispatch. A failed
    // reservation never reaches host.deliver.
    fn reserve(&mut self, round: Option<u32>, stage: ChargeStage, spec: &Spec) -> bool {
        if self.spent >= self.cap(stage) {
            return false;
        }
        self.spent += 1;
        self.charges.push(Charge {
            round,
            stage,
            spec: *spec,
            units: 1,
        });
        true
    }

    // An event the host refused (deliver == 0) was not admitted: no charge.
    fn refund(&mut self, stage: ChargeStage) {
        let last = self.charges.pop().expect("a reserved charge exists");
        assert_eq!(last.stage, stage);
        assert_eq!(last.units, 1);
        self.spent -= 1;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallFailure {
    Budget,
    Unsettled,
    Unverified,
    /// The reply had the right (program, version) shell but its alert was
    /// not what this pinned program's rule computes for the reading.
    Misreply {
        expected: bool,
        actual: bool,
    },
}

impl CallFailure {
    fn name(self) -> &'static str {
        match self {
            CallFailure::Budget => "budget",
            CallFailure::Unsettled => "unsettled",
            CallFailure::Unverified => "unverified",
            CallFailure::Misreply { .. } => "misreply",
        }
    }
}

// ---------------------------------------------------------------------------
// Disposable Host + event-verified measurements.
// ---------------------------------------------------------------------------

type Detector = fn(u8, u8) -> Result<bool, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Route {
    id: u64,
    pin: u64,
}

#[derive(Default)]
struct Exchange {
    input: Option<(Handle, Reading)>,
    answer: Option<(Route, bool)>,
}

fn program(id: u64, version: u64, name: &str, rights: Rights, body: Body) -> ProgramSpec {
    let one = 1.try_into().unwrap();
    let limits = Limits {
        concurrency: one,
        pending_per_trigger: one,
        default: Policy::Ordered,
        rights,
    };
    ProgramSpec::new(id, limits)
        .with_version(version)
        .entry(EntrySpec {
            name: name.into(),
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights,
            body,
        })
}

fn worker_body(spec: Spec, override_detector: Option<Detector>) -> Body {
    let func: ProgramFn = Arc::new(move |ctx: &mut ProgramCtx| {
        let args = ctx.args().ok_or("missing reading")?;
        let (value, noise): Reading =
            serde_json::from_value(args.clone()).map_err(|e| format!("{e}"))?;
        let alert = match override_detector {
            Some(detector) => detector(value, noise)?,
            None => detects(&spec, value, noise),
        };
        ctx.reply(json!([spec.program, spec.version, alert]));
        Ok(())
    });
    Body::Thread(func)
}

struct Engine {
    host: Host,
    clock: Arc<Probe>,
    worker: Handle,
    driver: Handle,
    slot: Arc<Mutex<Exchange>>,
    ledger: Ledger,
    active: Spec,
    revision: u64,
    confirmed: bool,
    timeout: Duration,
}

impl Engine {
    fn new(
        limit: usize,
        audit_reserve: usize,
        overrides: &BTreeMap<u64, Detector>,
        timeout: Duration,
    ) -> Self {
        let clock = Probe::new(true);
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ProbeClock(clock.clone()));
        let worker_rights = Rights::FIRE | Rights::RUN | Rights::COMMIT;
        let driver_rights = worker_rights | Rights::SIGNAL;
        let slot = Arc::new(Mutex::new(Exchange::default()));
        let shared = slot.clone();
        let ask = Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            let (worker, reading) = shared.lock().unwrap().input.take().ok_or("missing input")?;
            let reply = ctx
                .call_and_wait(worker, json!(reading))
                .map_err(|e| format!("{e:?}"))?;
            let (id, pin, alert) = serde_json::from_value(reply).map_err(|e| format!("{e}"))?;
            shared.lock().unwrap().answer = Some((Route { id, pin }, alert));
            Ok(())
        }));
        assert!(
            deps.programs
                .install(program(DRIVER, 1, "ask", driver_rights, ask))
        );

        // Every pinned rule is a separately installed program. There is no
        // same-id hot revision in this fixture: "rollback" forwards the old
        // config content under a higher ConfigVersion.
        for spec in all_specs() {
            let body = worker_body(spec, overrides.get(&spec.program).copied());
            assert!(deps.programs.install(program(
                spec.program,
                spec.version,
                ENTRY,
                worker_rights,
                body
            )));
        }

        let mut config = HostConfig::default();
        config.tools.enabled = false;
        config.concurrency.slots = 2;
        let mut host = Host::new(config, deps);
        let now = clock.now_us();
        let caller = perf::external_program(DRIVER, "ask", "measure", None);
        let driver = host
            .register(0, Ring::Supervisor, driver_rights, Arc::new(caller), now)
            .unwrap();

        let baseline = baseline_spec();
        let mut target = perf::external_program(baseline.program, ENTRY, "", None);
        target.source.kind = SourceKind::Signal;
        target.source.external = None;
        target.source.signal = Some(SignalSpec { name: "*".into() });
        target.target.program.as_mut().unwrap().version = Some(baseline.version);
        let worker = host
            .register(1, Ring::Reactor, worker_rights, Arc::new(target), now)
            .unwrap();

        // Call grants are part of the harness permission surface. A revoked
        // grant must fail a measurement closed; reversing the route does not
        // restore the grant.
        for spec in all_specs() {
            let entry = host.kernel().resolve(spec.program, ENTRY).unwrap();
            assert!(host.kernel_mut().set_call_grant(driver, entry, true));
        }

        let revision = host.kernel().config_version(worker).unwrap();
        assert_eq!(revision, 1);
        Self {
            host,
            clock,
            worker,
            driver,
            slot,
            ledger: Ledger::new(limit, audit_reserve),
            active: baseline,
            revision,
            confirmed: true,
            timeout,
        }
    }

    fn current_version(&self) -> u64 {
        self.host.kernel().config_version(self.worker).unwrap_or(0)
    }

    fn actual_spec(&self) -> Option<Spec> {
        let config = self.host.kernel().config(self.worker)?;
        let target = config.target.program.as_ref()?;
        spec_from_pin(target.id, target.version?)
    }

    fn route_matches(&self, spec: &Spec) -> bool {
        let Some(config) = self.host.kernel().config(self.worker) else {
            return false;
        };
        let Some(target) = config.target.program.as_ref() else {
            return false;
        };
        target.id == spec.program
            && target.version == Some(spec.version)
            && target.function == ENTRY
    }

    fn next_version(&self, expected: u64) -> Result<ConfigVersion, ReplaceError> {
        let current = self
            .host
            .kernel()
            .config_version(self.worker)
            .and_then(ConfigVersion::new)
            .ok_or(ReplaceError::Unknown)?;
        let given = ConfigVersion::new(expected.saturating_add(1)).unwrap();
        if current.get() != expected || given <= current {
            return Err(ReplaceError::Version { current, given });
        }
        Ok(given)
    }

    /// Before spending anything on a round, prove that our revision is still
    /// current and that a candidate edit plus its rollback successor exist.
    fn round_precondition(&self) -> Result<(), RoundPrecondition> {
        let Some(current) = self.host.kernel().config_version(self.worker) else {
            return Err(RoundPrecondition::VersionConflict {
                expected: self.revision,
                actual: 0,
            });
        };
        if current != self.revision {
            return Err(RoundPrecondition::VersionConflict {
                expected: self.revision,
                actual: current,
            });
        }
        // A round may need four forward versions in the worst case:
        // select candidate, restore champion for the gate baseline arm,
        // re-select candidate for the gate candidate arm, rollback. Only start
        // if all four successors exist; never saturate or write past the end.
        if current.checked_add(4).is_none() {
            return Err(RoundPrecondition::NoRollbackRevision);
        }
        Ok(())
    }

    fn set_pin(config: &mut TriggerConfig, spec: &Spec) -> Result<(), ReplaceError> {
        let target = config
            .target
            .program
            .as_mut()
            .ok_or(ReplaceError::Target(TargetError::NoProgram))?;
        target.id = spec.program;
        target.version = Some(spec.version);
        target.function = ENTRY.to_owned();
        Ok(())
    }

    /// Try one candidate pin. The before snapshot stays with the judge so a
    /// rejected or failed candidate restores exactly the old content.
    fn select_candidate(
        &mut self,
        before: &Arc<TriggerConfig>,
        candidate: &Spec,
    ) -> Result<u64, ReplaceError> {
        assert!(self.host.rounds().is_empty() && !self.host.programs_busy());
        let version = self.next_version(self.revision)?;
        let mut next = (**before).clone();
        Self::set_pin(&mut next, candidate)?;
        self.host.kernel_mut().replace_config(
            self.worker,
            Arc::new(next),
            version,
            self.clock.now_us(),
        )?;
        self.revision = version.get();
        self.active = *candidate;
        self.confirmed = false;
        debug_assert!(self.route_matches(candidate));
        Ok(version.get())
    }

    /// Forward rollback: replace_config with the OLD content and a HIGHER
    /// ConfigVersion. Versions never move backwards. A stale expected
    /// revision returns ReplaceError::Version and writes nothing.
    fn restore_snapshot(
        &mut self,
        snapshot: &Arc<TriggerConfig>,
        restored: &Spec,
    ) -> Result<u64, ReplaceError> {
        assert!(self.host.rounds().is_empty() && !self.host.programs_busy());
        let version = self.next_version(self.revision)?;
        self.host.kernel_mut().replace_config(
            self.worker,
            snapshot.clone(),
            version,
            self.clock.now_us(),
        )?;
        self.revision = version.get();
        self.active = *restored;
        self.confirmed = false;
        debug_assert!(self.route_matches(restored));
        Ok(version.get())
    }

    /// Post-run audit routing. Only called after the loop has terminated and
    /// the final audit was found affordable; it never feeds a decision.
    fn audit_route(&mut self, spec: &Spec) -> Result<u64, ReplaceError> {
        assert!(self.host.rounds().is_empty() && !self.host.programs_busy());
        let version = self.next_version(self.revision)?;
        let current = self
            .host
            .kernel()
            .config(self.worker)
            .ok_or(ReplaceError::Unknown)?;
        let mut next = (**current).clone();
        Self::set_pin(&mut next, spec)?;
        self.host.kernel_mut().replace_config(
            self.worker,
            Arc::new(next),
            version,
            self.clock.now_us(),
        )?;
        self.revision = version.get();
        self.active = *spec;
        self.confirmed = false;
        Ok(version.get())
    }

    /// One admitted measurement call.
    ///
    /// The charge is reserved before host.deliver. A refused delivery
    /// (deliver == 0) refunds it. Once admitted, the call stays charged even
    /// if the program fails, times out or answers the wrong thing. The
    /// receipt is not a return value check alone: we require one started and
    /// one finished event for the driver and for the pinned worker program
    /// (program id, function, shared round, finished status, not detached),
    /// and cross-check the worker reply's (program id, version pin, alert).
    fn classify(
        &mut self,
        spec: &Spec,
        reading: Reading,
        stage: ChargeStage,
        round: Option<u32>,
    ) -> Result<bool, CallFailure> {
        if !self.route_matches(spec) {
            return Err(CallFailure::Unverified);
        }
        {
            let slot = self.slot.lock().unwrap();
            if slot.input.is_some() || slot.answer.is_some() {
                return Err(CallFailure::Unsettled);
            }
        }
        let cursor = self.host.bus().stats().latest_seq;
        if !self.ledger.reserve(round, stage, spec) {
            return Err(CallFailure::Budget);
        }
        self.slot.lock().unwrap().input = Some((self.worker, reading));
        let event = Event::ExternalChannel {
            channel: "measure".into(),
        };
        match self.host.deliver(event, self.clock.now_us()) {
            1 => {}
            0 => {
                self.slot.lock().unwrap().input = None;
                self.ledger.refund(stage);
                return Err(CallFailure::Unverified);
            }
            // More than one round started from one event is not a single
            // measurement. It was admitted, so the charge stays.
            _ => return Err(CallFailure::Unsettled),
        }
        let settled = perf::drive_until(&mut self.host, &self.clock, self.timeout, |h| {
            h.rounds().is_empty() && !h.programs_busy()
        });
        if !settled {
            return Err(CallFailure::Unsettled);
        }
        let exchange = std::mem::take(&mut *self.slot.lock().unwrap());
        let events = self.host.bus().snapshot(cursor);
        if events
            .iter()
            .any(|event| event.kind == EventKind::ProgramFinished && event.data["detached"] == true)
        {
            return Err(CallFailure::Unsettled);
        }
        for (source, program, entry) in [
            (self.driver, DRIVER, "ask"),
            (self.worker, spec.program, ENTRY),
        ] {
            let of_kind = |kind| {
                events
                    .iter()
                    .filter(|event| event.trigger == Some(source) && event.kind == kind)
                    .collect::<Vec<_>>()
            };
            let started = of_kind(EventKind::ProgramStarted);
            let finished = of_kind(EventKind::ProgramFinished);
            if started.len() != 1
                || finished.len() != 1
                || started[0].data["program"] != program
                || started[0].data["function"] != entry
                || started[0].round.is_none()
                || started[0].round != finished[0].round
                || finished[0].data["program"] != program
                || finished[0].data["function"] != entry
                || finished[0].data["status"] != "finished"
            {
                return Err(CallFailure::Unverified);
            }
        }
        // The version pin is not in the ProgramStarted payload. Bind it by a
        // config readback: the effective config still names this program id,
        // version and function after the events settled.
        if !self.route_matches(spec) {
            return Err(CallFailure::Unverified);
        }
        match exchange.answer {
            Some((actual, alert))
                if actual
                    == Route {
                        id: spec.program,
                        pin: spec.version,
                    } =>
            {
                // The reply shell (program id, version pin) is not enough:
                // the alert itself must equal the rule this pin implements
                // on the reading we sent. A wrong alert is a failed
                // measurement (graceful Err, not a judge panic).
                let expected = detects(spec, reading.0, reading.1);
                if alert != expected {
                    Err(CallFailure::Misreply {
                        expected,
                        actual: alert,
                    })
                } else {
                    Ok(alert)
                }
            }
            _ => Err(CallFailure::Unverified),
        }
    }

    /// Measure every case on one pinned program. A failure discards the
    /// partial result: the caller records score null, not a half score.
    fn score_arm(
        &mut self,
        spec: &Spec,
        cases: &[Case],
        stage: ChargeStage,
        round: Option<u32>,
    ) -> Result<ScoreDetail, CallFailure> {
        let mut observations = Vec::with_capacity(cases.len());
        for case in cases {
            let alert = self.classify(spec, case.reading(), stage, round)?;
            observations.push(CaseObservation {
                id: case.id,
                expected: case.expected,
                alert,
            });
        }
        let detail = ScoreDetail::from_observations(observations);
        // classify has already refused any alert that differs from the pinned
        // rule, so a completed score is always faithful to its pin. A wrong
        // alert arrives here as Err and the caller records score null.
        Ok(detail)
    }

    /// An independent, unscored confirmation. The expected alert follows from
    /// the pinned spec; success also required the full event receipt in
    /// classify.
    fn confirm(&mut self, spec: &Spec, stage: ChargeStage, round: Option<u32>) -> ConfirmRecord {
        let expected_alert = detects(spec, CONFIRM_PROBE.0, CONFIRM_PROBE.1);
        let config_version = self.current_version();
        let result = self.classify(spec, CONFIRM_PROBE, stage, round);
        let (ok, alert, error) = match result {
            Ok(alert) if alert == expected_alert => (true, Some(alert), None),
            Ok(alert) => (
                false,
                Some(alert),
                Some(format!(
                    "confirmation reply {alert} != pinned expected {expected_alert}"
                )),
            ),
            Err(CallFailure::Misreply { actual, .. }) => (
                false,
                Some(actual),
                Some(format!(
                    "confirmation reply {actual} != pinned expected {expected_alert}"
                )),
            ),
            Err(failure) => (
                false,
                None,
                Some(format!("confirmation call: {}", failure.name())),
            ),
        };
        ConfirmRecord {
            ok,
            program: spec.program,
            version: spec.version,
            function: ENTRY.to_owned(),
            alert,
            expected_alert,
            config_version,
            error,
        }
    }

    // Each measurement may fire both Triggers. A verified round must still
    // have a fire left on each side for the next caller.
    fn can_spare_fires(&self, measurements: usize) -> bool {
        [self.driver, self.worker].into_iter().all(|handle| {
            self.host.kernel().state(handle).is_some_and(|state| {
                state
                    .remaining_fires()
                    .is_none_or(|left| left > measurements as u64)
            })
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RoundPrecondition {
    VersionConflict { expected: u64, actual: u64 },
    NoRollbackRevision,
}

// ---------------------------------------------------------------------------
// Report records and run flow.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Accept,
    RejectCalibration,
    RejectHeldOut,
    RejectUnconfirmed,
    FailedCandidate,
    HoldoutExhausted,
    RestoreUnconfirmed,
    RollbackFailed,
    Unsettled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StopReason {
    RoundLimit,
    BudgetExhaustedBeforeRound,
    HoldoutExhausted,
    RestoreUnconfirmed,
    RollbackFailed,
    NoRollbackRevision,
    FireLimitBeforeRound,
    GeneratorExhausted,
    Unsettled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigPoint {
    spec: Option<Spec>,
    config_version: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EditKind {
    SelectCandidate,
    RestoreChampion,
    ReselectCandidate,
    Rollback,
}

/// One replace_config call. The judge records every forward edit so version
/// arithmetic is reproducible; no ConfigVersion is ever decremented.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigEdit {
    kind: EditKind,
    spec: Spec,
    config_version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConfigView {
    before: ConfigPoint,
    candidate_version: Option<u64>,
    rollback_version: Option<u64>,
    after: ConfigPoint,
    edits: Vec<ConfigEdit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CalibrationView {
    champion: Option<ScoreDetail>,
    candidate: Option<ScoreDetail>,
    improved: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GateView {
    slice_index: u32,
    case_ids: Vec<u32>,
    consumed: bool,
    champion: Option<ScoreDetail>,
    candidate: Option<ScoreDetail>,
    passed: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConfirmRecord {
    ok: bool,
    program: u64,
    version: u64,
    function: String,
    alert: Option<bool>,
    expected_alert: bool,
    config_version: u64,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConfirmView {
    candidate: Option<ConfirmRecord>,
    rollback: Option<ConfirmRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RoundBudget {
    limit: usize,
    spent_before: usize,
    spent_after: usize,
    charges: Vec<Charge>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RoundRecord {
    schema: u32,
    record: String,
    round: u32,
    proposal: Proposal,
    calibration: CalibrationView,
    gate: Option<GateView>,
    decision: Decision,
    confirm: ConfirmView,
    config: ConfigView,
    restore_confirmed: Option<bool>,
    error: Option<String>,
    budget: RoundBudget,
    next_generator_inputs: Option<Score>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ConsumedSlice {
    round: u32,
    slice: u32,
    case_ids: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HoldoutQuota {
    capacity: u32,
    consumed_slices: Vec<ConsumedSlice>,
    unused: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BudgetSummary {
    limit: usize,
    spent: usize,
    reserved_for_audit: usize,
    charges: Vec<Charge>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveView {
    spec: Option<Spec>,
    config_version: u64,
    confirmed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AuditVersions {
    start_version: u64,
    baseline_version: u64,
    final_version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FinalAudit {
    ran: bool,
    skip_reason: Option<String>,
    audit_ids: Vec<u32>,
    champion: Option<Spec>,
    versions: Option<AuditVersions>,
    initial_baseline: Option<ScoreDetail>,
    final_champion: Option<ScoreDetail>,
    improved: Option<bool>,
    error: Option<String>,
}

/// The configured per-Trigger fire limits at the end of the run (None means
/// unlimited). Together with the round charge count this lets the verifier
/// recompute fire-limit stops without trusting the stop label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct FireLimits {
    worker_max_fires: Option<u32>,
    driver_max_fires: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SummaryRecord {
    schema: u32,
    record: String,
    claims: String,
    max_rounds: u32,
    rounds_run: u32,
    stop_reason: StopReason,
    accepted: u32,
    rejected: u32,
    active: ActiveView,
    holdout_quota: HoldoutQuota,
    budget: BudgetSummary,
    fire_limits: FireLimits,
    final_audit: FinalAudit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum Interference {
    /// Test seam: another editor takes the next ConfigVersion right before a
    /// rollback. The runner must report RollbackFailed and write nothing.
    ExternalEditBeforeRollback,
}

#[derive(Clone, Debug)]
struct RunOptions {
    budget: usize,
    max_rounds: u32,
    gate_capacity: usize,
    timeout: Duration,
    interference: Option<Interference>,
}

impl RunOptions {
    fn default_for(dataset: &Dataset) -> Self {
        Self {
            budget: DEFAULT_BUDGET,
            max_rounds: DEFAULT_MAX_ROUNDS,
            gate_capacity: dataset.gate_slices.len(),
            timeout: LIMIT,
            interference: None,
        }
    }
}

/// Worst-case admitted calls for one round: both arms on calibration, both
/// arms on one gate slice, an independent candidate confirm and an
/// independent rollback confirm. Must be affordable before a round starts.
fn round_worst_calls(dataset: &Dataset) -> usize {
    let slice = dataset.gate_slices.iter().map(Vec::len).max().unwrap_or(0);
    2 * dataset.calibration.len() + 2 * slice + 2
}

fn append_error(error: &mut Option<String>, extra: &str) {
    match error {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(extra);
        }
        None => *error = Some(extra.to_owned()),
    }
}

struct RoundOutcome {
    record: RoundRecord,
    stop: Option<StopReason>,
}

#[allow(unused_assignments)]
fn execute_round(
    engine: &mut Engine,
    proposal: &Proposal,
    dataset: &Dataset,
    options: &RunOptions,
    attempts: &mut Vec<CalibrationAttempt>,
    consumed_before: usize,
) -> RoundOutcome {
    let round_no = proposal.round;
    let charges_start = engine.ledger.charges.len();
    let spent_before = engine.ledger.spent;
    let before_spec = engine.active;
    let before_version = engine.revision;
    let before_snapshot: Arc<TriggerConfig> = engine
        .host
        .kernel()
        .config(engine.worker)
        .expect("worker config")
        .clone();
    let before = ConfigPoint {
        spec: Some(before_spec),
        config_version: before_version,
    };

    let mut calibration = CalibrationView {
        champion: None,
        candidate: None,
        improved: None,
    };
    let mut gate: Option<GateView> = None;
    let mut candidate_confirm: Option<ConfirmRecord> = None;
    let mut rollback_confirm: Option<ConfirmRecord> = None;
    let mut restore_confirmed: Option<bool> = None;
    let mut candidate_version: Option<u64> = None;
    let mut rollback_version: Option<u64> = None;
    let mut edits: Vec<ConfigEdit> = Vec::new();
    let mut gate_baseline_version: Option<u64> = None;
    let mut decision = Decision::Unsettled;
    let mut stop: Option<StopReason> = None;
    let mut error: Option<String> = None;
    let mut calibration_error: Option<String> = None;
    let mut candidate_cal_score: Option<Score> = None;
    let mut selected = false;

    'round: loop {
        // 1. The current champion is measured on calibration first.
        let champion_cal = match engine.score_arm(
            &before_spec,
            &dataset.calibration,
            ChargeStage::CalibrationChampion,
            Some(round_no),
        ) {
            Ok(detail) => detail,
            Err(failure) => {
                error = Some(format!("champion calibration: {}", failure.name()));
                decision = Decision::Unsettled;
                // An unsettled measurement never leaves the run claiming a
                // confirmed route, even if this round had not edited it yet.
                engine.confirmed = false;
                stop = Some(StopReason::Unsettled);
                break 'round;
            }
        };
        calibration.champion = Some(champion_cal.clone());

        // 2. Freeze the proposal into a pinned candidate config edit.
        match engine.select_candidate(&before_snapshot, &proposal.spec) {
            Ok(version) => {
                candidate_version = Some(version);
                selected = true;
                edits.push(ConfigEdit {
                    kind: EditKind::SelectCandidate,
                    spec: proposal.spec,
                    config_version: version,
                });
            }
            Err(e) => {
                error = Some(format!("candidate edit: {e}"));
                decision = Decision::RollbackFailed;
                stop = Some(StopReason::RollbackFailed);
                break 'round;
            }
        }

        // 3. Candidate calibration. A partial result is discarded: score null.
        let candidate_cal = match engine.score_arm(
            &proposal.spec,
            &dataset.calibration,
            ChargeStage::CalibrationCandidate,
            Some(round_no),
        ) {
            Ok(detail) => detail,
            Err(CallFailure::Unsettled) => {
                error = Some("candidate calibration: unsettled".to_owned());
                decision = Decision::Unsettled;
                engine.confirmed = false;
                stop = Some(StopReason::Unsettled);
                break 'round;
            }
            Err(failure) => {
                let text = format!("candidate calibration: {}", failure.name());
                calibration_error = Some(failure.name().to_owned());
                error = Some(text);
                decision = Decision::FailedCandidate;
                break 'round;
            }
        };
        calibration.candidate = Some(candidate_cal.clone());
        candidate_cal_score = Some(candidate_cal.score());
        let cal_improved = candidate_cal.correct > champion_cal.correct;
        calibration.improved = Some(cal_improved);
        if !cal_improved {
            decision = Decision::RejectCalibration;
            break 'round;
        }

        // 4. Passing calibration consumes the next gate slice immediately,
        //    before its labels are read or any measurement is sent. A failed
        //    slice stays consumed and is never reused.
        if consumed_before >= options.gate_capacity || consumed_before >= dataset.gate_slices.len()
        {
            error = Some(format!(
                "holdout quota exhausted at slice {consumed_before} (capacity {}, slices {})",
                options.gate_capacity,
                dataset.gate_slices.len()
            ));
            decision = Decision::HoldoutExhausted;
            stop = Some(StopReason::HoldoutExhausted);
            break 'round;
        }
        let slice = &dataset.gate_slices[consumed_before];
        gate = Some(GateView {
            slice_index: consumed_before as u32,
            case_ids: slice.iter().map(|case| case.id).collect(),
            consumed: true,
            champion: None,
            candidate: None,
            passed: None,
        });

        // 5a. Same fresh slice for the champion. The candidate currently holds
        //     the route, so temporarily forward the judge's old snapshot:
        //     one more config version, same content the judge held before.
        match engine.restore_snapshot(&before_snapshot, &before_spec) {
            Ok(version) => {
                gate_baseline_version = Some(version);
                edits.push(ConfigEdit {
                    kind: EditKind::RestoreChampion,
                    spec: before_spec,
                    config_version: version,
                });
            }
            Err(e) => {
                error = Some(format!("gate baseline restore: {e}"));
                decision = Decision::RollbackFailed;
                stop = Some(StopReason::RollbackFailed);
                break 'round;
            }
        }
        let gate_champion = match engine.score_arm(
            &before_spec,
            slice,
            ChargeStage::GateChampion,
            Some(round_no),
        ) {
            Ok(detail) => detail,
            Err(CallFailure::Unsettled) => {
                error = Some("gate champion: unsettled".to_owned());
                decision = Decision::Unsettled;
                engine.confirmed = false;
                stop = Some(StopReason::Unsettled);
                break 'round;
            }
            Err(failure) => {
                error = Some(format!("gate champion: {}", failure.name()));
                decision = Decision::FailedCandidate;
                break 'round;
            }
        };
        gate.as_mut().unwrap().champion = Some(gate_champion.clone());

        // 5b. Route the candidate again (an even higher ConfigVersion) and
        //     measure it on the same slice.
        match engine.select_candidate(&before_snapshot, &proposal.spec) {
            Ok(version) => {
                candidate_version = Some(version);
                edits.push(ConfigEdit {
                    kind: EditKind::ReselectCandidate,
                    spec: proposal.spec,
                    config_version: version,
                });
            }
            Err(e) => {
                error = Some(format!("candidate re-select: {e}"));
                decision = Decision::RollbackFailed;
                stop = Some(StopReason::RollbackFailed);
                break 'round;
            }
        }
        let gate_candidate = match engine.score_arm(
            &proposal.spec,
            slice,
            ChargeStage::GateCandidate,
            Some(round_no),
        ) {
            Ok(detail) => detail,
            Err(CallFailure::Unsettled) => {
                error = Some("gate candidate: unsettled".to_owned());
                decision = Decision::Unsettled;
                engine.confirmed = false;
                stop = Some(StopReason::Unsettled);
                break 'round;
            }
            Err(failure) => {
                error = Some(format!("gate candidate: {}", failure.name()));
                decision = Decision::FailedCandidate;
                break 'round;
            }
        };
        gate.as_mut().unwrap().candidate = Some(gate_candidate.clone());
        let gate_passed = gate_candidate.correct >= gate_champion.correct
            && gate_candidate.false_alarms <= gate_champion.false_alarms;
        gate.as_mut().unwrap().passed = Some(gate_passed);
        if !gate_passed {
            decision = Decision::RejectHeldOut;
            break 'round;
        }

        // 6. Only a winning candidate gets an independent unscored confirm.
        //    Its expected reply is derived from the pinned spec, not from a
        //    hard-coded per-route answer.
        let confirmed = engine.confirm(
            &proposal.spec,
            ChargeStage::ConfirmCandidate,
            Some(round_no),
        );
        let ok = confirmed.ok;
        if !ok {
            error = confirmed.error.clone();
        }
        candidate_confirm = Some(confirmed);
        if ok {
            decision = Decision::Accept;
            engine.confirmed = true;
            break 'round;
        }
        decision = Decision::RejectUnconfirmed;
        break 'round;
    }

    // 7. Anything short of a confirmed acceptance is rolled back by
    //    forwarding the old snapshot under a higher ConfigVersion, then
    //    confirmed by a fresh dispatched call. Unsettled never edits again;
    //    a failed rollback edit never overwrites a newer external config.
    //    If the champion was already restored for the gate-baseline arm, the
    //    independent confirmation below is still sent.
    if selected
        && !matches!(
            decision,
            Decision::Accept | Decision::Unsettled | Decision::RollbackFailed
        )
    {
        let already_champion = engine.route_matches(&before_spec);
        let rollback_revision = if already_champion {
            gate_baseline_version
        } else {
            if matches!(
                options.interference,
                Some(Interference::ExternalEditBeforeRollback)
            ) {
                external_edit_before_rollback(engine);
            }
            match engine.restore_snapshot(&before_snapshot, &before_spec) {
                Ok(version) => {
                    edits.push(ConfigEdit {
                        kind: EditKind::Rollback,
                        spec: before_spec,
                        config_version: version,
                    });
                    Some(version)
                }
                Err(e) => {
                    append_error(&mut error, &format!("rollback edit: {e}"));
                    decision = Decision::RollbackFailed;
                    stop = Some(StopReason::RollbackFailed);
                    None
                }
            }
        };
        if rollback_revision.is_some() && decision != Decision::RollbackFailed {
            rollback_version = rollback_revision;
            let restored =
                engine.confirm(&before_spec, ChargeStage::ConfirmChampion, Some(round_no));
            let restored_ok = restored.ok;
            rollback_confirm = Some(restored);
            restore_confirmed = Some(restored_ok);
            if restored_ok {
                engine.confirmed = true;
            } else {
                engine.confirmed = false;
                append_error(&mut error, "rollback confirmation failed");
                decision = Decision::RestoreUnconfirmed;
                stop = Some(StopReason::RestoreUnconfirmed);
            }
        }
    }

    // The generator's next input is only the candidate calibration score (or
    // none). Gate and audit outcomes never enter this ledger.
    attempts.push(CalibrationAttempt {
        round: round_no,
        spec: proposal.spec,
        score: candidate_cal_score,
        error: calibration_error,
    });

    let round_charges = engine.ledger.charges[charges_start..].to_vec();
    let record = RoundRecord {
        schema: SCHEMA,
        record: "round".to_owned(),
        round: round_no,
        proposal: proposal.clone(),
        calibration,
        gate,
        decision,
        confirm: ConfirmView {
            candidate: candidate_confirm,
            rollback: rollback_confirm,
        },
        config: ConfigView {
            before,
            candidate_version,
            rollback_version,
            after: ConfigPoint {
                spec: engine.actual_spec(),
                config_version: engine.current_version(),
            },
            edits,
        },
        restore_confirmed,
        error,
        budget: RoundBudget {
            limit: engine.ledger.limit,
            spent_before,
            spent_after: engine.ledger.spent,
            charges: round_charges,
        },
        next_generator_inputs: candidate_cal_score,
    };
    RoundOutcome { record, stop }
}

/// Test-only fault injection: a second editor advances the slot with a
/// different installed pin. The runner's saved revision is now stale.
fn external_edit_before_rollback(engine: &mut Engine) {
    let current = engine.current_version();
    let next = current.checked_add(1).expect("room for the injected edit");
    let mut config = (**engine.host.kernel().config(engine.worker).unwrap()).clone();
    let external = spec_for(0, 1).unwrap();
    Engine::set_pin(&mut config, &external).unwrap();
    engine
        .host
        .kernel_mut()
        .replace_config(
            engine.worker,
            Arc::new(config),
            ConfigVersion::new(next).unwrap(),
            engine.clock.now_us(),
        )
        .unwrap();
}

fn run_final_audit(engine: &mut Engine, dataset: &Dataset, champion: Spec) -> FinalAudit {
    let audit_ids = dataset.audit.iter().map(|case| case.id).collect();
    let mut out = FinalAudit {
        ran: false,
        skip_reason: None,
        audit_ids,
        champion: Some(champion),
        versions: None,
        initial_baseline: None,
        final_champion: None,
        improved: None,
        error: None,
    };
    let start_version = engine.revision;
    let baseline = baseline_spec();
    let mut baseline_version = start_version;
    if champion != baseline {
        match engine.audit_route(&baseline) {
            Ok(version) => baseline_version = version,
            Err(e) => {
                out.error = Some(format!("audit baseline edit: {e}"));
                return out;
            }
        }
    }
    let baseline_detail =
        match engine.score_arm(&baseline, &dataset.audit, ChargeStage::AuditBaseline, None) {
            Ok(detail) => detail,
            Err(failure) => {
                out.error = Some(format!("audit baseline: {}", failure.name()));
                return out;
            }
        };
    let mut final_version = baseline_version;
    if champion != baseline {
        match engine.audit_route(&champion) {
            Ok(version) => final_version = version,
            Err(e) => {
                out.error = Some(format!("audit final edit: {e}"));
                return out;
            }
        }
    }
    let final_detail =
        match engine.score_arm(&champion, &dataset.audit, ChargeStage::AuditChampion, None) {
            Ok(detail) => detail,
            Err(failure) => {
                out.error = Some(format!("audit final: {}", failure.name()));
                return out;
            }
        };
    out.ran = true;
    out.versions = Some(AuditVersions {
        start_version,
        baseline_version,
        final_version,
    });
    out.improved = Some(
        final_detail.correct > baseline_detail.correct
            && final_detail.false_alarms <= baseline_detail.false_alarms,
    );
    out.initial_baseline = Some(baseline_detail);
    out.final_champion = Some(final_detail);
    // The final audit's champion arm just dispatched and answered through
    // the same receipt checks as a confirmation.
    engine.confirmed = true;
    out
}

#[allow(dead_code)]
struct RunOutput {
    engine: Engine,
    rounds: Vec<RoundRecord>,
    summary: SummaryRecord,
}

fn execute_run(
    dataset: &Dataset,
    options: &RunOptions,
    overrides: &BTreeMap<u64, Detector>,
) -> RunOutput {
    let engine = Engine::new(
        options.budget,
        2 * dataset.audit.len(),
        overrides,
        options.timeout,
    );
    execute_run_from(engine, dataset, options)
}

/// Same run, starting from an already built Host (used by tests that set a
/// fire limit or an external revision before the run begins).
#[allow(unused_assignments)]
fn execute_run_from(mut engine: Engine, dataset: &Dataset, options: &RunOptions) -> RunOutput {
    let audit_calls = 2 * dataset.audit.len();
    let mut attempts: Vec<CalibrationAttempt> = Vec::new();
    let mut rounds: Vec<RoundRecord> = Vec::new();
    let mut stop_reason: Option<StopReason> = None;
    let worst = round_worst_calls(dataset);
    let reference = score_spec(&baseline_spec(), &dataset.calibration);

    loop {
        if rounds.len() as u32 >= options.max_rounds {
            stop_reason = Some(StopReason::RoundLimit);
            break;
        }
        if !engine.host.rounds().is_empty() || engine.host.programs_busy() {
            stop_reason = Some(StopReason::Unsettled);
            engine.confirmed = false;
            break;
        }
        // The audit reserve is never spendable by a round. A round only starts
        // if the worst case (including both confirmations) fits in one pool.
        if engine.ledger.round_room() < worst {
            stop_reason = Some(StopReason::BudgetExhaustedBeforeRound);
            break;
        }
        if !engine.can_spare_fires(worst) {
            stop_reason = Some(StopReason::FireLimitBeforeRound);
            break;
        }
        match engine.round_precondition() {
            Ok(()) => {}
            Err(RoundPrecondition::NoRollbackRevision) => {
                stop_reason = Some(StopReason::NoRollbackRevision);
                break;
            }
            Err(RoundPrecondition::VersionConflict { .. }) => {
                stop_reason = Some(StopReason::RollbackFailed);
                break;
            }
        }
        let round_no = rounds.len() as u32 + 1;
        let ledger = CalibrationLedger {
            cases: &dataset.calibration,
            reference,
            attempts: &attempts,
        };
        let state = SearchState {
            tried: attempts.iter().map(|attempt| attempt.spec).collect(),
        };
        let Some(proposal) = propose(round_no, &ledger, &state) else {
            stop_reason = Some(StopReason::GeneratorExhausted);
            break;
        };
        let consumed_before = rounds.iter().filter(|record| record.gate.is_some()).count();
        let outcome = execute_round(
            &mut engine,
            &proposal,
            dataset,
            options,
            &mut attempts,
            consumed_before,
        );
        let stop = outcome.stop;
        rounds.push(outcome.record);
        if let Some(reason) = stop {
            stop_reason = Some(reason);
            break;
        }
    }
    let stop_reason = stop_reason.unwrap_or(StopReason::RoundLimit);

    let champion_at_stop = engine.active;
    let clean_stop = !matches!(
        stop_reason,
        StopReason::RestoreUnconfirmed | StopReason::RollbackFailed | StopReason::Unsettled
    );
    let audit_ids = dataset.audit.iter().map(|case| case.id).collect();
    let mut final_audit = FinalAudit {
        ran: false,
        skip_reason: None,
        audit_ids,
        champion: Some(champion_at_stop),
        versions: None,
        initial_baseline: None,
        final_champion: None,
        improved: None,
        error: None,
    };
    if !engine.confirmed || !clean_stop {
        final_audit.skip_reason = Some("unconfirmed_state".to_owned());
    } else if !engine.host.rounds().is_empty() || engine.host.programs_busy() {
        final_audit.skip_reason = Some("unsettled_state".to_owned());
    } else if engine.ledger.limit.saturating_sub(engine.ledger.spent) < audit_calls {
        final_audit.skip_reason = Some("budget_unavailable".to_owned());
    } else if !engine.can_spare_fires(audit_calls) {
        final_audit.skip_reason = Some("fire_limit".to_owned());
    } else {
        final_audit = run_final_audit(&mut engine, dataset, champion_at_stop);
    }

    let accepted = rounds
        .iter()
        .filter(|record| record.decision == Decision::Accept)
        .count() as u32;
    let rejected = rounds.len() as u32 - accepted;
    let mut consumed_slices = Vec::new();
    for record in &rounds {
        if let Some(gate) = &record.gate {
            if gate.consumed {
                consumed_slices.push(ConsumedSlice {
                    round: record.round,
                    slice: gate.slice_index,
                    case_ids: gate.case_ids.clone(),
                });
            }
        }
    }
    let capacity = (options.gate_capacity as u32).min(dataset.gate_slices.len() as u32);
    let unused = capacity.saturating_sub(consumed_slices.len() as u32);
    let fire_limit = |handle| {
        engine
            .host
            .kernel()
            .config(handle)
            .and_then(|config| config.limits.max_fires)
    };
    let fire_limits = FireLimits {
        worker_max_fires: fire_limit(engine.worker),
        driver_max_fires: fire_limit(engine.driver),
    };
    let summary = SummaryRecord {
        schema: SCHEMA,
        record: "summary".to_owned(),
        claims: CLAIMS.to_owned(),
        max_rounds: options.max_rounds,
        rounds_run: rounds.len() as u32,
        stop_reason,
        accepted,
        rejected,
        active: ActiveView {
            spec: engine.actual_spec(),
            config_version: engine.current_version(),
            confirmed: engine.confirmed,
        },
        holdout_quota: HoldoutQuota {
            capacity,
            consumed_slices,
            unused,
        },
        budget: BudgetSummary {
            limit: engine.ledger.limit,
            spent: engine.ledger.spent,
            reserved_for_audit: engine.ledger.audit_reserve,
            charges: engine.ledger.charges.clone(),
        },
        fire_limits,
        final_audit,
    };
    RunOutput {
        engine,
        rounds,
        summary,
    }
}

// ---------------------------------------------------------------------------
// Pure report verification. Re-derives scores from per-case evidence, checks
// that alerts match the pinned rule, recomputes decisions, slice consumption,
// version increments, the single-pool ledger and the final audit formula.
// A report only verifies against the built-in fixture and canonical
// detectors (not against fault-injected runs).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct Recomputed {
    rounds_run: u32,
    accepted: u32,
    rejected: u32,
    spent: usize,
    consumed_slices: Vec<ConsumedSlice>,
    audit_improved: Option<bool>,
    final_config_version: u64,
}

fn charge_count(charges: &[Charge], stage: ChargeStage) -> usize {
    charges
        .iter()
        .filter(|charge| charge.stage == stage)
        .map(|charge| charge.units as usize)
        .sum()
}

fn check_detail(
    detail: &ScoreDetail,
    cases: &[Case],
    spec: &Spec,
    what: &str,
) -> Result<(), String> {
    if detail.cases.len() != cases.len() {
        return Err(format!(
            "{what}: case count {} != {}",
            detail.cases.len(),
            cases.len()
        ));
    }
    let mut correct = 0u8;
    let mut false_alarms = 0u8;
    for (obs, case) in detail.cases.iter().zip(cases) {
        if obs.id != case.id || obs.expected != case.expected {
            return Err(format!(
                "{what}: observation for case {} does not match fixture",
                obs.id
            ));
        }
        // The installed program implements a pinned deterministic rule. Its
        // reply on this reading must equal that rule; a tampered alert fails.
        let predicted = detects(spec, case.value, case.noise);
        if obs.alert != predicted {
            return Err(format!(
                "{what}: alert for case {} contradicts pinned spec",
                obs.id
            ));
        }
        correct += u8::from(obs.alert == obs.expected);
        false_alarms += u8::from(obs.alert && !obs.expected);
    }
    if detail.correct != correct || detail.false_alarms != false_alarms {
        return Err(format!(
            "{what}: score ({}, {}) does not recount to ({correct}, {false_alarms})",
            detail.correct, detail.false_alarms
        ));
    }
    Ok(())
}

fn check_spec(spec: &Spec, what: &str) -> Result<(), String> {
    if spec_from_pin(spec.program, spec.version) != Some(*spec)
        || spec_for(spec.weight, spec.threshold) != Some(*spec)
    {
        return Err(format!(
            "{what}: spec {spec:?} is not a pinned library program"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VerifyLimits {
    max_rounds: u32,
    gate_capacity: u32,
}

impl VerifyLimits {
    fn canonical(dataset: &Dataset) -> Self {
        Self {
            max_rounds: DEFAULT_MAX_ROUNDS,
            gate_capacity: dataset.gate_slices.len() as u32,
        }
    }
}

/// Canonical verification used by --verify-report: the built-in fixture, the
/// fixed default max_rounds (no --max-rounds CLI knob exists) and the full
/// five-slice quota. For non-canonical experiments (smaller max_rounds or
/// quota in tests), call verify_report_with the explicit limits instead.
fn verify_report(rounds: &[RoundRecord], summary: &SummaryRecord) -> Result<Recomputed, String> {
    verify_report_with(rounds, summary, VerifyLimits::canonical(&default_dataset()))
}

fn verify_report_with(
    rounds: &[RoundRecord],
    summary: &SummaryRecord,
    limits: VerifyLimits,
) -> Result<Recomputed, String> {
    let dataset = default_dataset();
    let baseline = baseline_spec();
    let audit_cases = &dataset.audit;
    let audit_len = audit_cases.len();
    let worst = round_worst_calls(&dataset);
    let audit_ids: Vec<u32> = audit_cases.iter().map(|case| case.id).collect();

    if summary.schema != SCHEMA || summary.record != "summary" {
        return Err("summary: bad schema or record kind".into());
    }
    if summary.claims != CLAIMS {
        return Err(format!("summary: claims must be {CLAIMS:?}"));
    }
    if summary.rounds_run as usize != rounds.len() {
        return Err(format!(
            "summary.rounds_run {} != {} round records",
            summary.rounds_run,
            rounds.len()
        ));
    }
    if summary.max_rounds != limits.max_rounds {
        return Err(format!(
            "summary.max_rounds {} does not equal the run limit {} (no CLI override exists)",
            summary.max_rounds, limits.max_rounds
        ));
    }
    if summary.max_rounds < summary.rounds_run {
        return Err("summary: rounds_run exceeds max_rounds".into());
    }
    if summary.final_audit.audit_ids != audit_ids {
        return Err("final_audit: ids are not the untouched final-audit fixture".into());
    }
    if summary.budget.reserved_for_audit != 2 * audit_len {
        return Err("summary.budget: audit reserve does not match 2 x audit length".into());
    }
    if summary.budget.limit < summary.budget.reserved_for_audit
        && !summary.budget.charges.is_empty()
    {
        return Err(
            "summary.budget: charges exist although the limit cannot even reserve the audit".into(),
        );
    }

    let initial_version = rounds
        .first()
        .map(|record| record.config.before.config_version)
        .unwrap_or(1);
    if initial_version == 0 {
        return Err("round 1: initial config version must be positive".into());
    }
    let mut prev_version = initial_version;
    let mut prev_spec = baseline;
    let mut spent = 0usize;
    let mut round_charges: Vec<Charge> = Vec::new();
    let mut consumed_slices: Vec<ConsumedSlice> = Vec::new();
    let mut accepted = 0u32;
    let mut limit: Option<usize> = None;
    // Calibration-only history exactly as the runner gives it to the
    // generator: only prior candidate calibration scores/None. The verifier
    // re-runs propose() itself and compares the full proposal + basis.
    let mut ledger_attempts: Vec<CalibrationAttempt> = Vec::new();
    let calibration_reference = score_spec(&baseline_spec(), &dataset.calibration);

    for (index, record) in rounds.iter().enumerate() {
        let n = index as u32 + 1;
        let where_ = format!("round {n}");
        if record.schema != SCHEMA || record.record != "round" || record.round != n {
            return Err(format!(
                "{where_}: bad schema, record kind or sequence number"
            ));
        }
        if record.proposal.round != n {
            return Err(format!("{where_}: proposal.round mismatch"));
        }
        check_spec(&record.proposal.spec, &format!("{where_} proposal"))?;
        // The whole proposal, including every generator_basis field (anchor,
        // anchor_source, reason/rule, counts, tried_before, tie_break), must
        // equal a fresh propose() over the calibration-only history so far.
        let round_ledger = CalibrationLedger {
            cases: &dataset.calibration,
            reference: calibration_reference,
            attempts: &ledger_attempts,
        };
        let round_search = SearchState {
            tried: ledger_attempts.iter().map(|attempt| attempt.spec).collect(),
        };
        let expected_proposal = propose(n, &round_ledger, &round_search);
        if expected_proposal.as_ref() != Some(&record.proposal) {
            return Err(format!(
                "{where_}: proposal/generator_basis does not recompute from the calibration ledger"
            ));
        }

        // Single budget pool: one limit, cumulative spent, round charges.
        if let Some(first_limit) = limit {
            if record.budget.limit != first_limit {
                return Err(format!("{where_}: budget limit was reset"));
            }
        } else {
            limit = Some(record.budget.limit);
        }
        if record.budget.limit != summary.budget.limit {
            return Err(format!("{where_}: round limit differs from summary limit"));
        }
        if record.budget.spent_before != spent {
            return Err(format!(
                "{where_}: spent_before {} != cumulative {spent}",
                record.budget.spent_before
            ));
        }
        let room_before = record
            .budget
            .limit
            .saturating_sub(record.budget.spent_before)
            .saturating_sub(summary.budget.reserved_for_audit);
        if room_before < worst {
            return Err(format!(
                "{where_}: started with only {room_before} spendable, worst case is {worst}"
            ));
        }
        let mut round_sum = 0usize;
        for charge in &record.budget.charges {
            if charge.units != 1 || charge.round != Some(n) || !charge.stage.is_round() {
                return Err(format!("{where_}: malformed round charge {charge:?}"));
            }
            let expected_spec = match charge.stage {
                ChargeStage::CalibrationChampion
                | ChargeStage::GateChampion
                | ChargeStage::ConfirmChampion => record.config.before.spec,
                ChargeStage::CalibrationCandidate
                | ChargeStage::GateCandidate
                | ChargeStage::ConfirmCandidate => Some(record.proposal.spec),
                _ => None,
            };
            if Some(charge.spec) != expected_spec || expected_spec.is_none() {
                return Err(format!("{where_}: charge spec does not match its stage"));
            }
            check_spec(&charge.spec, &format!("{where_} charge"))?;
            round_sum += charge.units as usize;
        }
        if record.budget.spent_before + round_sum != record.budget.spent_after {
            return Err(format!(
                "{where_}: charges sum {round_sum} does not reach spent_after"
            ));
        }
        if record.budget.spent_after > record.budget.limit {
            return Err(format!("{where_}: spent exceeds limit"));
        }
        if record.budget.spent_after - record.budget.spent_before != record.budget.charges.len()
            && record.budget.charges.iter().all(|charge| charge.units == 1)
            && round_sum != record.budget.charges.len()
        {
            return Err(format!("{where_}: unit charges do not match count"));
        }
        spent = record.budget.spent_after;
        round_charges.extend(record.budget.charges.iter().cloned());

        // Config trail: versions only move forward by one per edit.
        if record.config.before.config_version != prev_version
            || record.config.before.spec != Some(prev_spec)
        {
            return Err(format!(
                "{where_}: config.before does not continue the previous state"
            ));
        }
        let before_spec = record
            .config
            .before
            .spec
            .ok_or_else(|| format!("{where_}: no before spec"))?;
        let cal_len = dataset.calibration.len();
        let cal_charges_champion =
            charge_count(&record.budget.charges, ChargeStage::CalibrationChampion);
        let cal_charges_candidate =
            charge_count(&record.budget.charges, ChargeStage::CalibrationCandidate);
        let gate_charges_champion = charge_count(&record.budget.charges, ChargeStage::GateChampion);
        let gate_charges_candidate =
            charge_count(&record.budget.charges, ChargeStage::GateCandidate);
        let confirm_candidate_charges =
            charge_count(&record.budget.charges, ChargeStage::ConfirmCandidate);
        let confirm_champion_charges =
            charge_count(&record.budget.charges, ChargeStage::ConfirmChampion);

        // Score evidence: recount from cases and from the pinned rule.
        if let Some(detail) = &record.calibration.champion {
            check_detail(
                detail,
                &dataset.calibration,
                &before_spec,
                &format!("{where_} calibration.champion"),
            )?;
            if cal_charges_champion != cal_len {
                return Err(format!(
                    "{where_}: calibration champion charges != case count"
                ));
            }
        } else if cal_charges_champion > cal_len {
            return Err(format!("{where_}: too many calibration champion charges"));
        }
        if let Some(detail) = &record.calibration.candidate {
            check_detail(
                detail,
                &dataset.calibration,
                &record.proposal.spec,
                &format!("{where_} calibration.candidate"),
            )?;
            if cal_charges_candidate != cal_len {
                return Err(format!(
                    "{where_}: calibration candidate charges != case count"
                ));
            }
        } else if cal_charges_candidate >= cal_len {
            return Err(format!(
                "{where_}: a null candidate score must not be a full scored pass"
            ));
        }
        let cal_improved = match (&record.calibration.champion, &record.calibration.candidate) {
            (Some(champion), Some(candidate)) => Some(candidate.correct > champion.correct),
            _ => None,
        };
        if record.calibration.improved != cal_improved {
            return Err(format!("{where_}: calibration.improved does not recompute"));
        }
        // The generator's next input is only the candidate's calibration
        // score (or none). It must agree with the scored evidence above.
        let expected_next_inputs = record
            .calibration
            .candidate
            .as_ref()
            .map(ScoreDetail::score);
        if record.next_generator_inputs != expected_next_inputs {
            return Err(format!(
                "{where_}: next_generator_inputs does not equal the calibration candidate score"
            ));
        }

        if let Some(gate) = &record.gate {
            if !gate.consumed {
                return Err(format!(
                    "{where_}: a gate entry exists but is not marked consumed"
                ));
            }
            let slice_index = gate.slice_index as usize;
            if slice_index != consumed_slices.len()
                || slice_index >= dataset.gate_slices.len()
                || slice_index >= summary.holdout_quota.capacity as usize
            {
                return Err(format!(
                    "{where_}: gate slice index {slice_index} is not the next unused slice"
                ));
            }
            let slice = &dataset.gate_slices[slice_index];
            let ids: Vec<u32> = slice.iter().map(|case| case.id).collect();
            if gate.case_ids != ids {
                return Err(format!(
                    "{where_}: gate case ids do not match fixture slice {slice_index}"
                ));
            }
            if let Some(detail) = &gate.champion {
                check_detail(
                    detail,
                    slice,
                    &before_spec,
                    &format!("{where_} gate.champion"),
                )?;
                if gate_charges_champion != slice.len() {
                    return Err(format!("{where_}: gate champion charges != slice length"));
                }
            } else if gate_charges_champion > slice.len() {
                return Err(format!("{where_}: too many gate champion charges"));
            }
            if let Some(detail) = &gate.candidate {
                check_detail(
                    detail,
                    slice,
                    &record.proposal.spec,
                    &format!("{where_} gate.candidate"),
                )?;
                if gate_charges_candidate != slice.len() {
                    return Err(format!("{where_}: gate candidate charges != slice length"));
                }
            } else if gate_charges_candidate > slice.len() {
                return Err(format!("{where_}: too many gate candidate charges"));
            }
            let recomputed_passed = match (&gate.champion, &gate.candidate) {
                (Some(champion), Some(candidate)) => Some(
                    candidate.correct >= champion.correct
                        && candidate.false_alarms <= champion.false_alarms,
                ),
                _ => None,
            };
            if gate.passed != recomputed_passed {
                return Err(format!("{where_}: gate.passed does not recompute"));
            }
            if recomputed_passed == Some(true) && cal_improved != Some(true) {
                return Err(format!(
                    "{where_}: gate cannot pass without a strict calibration gain"
                ));
            }
            consumed_slices.push(ConsumedSlice {
                round: n,
                slice: gate.slice_index,
                case_ids: gate.case_ids.clone(),
            });
        } else if gate_charges_champion > 0 || gate_charges_candidate > 0 {
            return Err(format!("{where_}: gate charges without a gate entry"));
        }

        // Candidate and rollback confirmation evidence.
        match &record.confirm.candidate {
            Some(confirm) => {
                if confirm.program != record.proposal.spec.program
                    || confirm.version != record.proposal.spec.version
                    || confirm.function != ENTRY
                    || confirm.expected_alert
                        != detects(&record.proposal.spec, CONFIRM_PROBE.0, CONFIRM_PROBE.1)
                    || confirm_candidate_charges != 1
                    || Some(confirm.config_version) != record.config.candidate_version
                {
                    return Err(format!(
                        "{where_}: candidate confirm is inconsistent with the candidate pin"
                    ));
                }
                if confirm.ok {
                    if confirm.alert != Some(confirm.expected_alert) || confirm.error.is_some() {
                        return Err(format!(
                            "{where_}: an ok confirm must carry the expected alert reply and no error"
                        ));
                    }
                } else if let Some(alert) = confirm.alert {
                    let expected_error = format!(
                        "confirmation reply {alert} != pinned expected {}",
                        confirm.expected_alert
                    );
                    if alert == confirm.expected_alert
                        || confirm.error.as_deref() != Some(expected_error.as_str())
                    {
                        return Err(format!(
                            "{where_}: a failed confirm error must be the exact wrong-reply message"
                        ));
                    }
                } else if !matches!(
                    confirm.error.as_deref(),
                    Some("confirmation call: unverified")
                        | Some("confirmation call: unsettled")
                        | Some("confirmation call: budget")
                ) {
                    return Err(format!(
                        "{where_}: a failed confirm without a reply must say which call failure occurred"
                    ));
                }
            }
            None => {
                if confirm_candidate_charges != 0 {
                    return Err(format!("{where_}: candidate confirm charge without record"));
                }
            }
        }
        match &record.confirm.rollback {
            Some(confirm) => {
                if confirm.program != before_spec.program
                    || confirm.version != before_spec.version
                    || confirm.function != ENTRY
                    || confirm.expected_alert
                        != detects(&before_spec, CONFIRM_PROBE.0, CONFIRM_PROBE.1)
                    || confirm_champion_charges != 1
                    || Some(confirm.config_version) != record.config.rollback_version
                {
                    return Err(format!(
                        "{where_}: rollback confirm is inconsistent with the restored pin"
                    ));
                }
                if confirm.ok {
                    if confirm.alert != Some(confirm.expected_alert) || confirm.error.is_some() {
                        return Err(format!(
                            "{where_}: an ok rollback confirm must carry the expected alert and no error"
                        ));
                    }
                } else if let Some(alert) = confirm.alert {
                    let expected_error = format!(
                        "confirmation reply {alert} != pinned expected {}",
                        confirm.expected_alert
                    );
                    if alert == confirm.expected_alert
                        || confirm.error.as_deref() != Some(expected_error.as_str())
                    {
                        return Err(format!(
                            "{where_}: a failed rollback confirm error must be the exact wrong-reply message"
                        ));
                    }
                } else if !matches!(
                    confirm.error.as_deref(),
                    Some("confirmation call: unverified")
                        | Some("confirmation call: unsettled")
                        | Some("confirmation call: budget")
                ) {
                    return Err(format!(
                        "{where_}: a failed rollback confirm without a reply must say which call failure occurred"
                    ));
                }
            }
            None => {
                if confirm_champion_charges != 0 {
                    return Err(format!("{where_}: rollback confirm charge without record"));
                }
            }
        }

        // Recompute the decision from the evidence.
        let mut allowed: Vec<Decision> = Vec::new();
        if record.calibration.champion.is_none()
            || record.calibration.candidate.is_none()
                && record.calibration.improved.is_none()
                && record.confirm.candidate.is_none()
                && record.gate.is_none()
                && record.decision == Decision::Unsettled
        {
            allowed.push(record.decision);
        }
        match (&record.calibration.champion, &record.calibration.candidate) {
            (Some(_), Some(_)) if cal_improved == Some(false) => {
                allowed.extend([
                    Decision::RejectCalibration,
                    Decision::RestoreUnconfirmed,
                    Decision::RollbackFailed,
                ]);
            }
            (Some(_), Some(_)) if cal_improved == Some(true) => match &record.gate {
                None => {
                    allowed.extend([
                        Decision::HoldoutExhausted,
                        Decision::RestoreUnconfirmed,
                        Decision::RollbackFailed,
                    ]);
                }
                Some(gate) => match gate.passed {
                    None => {
                        allowed.extend([
                            Decision::FailedCandidate,
                            Decision::Unsettled,
                            Decision::RestoreUnconfirmed,
                            Decision::RollbackFailed,
                        ]);
                    }
                    Some(false) => {
                        allowed.extend([
                            Decision::RejectHeldOut,
                            Decision::RestoreUnconfirmed,
                            Decision::RollbackFailed,
                        ]);
                    }
                    Some(true) => match &record.confirm.candidate {
                        Some(confirm) if confirm.ok => {
                            allowed.push(Decision::Accept);
                        }
                        Some(_) => {
                            allowed.extend([
                                Decision::RejectUnconfirmed,
                                Decision::RestoreUnconfirmed,
                                Decision::RollbackFailed,
                            ]);
                        }
                        None => {
                            allowed.push(Decision::FailedCandidate);
                        }
                    },
                },
            },
            _ => {
                allowed.extend([
                    Decision::FailedCandidate,
                    Decision::Unsettled,
                    Decision::RestoreUnconfirmed,
                    Decision::RollbackFailed,
                ]);
            }
        }
        if !allowed.contains(&record.decision) {
            return Err(format!(
                "{where_}: decision {:?} does not follow from the recorded evidence",
                record.decision
            ));
        }
        if record.decision == Decision::Accept && record.calibration.improved != Some(true) {
            return Err(format!(
                "{where_}: accepted without a strict calibration gain"
            ));
        }

        // Forward edit trail: every recorded replace_config advances the
        // ConfigVersion by exactly one and changes only the pinned program.
        let mut edit_version = prev_version;
        let mut edit_spec = before_spec;
        let mut kinds: Vec<EditKind> = Vec::new();
        for edit in &record.config.edits {
            if edit.config_version != edit_version + 1 {
                return Err(format!(
                    "{where_}: config edit does not advance the version by one"
                ));
            }
            let expected_spec = match edit.kind {
                EditKind::SelectCandidate | EditKind::ReselectCandidate => record.proposal.spec,
                EditKind::RestoreChampion | EditKind::Rollback => before_spec,
            };
            if edit.spec != expected_spec {
                return Err(format!(
                    "{where_}: config edit spec does not match its kind"
                ));
            }
            let legal_source = match edit.kind {
                EditKind::SelectCandidate | EditKind::ReselectCandidate => edit_spec == before_spec,
                EditKind::RestoreChampion | EditKind::Rollback => edit_spec == record.proposal.spec,
            };
            if !legal_source {
                return Err(format!(
                    "{where_}: config edit starts from the wrong pinned spec"
                ));
            }
            edit_version = edit.config_version;
            edit_spec = expected_spec;
            kinds.push(edit.kind);
        }
        if record.decision == Decision::RollbackFailed {
            // A newer external edit may have taken the slot after our last
            // recorded edit. The after state must be at least that new; the
            // decision-specific checks below reject any rollback claim.
            if record.config.after.config_version < edit_version {
                return Err(format!(
                    "{where_}: config.after moved backwards after RollbackFailed"
                ));
            }
        } else if record.config.after.config_version != edit_version
            || record.config.after.spec != Some(edit_spec)
        {
            return Err(format!(
                "{where_}: config.after does not equal the last recorded edit"
            ));
        }
        let last_candidate_edit = record
            .config
            .edits
            .iter()
            .rev()
            .find(|edit| {
                matches!(
                    edit.kind,
                    EditKind::SelectCandidate | EditKind::ReselectCandidate
                )
            })
            .map(|edit| edit.config_version);
        if record.config.candidate_version != last_candidate_edit {
            return Err(format!(
                "{where_}: candidate_version is not the last candidate pin edit"
            ));
        }
        let last_rollback_edit = record
            .config
            .edits
            .iter()
            .rev()
            .find(|edit| edit.kind == EditKind::Rollback)
            .map(|edit| edit.config_version);
        let kinds_ref: &[EditKind] = &kinds;
        let gate_reached = record.gate.is_some() && cal_improved == Some(true);

        match record.decision {
            Decision::Accept => {
                if kinds_ref
                    != [
                        EditKind::SelectCandidate,
                        EditKind::RestoreChampion,
                        EditKind::ReselectCandidate,
                    ]
                    || record.config.rollback_version.is_some()
                    || record.config.after.spec != Some(record.proposal.spec)
                    || record.restore_confirmed.is_some()
                    || record.confirm.rollback.is_some()
                    || record
                        .confirm
                        .candidate
                        .as_ref()
                        .is_none_or(|confirm| !confirm.ok)
                {
                    return Err(format!(
                        "{where_}: accept must end on the confirmed reselected candidate"
                    ));
                }
                accepted += 1;
            }
            Decision::RejectCalibration | Decision::HoldoutExhausted => {
                if record.decision == Decision::RejectCalibration && gate_reached
                    || record.decision == Decision::HoldoutExhausted && gate_reached
                    || kinds_ref != [EditKind::SelectCandidate, EditKind::Rollback]
                    || record.config.rollback_version != Some(edit_version)
                    || record.config.rollback_version != last_rollback_edit
                    || record.config.after.spec != Some(before_spec)
                    || record.restore_confirmed != Some(true)
                    || record
                        .confirm
                        .rollback
                        .as_ref()
                        .is_none_or(|confirm| !confirm.ok)
                {
                    return Err(format!(
                        "{where_}: calibration/holdout reject must forward-rollback and confirm the old pin"
                    ));
                }
            }
            Decision::RejectHeldOut => {
                if kinds_ref
                    != [
                        EditKind::SelectCandidate,
                        EditKind::RestoreChampion,
                        EditKind::ReselectCandidate,
                        EditKind::Rollback,
                    ]
                    || record.config.rollback_version != Some(edit_version)
                    || record.config.rollback_version != last_rollback_edit
                    || record.config.after.spec != Some(before_spec)
                    || record.restore_confirmed != Some(true)
                    || record
                        .confirm
                        .rollback
                        .as_ref()
                        .is_none_or(|confirm| !confirm.ok)
                    || record.confirm.candidate.is_some()
                {
                    return Err(format!(
                        "{where_}: held-out reject must roll back the reselected candidate and confirm"
                    ));
                }
            }
            Decision::RejectUnconfirmed => {
                if kinds_ref
                    != [
                        EditKind::SelectCandidate,
                        EditKind::RestoreChampion,
                        EditKind::ReselectCandidate,
                        EditKind::Rollback,
                    ]
                    || record.config.rollback_version != Some(edit_version)
                    || record.config.rollback_version != last_rollback_edit
                    || record.config.after.spec != Some(before_spec)
                    || record.restore_confirmed != Some(true)
                    || record
                        .confirm
                        .rollback
                        .as_ref()
                        .is_none_or(|confirm| !confirm.ok)
                    || record
                        .confirm
                        .candidate
                        .as_ref()
                        .is_none_or(|confirm| confirm.ok)
                {
                    return Err(format!(
                        "{where_}: a failed candidate confirm must roll back and confirm old"
                    ));
                }
            }
            Decision::FailedCandidate => {
                let failed_before_gate =
                    kinds_ref == [EditKind::SelectCandidate, EditKind::Rollback];
                let failed_at_gate_champion =
                    kinds_ref == [EditKind::SelectCandidate, EditKind::RestoreChampion];
                let failed_at_gate_candidate = kinds_ref
                    == [
                        EditKind::SelectCandidate,
                        EditKind::RestoreChampion,
                        EditKind::ReselectCandidate,
                        EditKind::Rollback,
                    ];
                if !(failed_before_gate || failed_at_gate_champion || failed_at_gate_candidate)
                    || record.config.rollback_version != Some(edit_version)
                    || record.config.after.spec != Some(before_spec)
                    || record.restore_confirmed != Some(true)
                    || record
                        .confirm
                        .rollback
                        .as_ref()
                        .is_none_or(|confirm| !confirm.ok)
                    || record
                        .confirm
                        .candidate
                        .as_ref()
                        .is_some_and(|confirm| confirm.ok)
                {
                    return Err(format!(
                        "{where_}: failed candidate must roll back and confirm the old pin"
                    ));
                }
                if failed_before_gate
                    && (record.gate.is_some() || record.calibration.candidate.is_some())
                {
                    return Err(format!(
                        "{where_}: FailedCandidate before gate contradicts evidence"
                    ));
                }
            }
            Decision::RestoreUnconfirmed => {
                let rollback_attempted = kinds_ref.last() == Some(&EditKind::Rollback)
                    || kinds_ref == [EditKind::SelectCandidate, EditKind::RestoreChampion];
                if !rollback_attempted
                    || record.config.rollback_version != Some(edit_version)
                    || record.config.after.spec != Some(before_spec)
                    || record.restore_confirmed != Some(false)
                    || record
                        .confirm
                        .rollback
                        .as_ref()
                        .is_none_or(|confirm| confirm.ok)
                {
                    return Err(format!(
                        "{where_}: RestoreUnconfirmed must restore content but report confirmed=false"
                    ));
                }
            }
            Decision::RollbackFailed => {
                if record.config.rollback_version.is_some()
                    || record.restore_confirmed == Some(true)
                    || record.confirm.rollback.is_some()
                {
                    return Err(format!(
                        "{where_}: RollbackFailed must not claim a rollback version or confirmation"
                    ));
                }
                if record.config.after.config_version < edit_version {
                    return Err(format!(
                        "{where_}: RollbackFailed cannot move the config version backwards"
                    ));
                }
            }
            Decision::Unsettled => {
                if record.config.rollback_version.is_some() || record.restore_confirmed.is_some() {
                    return Err(format!(
                        "{where_}: Unsettled must not edit or confirm after the unsettled call"
                    ));
                }
            }
        }
        if record.decision != Decision::Accept
            && record.decision != Decision::RollbackFailed
            && record.decision != Decision::Unsettled
        {
            if record.decision == Decision::RejectCalibration && record.gate.is_some() {
                return Err(format!(
                    "{where_}: a calibration reject must not consume a gate slice"
                ));
            }
        }
        if record.restore_confirmed == Some(true) && record.decision == Decision::RestoreUnconfirmed
        {
            return Err(format!("{where_}: contradictory restore_confirmed"));
        }
        // Round.error is not free text: it is bound to the recomputed failure
        // cause. Clean accept/reject-calibration/reject-held-out rounds carry
        // no error at all; failed measurements carry the stage and the
        // CallFailure kind (unverified / misreply / budget) that classify
        // produced; holdout exhaustion and rollback-confirmation failure have
        // deterministic messages; RollbackFailed must name an edit failure.
        let expected_holdout_error = format!(
            "holdout quota exhausted at slice {} (capacity {}, slices {})",
            consumed_slices.len(),
            summary.holdout_quota.capacity,
            dataset.gate_slices.len()
        );
        let error_is_bound = match record.decision {
            Decision::Accept | Decision::RejectCalibration | Decision::RejectHeldOut => {
                record.error.is_none()
            }
            Decision::RejectUnconfirmed => {
                record.error.is_some()
                    && record.error
                        == record
                            .confirm
                            .candidate
                            .as_ref()
                            .and_then(|confirm| confirm.error.clone())
            }
            Decision::HoldoutExhausted => {
                record.error.as_deref() == Some(expected_holdout_error.as_str())
            }
            Decision::FailedCandidate => {
                let stage = if record.calibration.candidate.is_none() {
                    Some("candidate calibration")
                } else if record
                    .gate
                    .as_ref()
                    .is_some_and(|gate| gate.champion.is_none())
                {
                    Some("gate champion")
                } else if record
                    .gate
                    .as_ref()
                    .is_some_and(|gate| gate.candidate.is_none())
                {
                    Some("gate candidate")
                } else {
                    None
                };
                stage.is_some_and(|stage| {
                    record.error.as_deref().is_some_and(|error| {
                        error
                            .strip_prefix(&format!("{stage}: "))
                            .is_some_and(|suffix| {
                                matches!(suffix, "unverified" | "misreply" | "budget")
                            })
                    })
                })
            }
            Decision::Unsettled => {
                if record.calibration.champion.is_none() {
                    record
                        .error
                        .as_deref()
                        .and_then(|error| error.strip_prefix("champion calibration: "))
                        .is_some_and(|suffix| {
                            matches!(suffix, "unverified" | "misreply" | "budget" | "unsettled")
                        })
                } else if record.gate.is_none() {
                    record.error.as_deref() == Some("candidate calibration: unsettled")
                } else if record
                    .gate
                    .as_ref()
                    .is_some_and(|gate| gate.champion.is_none())
                {
                    record.error.as_deref() == Some("gate champion: unsettled")
                } else {
                    record.error.as_deref() == Some("gate candidate: unsettled")
                }
            }
            Decision::RestoreUnconfirmed => record.error.as_deref().is_some_and(|error| {
                error == "rollback confirmation failed"
                    || error.ends_with("; rollback confirmation failed")
            }),
            Decision::RollbackFailed => record.error.as_deref().is_some_and(|error| {
                error.starts_with("rollback edit: ")
                    || error.starts_with("gate baseline restore: ")
                    || error.starts_with("candidate re-select: ")
                    || error.starts_with("candidate edit: ")
                    || error.contains("; rollback edit: ")
                    || error.starts_with("candidate calibration: ")
                    || error.starts_with("gate champion: ")
                    || error.starts_with("gate candidate: ")
            }),
        };
        if !error_is_bound {
            return Err(format!(
                "{where_}: round.error does not follow from the failure evidence"
            ));
        }
        // Only the calibration candidate score enters the next generator
        // input. Gate/audit outcomes never do.
        ledger_attempts.push(CalibrationAttempt {
            round: n,
            spec: record.proposal.spec,
            score: record
                .calibration
                .candidate
                .as_ref()
                .map(ScoreDetail::score),
            error: None,
        });
        prev_version = record.config.after.config_version;
        prev_spec = record
            .config
            .after
            .spec
            .ok_or_else(|| format!("{where_}: no after spec"))?;
    }

    // Holdout quota from round details.
    let capacity = summary.holdout_quota.capacity;
    if capacity != limits.gate_capacity {
        return Err(format!(
            "holdout_quota.capacity {capacity} does not equal the run quota {}",
            limits.gate_capacity
        ));
    }
    if capacity as usize > dataset.gate_slices.len() || (consumed_slices.len() as u32) > capacity {
        return Err("holdout_quota: capacity is inconsistent with fixture and consumption".into());
    }
    if summary.holdout_quota.consumed_slices != consumed_slices {
        return Err("holdout_quota.consumed_slices does not recompute from round details".into());
    }
    if summary.holdout_quota.unused != capacity - consumed_slices.len() as u32 {
        return Err("holdout_quota.unused does not recompute".into());
    }

    // --- Stop reason and post-stop state, recomputed from detail ----------
    let last_decision = rounds.last().map(|record| record.decision);
    let continuing = |decision: Decision| {
        matches!(
            decision,
            Decision::Accept
                | Decision::RejectCalibration
                | Decision::RejectHeldOut
                | Decision::RejectUnconfirmed
                | Decision::FailedCandidate
        )
    };
    let continuing_last = rounds.is_empty() || last_decision.is_some_and(continuing);
    let room = summary
        .budget
        .limit
        .saturating_sub(spent)
        .saturating_sub(summary.budget.reserved_for_audit);
    let fire_remaining = |limit: Option<u32>| -> Option<u64> {
        limit.map(|limit| (limit as u64).saturating_sub(spent as u64))
    };
    let fire_can_spare = |measurements: usize| -> bool {
        [
            summary.fire_limits.worker_max_fires,
            summary.fire_limits.driver_max_fires,
        ]
        .into_iter()
        .map(fire_remaining)
        .all(|left| left.is_none_or(|left| left > measurements as u64))
    };
    let next_proposal = {
        let ledger = CalibrationLedger {
            cases: &dataset.calibration,
            reference: calibration_reference,
            attempts: &ledger_attempts,
        };
        let search = SearchState {
            tried: ledger_attempts.iter().map(|attempt| attempt.spec).collect(),
        };
        propose(rounds.len() as u32 + 1, &ledger, &search)
    };

    match summary.stop_reason {
        StopReason::RoundLimit => {
            if summary.rounds_run != summary.max_rounds || !continuing_last || rounds.is_empty() {
                return Err(
                    "stop_reason round_limit is not proven by the round count and last decision"
                        .into(),
                );
            }
        }
        StopReason::BudgetExhaustedBeforeRound => {
            if summary.rounds_run >= summary.max_rounds {
                return Err("budget stop after max_rounds".into());
            }
            if room >= worst {
                return Err(format!(
                    "stop_reason budget_exhausted_before_round but room {room} >= {worst}"
                ));
            }
            if !continuing_last {
                return Err("budget stop after a non-continuing decision".into());
            }
        }
        StopReason::HoldoutExhausted => {
            if last_decision != Some(Decision::HoldoutExhausted) {
                return Err("stop_reason holdout_exhausted without that decision".into());
            }
            if consumed_slices.len() as u32 != capacity {
                return Err("stop_reason holdout_exhausted without an exhausted quota".into());
            }
        }
        StopReason::RestoreUnconfirmed => {
            if last_decision != Some(Decision::RestoreUnconfirmed) {
                return Err("stop_reason restore_unconfirmed without that decision".into());
            }
        }
        StopReason::RollbackFailed => {
            if last_decision != Some(Decision::RollbackFailed) {
                return Err("stop_reason rollback_failed without that decision".into());
            }
        }
        StopReason::Unsettled => {
            if last_decision != Some(Decision::Unsettled) {
                return Err(
                    "stop_reason unsettled without a round that was actually unsettled".into(),
                );
            }
        }
        StopReason::NoRollbackRevision => {
            // preflight is: max_rounds not reached, settled, budget room,
            // fire room, then four forward ConfigVersions available.
            if summary.rounds_run >= summary.max_rounds
                || !continuing_last
                || room < worst
                || !fire_can_spare(worst)
                || prev_version.checked_add(4).is_some()
            {
                return Err(
                    "stop_reason no_rollback_revision is not proven: a round could still have started"
                        .into(),
                );
            }
        }
        StopReason::FireLimitBeforeRound => {
            if summary.rounds_run >= summary.max_rounds
                || !continuing_last
                || room < worst
                || fire_can_spare(worst)
            {
                return Err(
                    "stop_reason fire_limit_before_round is not proven by the recorded fire limits"
                        .into(),
                );
            }
        }
        StopReason::GeneratorExhausted => {
            if summary.rounds_run >= summary.max_rounds
                || !continuing_last
                || room < worst
                || !fire_can_spare(worst)
                || prev_version.checked_add(4).is_none()
                || next_proposal.is_some()
            {
                return Err(
                    "stop_reason generator_exhausted is not proven by the calibration ledger"
                        .into(),
                );
            }
        }
    }

    // Confirmed state at the moment of the stop, from the last decision and
    // its rollback confirmation. Unsettled always means not confirmed (D4).
    let confirmed_at_stop = if matches!(
        summary.stop_reason,
        StopReason::RollbackFailed | StopReason::Unsettled | StopReason::RestoreUnconfirmed
    ) {
        false
    } else {
        match last_decision {
            None => true,
            Some(Decision::Accept) => true,
            Some(Decision::RejectCalibration)
            | Some(Decision::RejectHeldOut)
            | Some(Decision::RejectUnconfirmed)
            | Some(Decision::FailedCandidate)
            | Some(Decision::HoldoutExhausted) => rounds
                .last()
                .is_some_and(|record| record.restore_confirmed == Some(true)),
            Some(Decision::RestoreUnconfirmed)
            | Some(Decision::RollbackFailed)
            | Some(Decision::Unsettled) => false,
        }
    };

    // Final audit: only after a confirmed clean stop, using the untouched set.
    let audit = &summary.final_audit;
    let eligible = !matches!(
        summary.stop_reason,
        StopReason::RestoreUnconfirmed | StopReason::RollbackFailed | StopReason::Unsettled
    );
    let expected_champion = if let Some(last) = rounds.last() {
        last.config.after.spec
    } else {
        Some(baseline)
    };
    let last_after_version = rounds
        .last()
        .map(|record| record.config.after.config_version)
        .unwrap_or(initial_version);
    let audit_calls = 2 * audit_len;
    let audit_budget_ok = summary.budget.limit.saturating_sub(spent) >= audit_calls;
    let audit_fire_ok = fire_can_spare(audit_calls);
    let expected_skip_reason: Option<&str> = if !eligible || !confirmed_at_stop {
        Some("unconfirmed_state")
    } else if !audit_budget_ok {
        Some("budget_unavailable")
    } else if !audit_fire_ok {
        Some("fire_limit")
    } else {
        None
    };
    let mut audit_charges: Vec<Charge> = Vec::new();
    if audit.ran {
        if let Some(skip) = expected_skip_reason {
            return Err(format!(
                "final_audit ran although the recomputed post-stop state requires skipping it ({skip})"
            ));
        }
        if audit.champion != expected_champion {
            return Err("final_audit.champion is not the final active spec".into());
        }
        let champion = audit.champion.ok_or("final_audit: no champion spec")?;
        check_spec(&champion, "final_audit champion")?;
        let versions = audit
            .versions
            .as_ref()
            .ok_or("final_audit: missing versions")?;
        if versions.start_version != last_after_version {
            return Err("final_audit.versions.start does not continue the last round".into());
        }
        if champion == baseline {
            if versions.baseline_version != versions.start_version
                || versions.final_version != versions.start_version
            {
                return Err("final_audit: baseline==champion must not need config edits".into());
            }
        } else if versions.baseline_version != versions.start_version + 1
            || versions.final_version != versions.start_version + 2
        {
            return Err("final_audit: expected two forward config edits".into());
        }
        let base_detail = audit
            .initial_baseline
            .as_ref()
            .ok_or("final_audit: missing baseline score")?;
        let final_detail = audit
            .final_champion
            .as_ref()
            .ok_or("final_audit: missing final score")?;
        check_detail(
            base_detail,
            audit_cases,
            &baseline,
            "final_audit.initial_baseline",
        )?;
        check_detail(
            final_detail,
            audit_cases,
            &champion,
            "final_audit.final_champion",
        )?;
        let improved = final_detail.correct > base_detail.correct
            && final_detail.false_alarms <= base_detail.false_alarms;
        if audit.improved != Some(improved) {
            return Err("final_audit.improved does not recompute from its scores".into());
        }
        if audit.error.is_some() || audit.skip_reason.is_some() {
            return Err("final_audit: ran but carries a skip reason/error".into());
        }
        if summary.active.spec != Some(champion)
            || summary.active.config_version != versions.final_version
            || !summary.active.confirmed
        {
            return Err("summary.active is not the confirmed post-audit champion".into());
        }
        let tail = &summary.budget.charges[round_charges.len()..];
        audit_charges = tail.to_vec();
        for charge in &audit_charges {
            if charge.round.is_some() || !charge.stage.is_audit() || charge.units != 1 {
                return Err("final_audit: malformed audit charge".into());
            }
            let expected_spec = match charge.stage {
                ChargeStage::AuditBaseline => baseline,
                ChargeStage::AuditChampion => champion,
                _ => return Err("final_audit: non-audit stage in audit tail".into()),
            };
            if charge.spec != expected_spec {
                return Err("final_audit: audit charge spec mismatch".into());
            }
            check_spec(&charge.spec, "final_audit charge")?;
        }
        if charge_count(&audit_charges, ChargeStage::AuditBaseline) != audit_len
            || charge_count(&audit_charges, ChargeStage::AuditChampion) != audit_len
        {
            return Err("final_audit: charge counts do not equal audit length".into());
        }
        if tail.len() != 2 * audit_len {
            return Err("final_audit: unexpected extra audit charges".into());
        }
    } else {
        if audit.improved.is_some()
            || audit.initial_baseline.is_some()
            || audit.final_champion.is_some()
            || audit.versions.is_some()
        {
            return Err("final_audit: skipped audit still carries scores or versions".into());
        }
        match expected_skip_reason {
            Some(expected) => {
                if audit.skip_reason.as_deref() != Some(expected) || audit.error.is_some() {
                    return Err(format!(
                        "final_audit.skip_reason must be {expected:?} from the recomputed stop state"
                    ));
                }
            }
            None => {
                if audit.skip_reason.is_some() || audit.error.is_none() {
                    return Err(
                        "final_audit: expected to run (or to carry an error); skip_reason does not follow from the stop state"
                            .into(),
                    );
                }
            }
        }
        if summary.active.confirmed != confirmed_at_stop {
            return Err("summary.active.confirmed does not follow from the stop state".into());
        }
        if summary.active.spec != expected_champion
            || summary.active.config_version != last_after_version
        {
            return Err("summary.active does not match the final round state".into());
        }
        let tail = &summary.budget.charges[round_charges.len()..];
        if !tail.is_empty() {
            return Err("final_audit: audit charges present although audit did not run".into());
        }
        if audit.champion != expected_champion && summary.stop_reason != StopReason::RollbackFailed
        {
            return Err("final_audit.champion mismatch in skipped audit".into());
        }
    }

    let expected_charges: Vec<Charge> = round_charges
        .iter()
        .cloned()
        .chain(audit_charges.iter().cloned())
        .collect();
    if summary.budget.charges != expected_charges {
        return Err(
            "summary.budget.charges is not the concatenation of round and audit charges".into(),
        );
    }
    let total_units: usize = summary
        .budget
        .charges
        .iter()
        .map(|charge| charge.units as usize)
        .sum();
    if summary.budget.spent != total_units || summary.budget.spent != spent + audit_charges.len() {
        return Err(format!(
            "summary.budget.spent {} != charges sum {total_units} != rounds {spent} + audit {}",
            summary.budget.spent,
            audit_charges.len()
        ));
    }
    if summary.budget.spent > summary.budget.limit {
        return Err("summary.budget.spent exceeds limit".into());
    }
    if summary.accepted != accepted || summary.rejected != summary.rounds_run - accepted {
        return Err("summary.accepted/rejected do not recompute from decisions".into());
    }
    if summary.accepted + summary.rejected != summary.rounds_run {
        return Err("accepted + rejected != rounds_run".into());
    }
    let final_config_version = if audit.ran {
        audit.versions.as_ref().unwrap().final_version
    } else {
        last_after_version
    };
    if summary.active.config_version != final_config_version {
        return Err("summary.active.config_version is not the final config version".into());
    }
    Ok(Recomputed {
        rounds_run: summary.rounds_run,
        accepted,
        rejected: summary.rounds_run - accepted,
        spent: summary.budget.spent,
        consumed_slices,
        audit_improved: audit.improved,
        final_config_version,
    })
}

// ---------------------------------------------------------------------------
// JSONL output and CLI.
// ---------------------------------------------------------------------------

fn report_lines(rounds: &[RoundRecord], summary: &SummaryRecord) -> Result<Vec<String>, String> {
    let mut lines = Vec::with_capacity(rounds.len() + 1);
    for record in rounds {
        lines.push(serde_json::to_string(record).map_err(|e| e.to_string())?);
    }
    lines.push(serde_json::to_string(summary).map_err(|e| e.to_string())?);
    Ok(lines)
}

fn parse_report_lines(lines: &[String]) -> Result<(Vec<RoundRecord>, SummaryRecord), String> {
    let non_empty: Vec<&String> = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let Some((last, rest)) = non_empty.split_last() else {
        return Err("empty report".into());
    };
    let summary: SummaryRecord =
        serde_json::from_str(last).map_err(|e| format!("summary line: {e}"))?;
    if summary.record != "summary" {
        return Err("the last JSONL line is not a summary record".into());
    }
    let mut rounds = Vec::with_capacity(rest.len());
    for (index, line) in rest.iter().enumerate() {
        let record: RoundRecord =
            serde_json::from_str(line).map_err(|e| format!("round line {}: {e}", index + 1))?;
        if record.record != "round" {
            return Err(format!("line {} is not a round record", index + 1));
        }
        rounds.push(record);
    }
    Ok((rounds, summary))
}

fn print_run(budget: usize) -> Result<(), String> {
    let dataset = default_dataset();
    check_dataset_disjoint(&dataset)?;
    let options = RunOptions {
        budget,
        ..RunOptions::default_for(&dataset)
    };
    let output = execute_run(&dataset, &options, &BTreeMap::new());
    verify_report(&output.rounds, &output.summary)?;
    let lines = report_lines(&output.rounds, &output.summary)?;
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn verify_file(path: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    let lines: Vec<String> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::to_owned)
        .collect();
    let (rounds, summary) = parse_report_lines(&lines)?;
    let recomputed = verify_report(&rounds, &summary)?;
    println!(
        "{}",
        json!({
            "verified": true,
            "rounds_run": recomputed.rounds_run,
            "accepted": recomputed.accepted,
            "rejected": recomputed.rejected,
            "budget_spent": recomputed.spent,
            "consumed_slices": recomputed.consumed_slices.len(),
            "audit_improved": recomputed.audit_improved,
            "claims": CLAIMS,
        })
    );
    Ok(())
}

fn real_main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => print_run(DEFAULT_BUDGET),
        [flag, n] if flag == "--budget" => {
            let budget = n
                .parse::<usize>()
                .map_err(|_| format!("invalid --budget {n:?}"))?;
            print_run(budget)
        }
        [flag, path] if flag == "--verify-report" => verify_file(path),
        _ => Err("usage: evaluate_rsi_rounds [--budget N | --verify-report FILE]".into()),
    }
}

fn main() {
    if let Err(error) = real_main() {
        eprintln!("evaluate_rsi_rounds: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn run_default() -> RunOutput {
        let dataset = default_dataset();
        execute_run(
            &dataset,
            &RunOptions::default_for(&dataset),
            &BTreeMap::new(),
        )
    }

    fn run_opts(
        dataset: &Dataset,
        options: RunOptions,
        overrides: &BTreeMap<u64, Detector>,
    ) -> RunOutput {
        execute_run(dataset, &options, overrides)
    }

    fn proposals(out: &RunOutput) -> Vec<Spec> {
        out.rounds
            .iter()
            .map(|record| record.proposal.spec)
            .collect()
    }

    fn decisions(out: &RunOutput) -> Vec<Decision> {
        out.rounds.iter().map(|record| record.decision).collect()
    }

    fn starts_from(out: &RunOutput, source: Handle) -> usize {
        out.engine
            .host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|event| {
                event.trigger == Some(source) && event.kind == EventKind::ProgramStarted
            })
            .count()
    }

    fn driver_starts(out: &RunOutput) -> usize {
        starts_from(out, out.engine.driver)
    }

    fn worker_starts(out: &RunOutput) -> usize {
        starts_from(out, out.engine.worker)
    }

    fn charge_units(charges: &[Charge]) -> usize {
        charges.iter().map(|charge| charge.units as usize).sum()
    }

    fn stage_count(charges: &[Charge], stage: ChargeStage) -> usize {
        charge_count(charges, stage)
    }

    fn flip_all(cases: &mut [Case]) {
        for case in cases {
            case.expected = !case.expected;
        }
    }

    fn gate_flipped_dataset() -> Dataset {
        let mut dataset = default_dataset();
        for slice in &mut dataset.gate_slices {
            flip_all(slice);
        }
        dataset
    }

    fn audit_flipped_dataset() -> Dataset {
        let mut dataset = default_dataset();
        flip_all(&mut dataset.audit);
        dataset
    }

    fn calibration_flipped_dataset() -> Dataset {
        let mut dataset = default_dataset();
        assert_eq!(dataset.calibration[1].id, 2);
        dataset.calibration[1].expected = !dataset.calibration[1].expected;
        dataset
    }

    fn verify_values(values: &[Value]) -> Result<Recomputed, String> {
        if values.is_empty() {
            return Err("empty report".into());
        }
        let (last, rest) = values.split_last().unwrap();
        let summary: SummaryRecord =
            serde_json::from_value(last.clone()).map_err(|e| format!("summary: {e}"))?;
        let mut rounds = Vec::new();
        for value in rest {
            let record: RoundRecord =
                serde_json::from_value(value.clone()).map_err(|e| format!("round: {e}"))?;
            rounds.push(record);
        }
        verify_report(&rounds, &summary)
    }

    fn json_values(out: &RunOutput) -> Vec<Value> {
        report_lines(&out.rounds, &out.summary)
            .unwrap()
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    fn limit_fires(engine: &mut Engine, worker_fires: u32, driver_fires: u32) {
        for (handle, limit) in [(engine.worker, worker_fires), (engine.driver, driver_fires)] {
            let mut config = (**engine.host.kernel().config(handle).unwrap()).clone();
            config.limits.max_fires = Some(limit);
            engine
                .host
                .kernel_mut()
                .replace_config(
                    handle,
                    Arc::new(config),
                    ConfigVersion::FIRST.next().unwrap(),
                    engine.clock.now_us(),
                )
                .unwrap();
        }
        engine.revision = engine.host.kernel().config_version(engine.worker).unwrap();
    }

    #[test]
    fn calibration_only_winner_is_rejected_on_fresh_held_out_slice() {
        let dataset = default_dataset();
        let options = RunOptions {
            max_rounds: 1,
            ..RunOptions::default_for(&dataset)
        };
        let mut out = run_opts(&dataset, options, &BTreeMap::new());
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::RejectHeldOut);
        assert_eq!(record.restore_confirmed, Some(true));

        // The candidate really won calibration: 4/4 vs 3/4.
        let champion = record.calibration.champion.as_ref().unwrap();
        let candidate = record.calibration.candidate.as_ref().unwrap();
        assert_eq!((champion.correct, champion.false_alarms), (3, 0));
        assert_eq!((candidate.correct, candidate.false_alarms), (4, 0));
        assert_eq!(record.calibration.improved, Some(true));

        // On the freshly allocated gate slice it is worse and noisy.
        let gate = record.gate.as_ref().unwrap();
        assert_eq!((gate.slice_index, gate.consumed), (0, true));
        assert_eq!(gate.case_ids, vec![10, 11, 12, 13]);
        let gate_champion = gate.champion.as_ref().unwrap();
        let gate_candidate = gate.candidate.as_ref().unwrap();
        assert_eq!((gate_champion.correct, gate_champion.false_alarms), (4, 0));
        assert_eq!(
            (gate_candidate.correct, gate_candidate.false_alarms),
            (2, 2)
        );
        assert_eq!(gate.passed, Some(false));

        // It was rolled back to the old config content, with forward versions,
        // and the old route was re-confirmed by an independent dispatched call.
        assert_eq!(record.config.before.spec, Some(baseline_spec()));
        assert_eq!(record.config.after.spec, Some(baseline_spec()));
        assert_eq!(record.config.before.config_version, 1);
        assert!(record.config.rollback_version.unwrap() > record.config.candidate_version.unwrap());
        assert_eq!(
            record.config.after.config_version,
            record.config.rollback_version.unwrap()
        );
        let kinds: Vec<EditKind> = record.config.edits.iter().map(|edit| edit.kind).collect();
        assert_eq!(
            kinds,
            [
                EditKind::SelectCandidate,
                EditKind::RestoreChampion,
                EditKind::ReselectCandidate,
                EditKind::Rollback
            ]
        );
        let rollback = record.confirm.rollback.as_ref().unwrap();
        assert!(rollback.ok);
        assert_eq!(rollback.program, baseline_spec().program);
        assert_eq!(rollback.version, baseline_spec().version);
        assert_eq!(rollback.function, ENTRY);
        assert_eq!(record.confirm.candidate, None);

        // The slice is burnt even though the candidate was rejected.
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.rejected, 1);
        assert_eq!(out.summary.stop_reason, StopReason::RoundLimit);
        assert_eq!(out.summary.holdout_quota.consumed_slices.len(), 1);
        assert_eq!(out.summary.holdout_quota.consumed_slices[0].slice, 0);
        assert_eq!(out.summary.holdout_quota.unused, 4);
        assert_eq!(out.summary.final_audit.ran, true);
        assert_eq!(out.summary.final_audit.improved, Some(false));

        // Old route is still callable after the confirmed rollback.
        let spent_before = out.summary.budget.spent;
        let old = out
            .engine
            .confirm(&baseline_spec(), ChargeStage::ConfirmChampion, Some(2));
        assert!(old.ok, "old route must remain measurable");
        assert_eq!(out.engine.ledger.spent, spent_before + 1);
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn proposal_sequence_is_invariant_to_gate_and_audit_labels() {
        let base_dataset = default_dataset();
        let base = run_opts(
            &base_dataset,
            RunOptions::default_for(&base_dataset),
            &BTreeMap::new(),
        );

        // Flipping every gate label changes decisions (and so champion and
        // budget), but the generator never sees gate data: the proposed spec
        // sequence is identical.
        let gate_dataset = gate_flipped_dataset();
        let gate = run_opts(
            &gate_dataset,
            RunOptions::default_for(&gate_dataset),
            &BTreeMap::new(),
        );
        assert_eq!(proposals(&base), proposals(&gate));
        assert_ne!(
            decisions(&base),
            decisions(&gate),
            "flipping gate labels should change gate-driven decisions"
        );
        assert_eq!(decisions(&gate)[0], Decision::Accept);

        // Flipping every final-audit label leaves every round (scores, gate,
        // decisions, confirmations, config versions, champion, charges, budget)
        // identical. Only final_audit changes.
        let audit_dataset = audit_flipped_dataset();
        let audit = run_opts(
            &audit_dataset,
            RunOptions::default_for(&audit_dataset),
            &BTreeMap::new(),
        );
        assert_eq!(proposals(&base), proposals(&audit));
        assert_eq!(base.rounds, audit.rounds);
        assert_eq!(base.summary.stop_reason, audit.summary.stop_reason);
        assert_eq!(base.summary.rounds_run, audit.summary.rounds_run);
        assert_eq!(base.summary.accepted, audit.summary.accepted);
        assert_eq!(base.summary.rejected, audit.summary.rejected);
        assert_eq!(base.summary.active, audit.summary.active);
        assert_eq!(base.summary.holdout_quota, audit.summary.holdout_quota);
        assert_eq!(base.summary.budget, audit.summary.budget);
        assert_eq!(base.summary.final_audit.improved, Some(true));
        assert_eq!(audit.summary.final_audit.improved, Some(false));
        assert_ne!(
            base.summary.final_audit.initial_baseline,
            audit.summary.final_audit.initial_baseline
        );
        assert_ne!(
            base.summary.final_audit.final_champion,
            audit.summary.final_audit.final_champion
        );
    }

    #[test]
    fn calibration_feedback_not_hardcoded() {
        let dataset = default_dataset();
        let reference = score_spec(&baseline_spec(), &dataset.calibration);
        let ledger = CalibrationLedger {
            cases: &dataset.calibration,
            reference,
            attempts: &[],
        };
        let state = SearchState::default();
        let first = propose(1, &ledger, &state).unwrap();
        assert_eq!((first.spec.weight, first.spec.threshold), (0, 5));
        assert_eq!(first.generator_basis.reason, "misses_dominate");
        assert_eq!(
            (
                first.generator_basis.correct,
                first.generator_basis.false_alarms,
                first.generator_basis.misses
            ),
            (3, 0, 1)
        );

        // Same ledger, different round number: same proposal and basis. There
        // is no round-index switch that makes a candidate pass.
        let later = propose(7, &ledger, &state).unwrap();
        assert_eq!(later.spec, first.spec);
        assert_eq!(later.generator_basis, first.generator_basis);
        assert_eq!(later.round, 7);

        // One flipped calibration label changes the error counts and the next
        // threshold/weight rule: baseline calibration is now saturated (4/4),
        // so the generator switches weight and takes the positive boundary.
        let flipped = calibration_flipped_dataset();
        let flipped_reference = score_spec(&baseline_spec(), &flipped.calibration);
        assert_eq!(
            (flipped_reference.correct, flipped_reference.false_alarms),
            (4, 0)
        );
        let flipped_ledger = CalibrationLedger {
            cases: &flipped.calibration,
            reference: flipped_reference,
            attempts: &[],
        };
        let changed = propose(1, &flipped_ledger, &state).unwrap();
        assert_eq!((changed.spec.weight, changed.spec.threshold), (1, 7));
        assert_eq!(changed.generator_basis.reason, "calibration_saturated");
        assert_eq!(
            (
                changed.generator_basis.correct,
                changed.generator_basis.false_alarms,
                changed.generator_basis.misses
            ),
            (4, 0, 0)
        );
        assert_ne!(
            (changed.spec.weight, changed.spec.threshold),
            (first.spec.weight, first.spec.threshold)
        );

        // A full run with the flipped calibration really proposes the changed
        // spec (not a hard-coded round one fixture).
        let options = RunOptions {
            max_rounds: 1,
            ..RunOptions::default_for(&flipped)
        };
        let out = run_opts(&flipped, options, &BTreeMap::new());
        assert_eq!(out.rounds[0].proposal.spec, changed.spec);
        assert_eq!(out.rounds[0].decision, Decision::RejectCalibration);
        assert_eq!(out.rounds[0].gate, None);

        // False alarms dominating raises the threshold instead.
        let fp_cases = vec![
            c(1, 9, 0, false),
            c(2, 1, 0, false),
            c(3, 10, 0, true),
            c(4, 11, 0, true),
        ];
        let fp_reference = score_spec(&baseline_spec(), &fp_cases);
        assert_eq!((fp_reference.correct, fp_reference.false_alarms), (3, 1));
        let fp_ledger = CalibrationLedger {
            cases: &fp_cases,
            reference: fp_reference,
            attempts: &[],
        };
        let fp = propose(1, &fp_ledger, &state).unwrap();
        assert_eq!(fp.generator_basis.reason, "false_alarms_dominate");
        assert_eq!((fp.spec.weight, fp.spec.threshold), (0, 10));
        assert!(fp.spec.threshold > baseline_spec().threshold);
    }

    #[test]
    fn splits_are_disjoint_and_inputs_unique() {
        let dataset = default_dataset();
        assert!(check_dataset_disjoint(&dataset).is_ok());
        let cases = all_cases(&dataset);
        let ids: BTreeSet<u32> = cases.iter().map(|case| case.id).collect();
        let readings: BTreeSet<Reading> = cases.iter().map(Case::reading).collect();
        assert_eq!(ids.len(), cases.len());
        assert_eq!(readings.len(), cases.len());
        assert!(!readings.contains(&CONFIRM_PROBE));
        assert_eq!(dataset.calibration.len(), 4);
        assert_eq!(dataset.gate_slices.len(), 5);
        assert_eq!(dataset.audit.len(), 8);
        for calibration in &dataset.calibration {
            for gate in dataset.gate_slices.iter().flatten() {
                assert_ne!(calibration.id, gate.id);
                assert_ne!(calibration.reading(), gate.reading());
            }
            for audit in &dataset.audit {
                assert_ne!(calibration.id, audit.id);
                assert_ne!(calibration.reading(), audit.reading());
            }
        }
        for (i, slice) in dataset.gate_slices.iter().enumerate() {
            for other in &dataset.gate_slices[i + 1..] {
                for a in slice {
                    for b in other {
                        assert_ne!(a.id, b.id);
                        assert_ne!(a.reading(), b.reading());
                    }
                }
            }
            for audit in &dataset.audit {
                for a in slice {
                    assert_ne!(a.id, audit.id);
                    assert_ne!(a.reading(), audit.reading());
                }
            }
        }
        // A duplicated audit/calibration case is rejected by the checker.
        let mut duplicate = dataset.clone();
        duplicate.audit.push(dataset.calibration[0]);
        assert!(check_dataset_disjoint(&duplicate).is_err());
    }

    #[test]
    fn holdout_quota_is_consumed_once_per_validated_candidate_and_exhausts() {
        let dataset = default_dataset();
        let base = run_opts(
            &dataset,
            RunOptions::default_for(&dataset),
            &BTreeMap::new(),
        );
        let quota = &base.summary.holdout_quota;
        assert_eq!(quota.capacity, 5);
        assert_eq!(quota.unused, 3);
        assert_eq!(
            quota.consumed_slices,
            vec![
                ConsumedSlice {
                    round: 1,
                    slice: 0,
                    case_ids: vec![10, 11, 12, 13]
                },
                ConsumedSlice {
                    round: 2,
                    slice: 1,
                    case_ids: vec![20, 21, 22, 23]
                },
            ]
        );
        // Calibration rejects did not consume a slice.
        assert_eq!(base.rounds[2].gate, None);
        assert_eq!(base.rounds[3].gate, None);
        assert_eq!(base.rounds[2].decision, Decision::RejectCalibration);
        let all_slices: Vec<u32> = quota
            .consumed_slices
            .iter()
            .map(|slice| slice.slice)
            .collect();
        let unique: BTreeSet<u32> = all_slices.iter().copied().collect();
        assert_eq!(unique.len(), all_slices.len());
        assert!(verify_report(&base.rounds, &base.summary).is_ok());

        // Capacity one: round 1 burns slice 0, round 2 passes calibration but
        // has no slice left. It must stop before any gate measurement and
        // must not reuse slice 0; the candidate was routed for calibration, so
        // it is rolled back and confirmed.
        let options = RunOptions {
            gate_capacity: 1,
            ..RunOptions::default_for(&dataset)
        };
        let out = run_opts(&dataset, options, &BTreeMap::new());
        assert_eq!(out.summary.stop_reason, StopReason::HoldoutExhausted);
        assert_eq!(out.summary.rounds_run, 2);
        assert_eq!(out.rounds[0].decision, Decision::RejectHeldOut);
        assert_eq!(out.rounds[1].decision, Decision::HoldoutExhausted);
        assert_eq!(out.rounds[1].gate, None);
        assert_eq!(out.summary.holdout_quota.capacity, 1);
        assert_eq!(out.summary.holdout_quota.unused, 0);
        assert_eq!(out.summary.holdout_quota.consumed_slices.len(), 1);
        assert_eq!(out.summary.holdout_quota.consumed_slices[0].slice, 0);
        assert_eq!(out.rounds[1].calibration.improved, Some(true));
        assert_eq!(out.rounds[1].config.after.spec, Some(baseline_spec()));
        assert_eq!(out.rounds[1].restore_confirmed, Some(true));
        assert_eq!(
            out.rounds[1].error.as_deref(),
            Some("holdout quota exhausted at slice 1 (capacity 1, slices 5)")
        );
        assert_eq!(
            stage_count(&out.rounds[1].budget.charges, ChargeStage::GateChampion),
            0
        );
        assert_eq!(
            stage_count(&out.rounds[1].budget.charges, ChargeStage::GateCandidate),
            0
        );
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.budget.spent, 17 + 9 + 16);
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 4,
                    gate_capacity: 1
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn budget_is_one_pool_exhaustion_stops_calls_and_audit_is_reserved() {
        let dataset = default_dataset();
        let base = run_opts(
            &dataset,
            RunOptions::default_for(&dataset),
            &BTreeMap::new(),
        );
        assert_eq!(base.summary.budget.limit, 88);
        assert!(base.rounds.iter().all(|record| record.budget.limit == 88));
        assert_eq!(base.summary.budget.spent, 68);
        let round_units: usize = base
            .rounds
            .iter()
            .flat_map(|record| record.budget.charges.iter())
            .map(|charge| charge.units as usize)
            .sum();
        assert_eq!(round_units, 52);
        assert_eq!(charge_units(&base.summary.budget.charges), 68);
        assert_eq!(base.summary.budget.charges.len() - round_units, 16);
        assert_eq!(driver_starts(&base), 68);
        assert_eq!(worker_starts(&base), 68);
        // Cumulative spent is monotone and each round's own total matches.
        let mut running = 0usize;
        for record in &base.rounds {
            assert_eq!(record.budget.spent_before, running);
            assert_eq!(
                charge_units(&record.budget.charges),
                record.budget.spent_after - running
            );
            running = record.budget.spent_after;
        }
        assert_eq!(running, 52);

        // One limit, set once. Preflight requires the worst-case round
        // (18 = 2 x 4 cal + 2 x 4 gate + 2 confirms) on top of the 16 audit
        // reserve. The table is derived from that rule and actual round costs.
        let table: &[(usize, u32, StopReason, usize, bool, bool)] = &[
            (
                0,
                0,
                StopReason::BudgetExhaustedBeforeRound,
                0,
                false,
                false,
            ),
            (
                15,
                0,
                StopReason::BudgetExhaustedBeforeRound,
                0,
                false,
                false,
            ),
            (
                16,
                0,
                StopReason::BudgetExhaustedBeforeRound,
                16,
                true,
                false,
            ),
            (
                33,
                0,
                StopReason::BudgetExhaustedBeforeRound,
                16,
                true,
                false,
            ),
            (
                34,
                1,
                StopReason::BudgetExhaustedBeforeRound,
                33,
                true,
                false,
            ),
            (
                50,
                1,
                StopReason::BudgetExhaustedBeforeRound,
                33,
                true,
                false,
            ),
            (
                51,
                2,
                StopReason::BudgetExhaustedBeforeRound,
                50,
                true,
                true,
            ),
            (
                67,
                2,
                StopReason::BudgetExhaustedBeforeRound,
                50,
                true,
                true,
            ),
            (
                68,
                3,
                StopReason::BudgetExhaustedBeforeRound,
                59,
                true,
                true,
            ),
            (
                76,
                3,
                StopReason::BudgetExhaustedBeforeRound,
                59,
                true,
                true,
            ),
            (77, 4, StopReason::RoundLimit, 68, true, true),
            (88, 4, StopReason::RoundLimit, 68, true, true),
            (100, 4, StopReason::RoundLimit, 68, true, true),
        ];
        for &(budget, rounds_run, stop, spent, audit_ran, improved) in table {
            let options = RunOptions {
                budget,
                ..RunOptions::default_for(&dataset)
            };
            let out = run_opts(&dataset, options, &BTreeMap::new());
            let label = format!("budget {budget}");
            assert_eq!(out.summary.rounds_run, rounds_run, "{label} rounds");
            assert_eq!(out.summary.stop_reason, stop, "{label} stop");
            assert_eq!(out.summary.budget.spent, spent, "{label} spent");
            assert_eq!(driver_starts(&out), spent, "{label} driver starts");
            assert_eq!(
                charge_units(&out.summary.budget.charges),
                spent,
                "{label} charges"
            );
            assert!(spent <= budget, "{label} overspent");
            assert_eq!(out.summary.final_audit.ran, audit_ran, "{label} audit ran");
            assert_eq!(
                out.summary.final_audit.improved,
                if audit_ran { Some(improved) } else { None },
                "{label} improved"
            );
            if !audit_ran {
                assert_eq!(
                    out.summary.final_audit.skip_reason.as_deref(),
                    Some("budget_unavailable")
                );
            }
            assert_eq!(
                verify_report(&out.rounds, &out.summary).is_ok(),
                true,
                "{label} verify: {:?}",
                verify_report(&out.rounds, &out.summary).err()
            );
            assert_eq!(
                out.summary.active.confirmed, true,
                "{label} active confirmed"
            );
        }

        // A zero-balance ledger never calls host.deliver again.
        let mut engine = Engine::new(1, 0, &BTreeMap::new(), LIMIT);
        let ok = engine.classify(
            &baseline_spec(),
            (2, 1),
            ChargeStage::CalibrationChampion,
            Some(1),
        );
        assert_eq!(ok, Ok(false));
        assert_eq!(engine.ledger.spent, 1);
        assert_eq!(engine.ledger.charges.len(), 1);
        let events_after_one = engine.host.bus().stats().latest_seq;
        let starts = engine
            .host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|event| {
                event.trigger == Some(engine.driver) && event.kind == EventKind::ProgramStarted
            })
            .count();
        assert_eq!(starts, 1);
        for _ in 0..3 {
            assert_eq!(
                engine.classify(
                    &baseline_spec(),
                    (2, 1),
                    ChargeStage::CalibrationChampion,
                    Some(1)
                ),
                Err(CallFailure::Budget)
            );
        }
        assert_eq!(engine.ledger.spent, 1);
        assert_eq!(engine.ledger.charges.len(), 1);
        assert_eq!(engine.host.bus().stats().latest_seq, events_after_one);
    }

    #[test]
    fn failed_candidate_is_rolled_back_and_never_scored() {
        let dataset = default_dataset();
        let candidate = spec_for(0, 5).unwrap();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        // The candidate fails on a gate-slice input: the slice has already
        // been consumed, this call is admitted and charged, and no partial
        // gate score may be recorded.
        overrides.insert(
            candidate.program,
            (|value, noise| {
                if (value, noise) == (7, 6) {
                    Err("gate input failure".into())
                } else {
                    Ok(value >= 5)
                }
            }) as Detector,
        );
        let options = RunOptions {
            max_rounds: 1,
            ..RunOptions::default_for(&dataset)
        };
        let mut out = run_opts(&dataset, options, &overrides);
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::FailedCandidate);
        assert_eq!(record.proposal.spec, candidate);
        assert_eq!(record.error.as_deref(), Some("gate candidate: unverified"));

        // Candidate calibration was a complete pre-gate measurement.
        assert_eq!(
            record
                .calibration
                .candidate
                .as_ref()
                .map(ScoreDetail::score),
            Some(Score {
                correct: 4,
                false_alarms: 0
            })
        );
        let gate = record.gate.as_ref().unwrap();
        assert!(gate.consumed);
        assert_eq!(gate.slice_index, 0);
        assert!(gate.champion.is_some());
        assert!(
            gate.candidate.is_none(),
            "a partial gate score must be null"
        );
        assert_eq!(gate.passed, None);

        // Rollback + independent confirmation of the old pin.
        assert_eq!(record.restore_confirmed, Some(true));
        assert!(record.confirm.rollback.as_ref().unwrap().ok);
        assert_eq!(record.config.after.spec, Some(baseline_spec()));
        assert_eq!(
            record.config.after.config_version,
            record.config.rollback_version.unwrap()
        );

        // Charges include the admitted failed call (3 gate-candidate calls
        // were admitted before the third returned Err), then rollback confirm.
        assert_eq!(record.budget.spent_after, 16);
        assert_eq!(
            stage_count(&record.budget.charges, ChargeStage::GateCandidate),
            3
        );
        assert_eq!(
            stage_count(&record.budget.charges, ChargeStage::ConfirmChampion),
            1
        );
        assert_eq!(out.summary.holdout_quota.consumed_slices.len(), 1);
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.stop_reason, StopReason::RoundLimit);

        // Failure evidence stays in the Host bus; a score is never invented.
        let events = out.engine.host.bus().snapshot(0);
        assert!(
            events.iter().any(|event| {
                event.trigger == Some(out.engine.worker)
                    && event.kind == EventKind::ProgramFinished
                    && event.data["program"] == candidate.program
                    && event.data["status"] == "failed"
            }),
            "the failed candidate finish must remain observable"
        );

        let spent = out.summary.budget.spent;
        assert_eq!(spent, 16 + 16);
        assert_eq!(driver_starts(&out), spent);
        assert!(out.summary.final_audit.ran);
        assert_eq!(out.summary.final_audit.improved, Some(false));
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .is_ok()
        );
        let old = out
            .engine
            .confirm(&baseline_spec(), ChargeStage::ConfirmChampion, Some(2));
        assert!(old.ok);
    }

    #[test]
    fn rollback_confirmation_failure_is_unconfirmed_and_stops() {
        let dataset = default_dataset();
        let baseline = baseline_spec();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        overrides.insert(
            baseline.program,
            (|value, noise| {
                if (value, noise) == CONFIRM_PROBE {
                    Err("restore confirmation failure".into())
                } else {
                    Ok(value >= 8)
                }
            }) as Detector,
        );
        let mut out = run_opts(&dataset, RunOptions::default_for(&dataset), &overrides);
        assert_eq!(out.summary.rounds_run, 1);
        assert_eq!(out.summary.stop_reason, StopReason::RestoreUnconfirmed);
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.rejected, 1);
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::RestoreUnconfirmed);
        assert_eq!(record.restore_confirmed, Some(false));
        let confirm = record.confirm.rollback.as_ref().unwrap();
        assert!(!confirm.ok);
        assert!(
            confirm
                .error
                .as_deref()
                .unwrap()
                .contains("confirmation call")
        );
        // Content was restored, but no later edit/round/audit may claim more.
        assert_eq!(record.config.after.spec, Some(baseline));
        assert_eq!(out.summary.active.confirmed, false);
        assert_eq!(out.summary.final_audit.ran, false);
        assert_eq!(
            out.summary.final_audit.skip_reason.as_deref(),
            Some("unconfirmed_state")
        );
        assert_eq!(out.summary.budget.spent, 17);
        assert_eq!(driver_starts(&out), 17);
        assert!(verify_report(&out.rounds, &out.summary).is_ok());
        // Still unconfirmed: a new call to the old pin fails as well.
        let retry = out
            .engine
            .confirm(&baseline, ChargeStage::ConfirmChampion, Some(2));
        assert!(!retry.ok);
    }

    #[test]
    fn rollback_version_conflict_or_overflow_preserves_newer_state() {
        // (a) Another editor advances the slot right before rollback. The
        // stale expected revision gets ReplaceError::Version: report
        // RollbackFailed, claim no rollback/confirmation, and leave the newer
        // external content in place.
        let dataset = default_dataset();
        let options = RunOptions {
            interference: Some(Interference::ExternalEditBeforeRollback),
            ..RunOptions::default_for(&dataset)
        };
        let out = run_opts(&dataset, options, &BTreeMap::new());
        let record = &out.rounds[0];
        let external = spec_for(0, 1).unwrap();
        assert_eq!(record.decision, Decision::RollbackFailed);
        assert_eq!(out.summary.stop_reason, StopReason::RollbackFailed);
        assert_eq!(record.restore_confirmed, None);
        assert_eq!(record.config.rollback_version, None);
        assert_eq!(record.config.after.spec, Some(external));
        assert_eq!(record.config.after.config_version, 5);
        assert_eq!(out.engine.actual_spec(), Some(external));
        assert_eq!(out.engine.current_version(), 5);
        assert_eq!(out.summary.active.spec, Some(external));
        assert_eq!(out.summary.active.confirmed, false);
        assert_eq!(out.summary.final_audit.ran, false);
        assert_eq!(out.summary.budget.spent, 16);
        assert_eq!(driver_starts(&out), 16);
        assert!(out.engine.route_matches(&external));
        assert!(
            verify_report(&out.rounds, &out.summary).is_ok(),
            "conflict verify: {:?}",
            verify_report(&out.rounds, &out.summary).err()
        );

        // Lower-level checks: with fewer than four forward versions left, a
        // round never starts (zero measurement calls, no writes).
        let fresh = || {
            let dataset = default_dataset();
            let mut engine = Engine::new(
                DEFAULT_BUDGET,
                2 * dataset.audit.len(),
                &BTreeMap::new(),
                LIMIT,
            );
            let mut config = (**engine.host.kernel().config(engine.worker).unwrap()).clone();
            config.limits.max_fires = Some(500);
            let version = u64::MAX - 3;
            engine
                .host
                .kernel_mut()
                .replace_config(
                    engine.worker,
                    Arc::new(config),
                    ConfigVersion::new(version).unwrap(),
                    engine.clock.now_us(),
                )
                .unwrap();
            engine.revision = version;
            (engine, dataset)
        };
        let (engine, dataset) = fresh();
        assert_eq!(
            engine.round_precondition(),
            Err(RoundPrecondition::NoRollbackRevision)
        );
        let options = RunOptions::default_for(&dataset);
        let out = execute_run_from(engine, &dataset, &options);
        assert_eq!(out.summary.stop_reason, StopReason::NoRollbackRevision);
        assert_eq!(out.summary.rounds_run, 0);
        // No round started. Only the post-stop baseline-vs-baseline audit ran
        // (16 calls, no config edit, so the version stays where it was).
        assert_eq!(driver_starts(&out), 16);
        assert_eq!(out.summary.budget.spent, 16);
        assert_eq!(out.engine.current_version(), u64::MAX - 3);
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.final_audit.ran, true);
        assert_eq!(out.summary.final_audit.improved, Some(false));
        assert_eq!(out.summary.active.config_version, u64::MAX - 3);

        // (b) Starting with exactly four versions left lets round 1 finish
        // (its forward rollback lands on u64::MAX), then stops before round 2
        // with NoRollbackRevision; no saturation write or extra call.
        let mut engine = Engine::new(
            DEFAULT_BUDGET,
            2 * dataset.audit.len(),
            &BTreeMap::new(),
            LIMIT,
        );
        let mut config = (**engine.host.kernel().config(engine.worker).unwrap()).clone();
        config.limits.max_fires = Some(500);
        let version = u64::MAX - 4;
        engine
            .host
            .kernel_mut()
            .replace_config(
                engine.worker,
                Arc::new(config),
                ConfigVersion::new(version).unwrap(),
                engine.clock.now_us(),
            )
            .unwrap();
        engine.revision = version;
        let out = execute_run_from(engine, &dataset, &options);
        assert_eq!(out.summary.rounds_run, 1);
        assert_eq!(out.rounds[0].decision, Decision::RejectHeldOut);
        assert_eq!(out.rounds[0].config.after.config_version, u64::MAX);
        assert_eq!(out.summary.stop_reason, StopReason::NoRollbackRevision);
        assert_eq!(out.engine.current_version(), u64::MAX);
        assert_eq!(out.engine.actual_spec(), Some(baseline_spec()));
        // The audit is still allowed (baseline == champion: no config edit).
        assert_eq!(out.summary.final_audit.ran, true);
        assert_eq!(out.summary.final_audit.improved, Some(false));
        assert_eq!(out.summary.active.config_version, u64::MAX);
        assert_eq!(driver_starts(&out), 17 + 16);
        assert!(verify_report(&out.rounds, &out.summary).is_ok());
    }

    #[test]
    fn wrong_confirm_reply_is_rejected_and_rolled_back_not_accepted() {
        let dataset = default_dataset();
        let candidate = spec_for(1, 4).unwrap();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        // Candidate answers the confirmation probe wrongly (nominal expected
        // alert is true: 6 - 2 = 4 >= 4). Calibration and gate still pass.
        overrides.insert(
            candidate.program,
            (|value, noise| {
                if (value, noise) == CONFIRM_PROBE {
                    Ok(false)
                } else {
                    Ok(value as i32 - noise as i32 >= 4)
                }
            }) as Detector,
        );
        let options = RunOptions {
            max_rounds: 2,
            ..RunOptions::default_for(&dataset)
        };
        let out = run_opts(&dataset, options, &overrides);
        assert_eq!(out.summary.rounds_run, 2);
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.stop_reason, StopReason::RoundLimit);
        let record = &out.rounds[1];
        assert_eq!(record.proposal.spec, candidate);
        assert_eq!(record.decision, Decision::RejectUnconfirmed);
        let gate = record.gate.as_ref().unwrap();
        assert_eq!(gate.passed, Some(true));
        let confirm = record.confirm.candidate.as_ref().unwrap();
        assert!(!confirm.ok);
        assert_eq!(confirm.alert, Some(false));
        assert_eq!(confirm.expected_alert, true);
        assert!(
            confirm
                .error
                .as_deref()
                .unwrap()
                .contains("confirmation reply")
        );
        assert_eq!(record.restore_confirmed, Some(true));
        assert!(record.confirm.rollback.as_ref().unwrap().ok);
        assert_eq!(record.config.after.spec, Some(baseline_spec()));
        assert_eq!(
            record.config.after.config_version,
            record.config.rollback_version.unwrap()
        );
        assert_eq!(record.budget.spent_before, 17);
        assert_eq!(record.budget.spent_after - record.budget.spent_before, 18);
        assert_eq!(record.budget.spent_after, 35);
        assert!(out.summary.final_audit.ran);
        assert_eq!(out.summary.final_audit.improved, Some(false));
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 2,
                    gate_capacity: 5
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn denied_candidate_call_fails_closed_and_rollback_is_confirmed() {
        let dataset = default_dataset();
        let candidate = spec_for(0, 5).unwrap();
        let mut engine = Engine::new(
            DEFAULT_BUDGET,
            2 * dataset.audit.len(),
            &BTreeMap::new(),
            LIMIT,
        );
        let entry = engine
            .host
            .kernel()
            .resolve(candidate.program, ENTRY)
            .unwrap();
        assert!(
            engine
                .host
                .kernel_mut()
                .set_call_grant(engine.driver, entry, false)
        );
        let options = RunOptions {
            max_rounds: 1,
            ..RunOptions::default_for(&dataset)
        };
        let out = execute_run_from(engine, &dataset, &options);
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::FailedCandidate);
        assert!(record.calibration.candidate.is_none());
        assert_eq!(record.gate, None);
        assert_eq!(
            record.error.as_deref(),
            Some("candidate calibration: unverified")
        );
        assert_eq!(record.restore_confirmed, Some(true));
        assert_eq!(record.config.after.spec, Some(baseline_spec()));
        // Four champion-calibration calls, one admitted but denied candidate
        // call, one rollback confirmation, then the audit (champion == baseline).
        assert_eq!(record.budget.spent_after, 6);
        assert_eq!(
            stage_count(&record.budget.charges, ChargeStage::CalibrationCandidate),
            1
        );
        assert_eq!(out.summary.budget.spent, 22);
        assert_eq!(driver_starts(&out), 22);
        assert_eq!(worker_starts(&out), 4 + 1 + 16);
        let events = out.engine.host.bus().snapshot(0);
        assert!(events.iter().all(|event| {
            event.kind != EventKind::ProgramStarted
                || event.trigger != Some(out.engine.worker)
                || event.data["program"] != candidate.program
        }));
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn terminal_fire_limits_are_independent_and_unsettled_never_switches_route() {
        // Fire limits are per Trigger, separate from the measurement ledger.
        // Fires=19 allows round 1 (17 calls, both Trigger) and leaves 2 fires;
        // round 2 needs up to 18 more, so it never starts. The audit also
        // needs fires and is honestly skipped with fire_limit.
        let dataset = default_dataset();
        let mut engine = Engine::new(
            DEFAULT_BUDGET,
            2 * dataset.audit.len(),
            &BTreeMap::new(),
            LIMIT,
        );
        limit_fires(&mut engine, 19, 19);
        let options = RunOptions::default_for(&dataset);
        let out = execute_run_from(engine, &dataset, &options);
        assert_eq!(out.summary.stop_reason, StopReason::FireLimitBeforeRound);
        assert_eq!(out.summary.rounds_run, 1);
        assert_eq!(out.summary.budget.spent, 17);
        assert_eq!(driver_starts(&out), 17);
        assert_eq!(out.summary.final_audit.ran, false);
        assert_eq!(
            out.summary.final_audit.skip_reason.as_deref(),
            Some("fire_limit")
        );
        assert_eq!(out.summary.active.confirmed, true);
        assert_eq!(out.summary.active.spec, Some(baseline_spec()));
        assert!(
            verify_report(&out.rounds, &out.summary).is_ok(),
            "fire verify: {:?}",
            verify_report(&out.rounds, &out.summary).err()
        );

        // Fires=18 cannot even start round 1; zero measurement calls.
        let mut engine = Engine::new(
            DEFAULT_BUDGET,
            2 * dataset.audit.len(),
            &BTreeMap::new(),
            LIMIT,
        );
        limit_fires(&mut engine, 18, 18);
        let out = execute_run_from(engine, &dataset, &options);
        assert_eq!(out.summary.stop_reason, StopReason::FireLimitBeforeRound);
        assert_eq!(out.summary.rounds_run, 0);
        // No round started; with 18 fires each, the baseline-vs-baseline
        // audit still fits (16 calls), so the budget is spent on the audit.
        assert_eq!(out.summary.budget.spent, 16);
        assert_eq!(driver_starts(&out), 16);
        assert_eq!(out.summary.final_audit.ran, true);
        assert_eq!(out.summary.final_audit.improved, Some(false));
        assert_eq!(out.summary.active.confirmed, true);

        // A timeout is Unsettled: stop immediately, never switch the route,
        // never confirm, never run later rounds/audit. The admitted slow call
        // stays charged and the candidate config stays where it was.
        fn slow_c1(value: u8, noise: u8) -> Result<bool, String> {
            if (value, noise) == (6, 5) {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(value >= 5)
        }
        let candidate = spec_for(0, 5).unwrap();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        overrides.insert(candidate.program, slow_c1);
        let timeout_options = RunOptions {
            timeout: Duration::from_millis(30),
            ..RunOptions::default_for(&dataset)
        };
        let mut out = run_opts(&dataset, timeout_options, &overrides);
        assert_eq!(out.summary.stop_reason, StopReason::Unsettled);
        assert_eq!(out.summary.rounds_run, 1);
        assert_eq!(out.rounds[0].decision, Decision::Unsettled);
        assert_eq!(out.rounds[0].gate.as_ref().unwrap().candidate, None);
        assert_eq!(out.rounds[0].restore_confirmed, None);
        assert_eq!(out.rounds[0].config.rollback_version, None);
        assert_eq!(out.rounds[0].config.after.spec, Some(candidate));
        assert_eq!(out.rounds[0].config.after.config_version, 4);
        assert_eq!(out.rounds[0].confirm.rollback, None);
        assert_eq!(out.summary.budget.spent, 13);
        assert_eq!(driver_starts(&out), 13);
        assert_eq!(out.summary.active.confirmed, false);
        assert_eq!(out.summary.final_audit.ran, false);
        assert_eq!(
            out.summary.final_audit.skip_reason.as_deref(),
            Some("unconfirmed_state")
        );

        // Let the late worker finish and the Host settle without any new
        // delivery: the route/config must be exactly where it was at the stop.
        std::thread::sleep(Duration::from_millis(280));
        let settled = perf::drive_until(
            &mut out.engine.host,
            &out.engine.clock,
            Duration::from_secs(2),
            |h| h.rounds().is_empty() && !h.programs_busy(),
        );
        assert!(settled, "the slow worker should eventually finish");
        assert_eq!(out.engine.actual_spec(), Some(candidate));
        assert_eq!(out.engine.current_version(), 4);
        assert_eq!(driver_starts(&out), 13);
    }

    #[test]
    fn report_is_recomputable_and_any_single_tamper_fails() {
        let out = run_default();
        let lines = report_lines(&out.rounds, &out.summary).unwrap();
        let (rounds, summary) = parse_report_lines(&lines).unwrap();
        assert_eq!(rounds, out.rounds);
        assert_eq!(summary, out.summary);
        let recomputed = verify_report(&rounds, &summary).unwrap();
        assert_eq!(
            recomputed,
            Recomputed {
                rounds_run: 4,
                accepted: 1,
                rejected: 3,
                spent: 68,
                consumed_slices: out.summary.holdout_quota.consumed_slices.clone(),
                audit_improved: Some(true),
                final_config_version: 14,
            }
        );

        let values = json_values(&out);
        assert_eq!(verify_values(&values).unwrap(), recomputed);
        let last = values.len() - 1;

        let tampered: Vec<(&str, Vec<Value>)> = vec![
            ("round calibration champion score", {
                let mut v = values.clone();
                v[0]["calibration"]["champion"]["correct"] = json!(4);
                v
            }),
            ("round calibration candidate score", {
                let mut v = values.clone();
                v[0]["calibration"]["candidate"]["correct"] = json!(3);
                v
            }),
            ("round next generator input score", {
                let mut v = values.clone();
                v[0]["next_generator_inputs"]["correct"] = json!(3);
                v
            }),
            ("round gate candidate score", {
                let mut v = values.clone();
                v[0]["gate"]["candidate"]["correct"] = json!(3);
                v
            }),
            ("round gate champion score", {
                let mut v = values.clone();
                v[0]["gate"]["champion"]["false_alarms"] = json!(1);
                v
            }),
            ("one per-case alert", {
                let mut v = values.clone();
                v[0]["calibration"]["candidate"]["cases"][0]["alert"] = json!(true);
                v
            }),
            ("one charge unit", {
                let mut v = values.clone();
                v[0]["budget"]["charges"][0]["units"] = json!(2);
                v
            }),
            ("one charge stage", {
                let mut v = values.clone();
                v[0]["budget"]["charges"][0]["stage"] = json!("gate_candidate");
                v
            }),
            ("drop one round charge", {
                let mut v = values.clone();
                v[0]["budget"]["charges"].as_array_mut().unwrap().pop();
                v
            }),
            ("summary spent", {
                let mut v = values.clone();
                v[last]["budget"]["spent"] = json!(69);
                v
            }),
            ("summary accepted", {
                let mut v = values.clone();
                v[last]["accepted"] = json!(2);
                v
            }),
            ("one decision", {
                let mut v = values.clone();
                v[1]["decision"] = json!("reject_held_out");
                v
            }),
            ("one slice use", {
                let mut v = values.clone();
                v[last]["holdout_quota"]["consumed_slices"][0]["slice"] = json!(1);
                v
            }),
            ("audit improved", {
                let mut v = values.clone();
                v[last]["final_audit"]["improved"] = json!(false);
                v
            }),
            ("audit baseline score", {
                let mut v = values.clone();
                v[last]["final_audit"]["initial_baseline"]["correct"] = json!(5);
                v
            }),
            ("audit final case alert", {
                let mut v = values.clone();
                v[last]["final_audit"]["final_champion"]["cases"][0]["alert"] = json!(false);
                v
            }),
            ("round after config version", {
                let mut v = values.clone();
                v[0]["config"]["after"]["config_version"] = json!(4);
                v
            }),
            ("claims", {
                let mut v = values.clone();
                v[last]["claims"] = json!("real_rsi");
                v
            }),
            ("generator basis reason", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["reason"] = json!("nonsense_reason");
                v
            }),
            ("generator basis rule", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["rule"] = json!("nonsense_rule");
                v
            }),
            ("generator basis anchor", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["anchor"] =
                    json!({"program": 106, "version": 206, "weight": 0, "threshold": 7});
                v
            }),
            ("generator basis anchor source", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["anchor_source"] =
                    json!("last_scored_candidate");
                v
            }),
            ("generator basis correct count", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["correct"] = json!(2);
                v
            }),
            ("generator basis false alarm count", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["false_alarms"] = json!(1);
                v
            }),
            ("generator basis tried before", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["tried_before"] = json!(1);
                v
            }),
            ("generator basis tie break", {
                let mut v = values.clone();
                v[0]["proposal"]["generator_basis"]["tie_break"] = json!("round-index decides");
                v
            }),
            ("round one error text", {
                let mut v = values.clone();
                v[0]["error"] = json!("tampered error text");
                v
            }),
            ("round two error text", {
                let mut v = values.clone();
                v[1]["error"] = json!("tampered error text");
                v
            }),
            ("rollback confirm error text", {
                let mut v = values.clone();
                v[0]["confirm"]["rollback"]["error"] = json!("tampered");
                v
            }),
            ("candidate confirm error text", {
                let mut v = values.clone();
                v[1]["confirm"]["candidate"]["error"] = json!("tampered");
                v
            }),
            ("candidate confirm config version", {
                let mut v = values.clone();
                v[1]["confirm"]["candidate"]["config_version"] = json!(7);
                v
            }),
        ];
        for (what, tampered_values) in tampered {
            assert!(
                verify_values(&tampered_values).is_err(),
                "tampered report must fail verification: {what}"
            );
        }
    }

    #[test]
    fn default_run_is_multi_round_and_ends_with_independent_audit() {
        let dataset = default_dataset();
        let out = run_default();
        assert!(out.summary.rounds_run >= 3);
        assert_eq!(out.summary.rounds_run, 4);
        assert_eq!(out.summary.stop_reason, StopReason::RoundLimit);
        assert_eq!(out.summary.accepted, 1);
        assert_eq!(out.summary.rejected, 3);
        let decisions = decisions(&out);
        assert!(decisions.contains(&Decision::Accept));
        assert!(decisions.contains(&Decision::RejectHeldOut));
        assert!(decisions.contains(&Decision::RejectCalibration));
        assert_eq!(
            decisions,
            vec![
                Decision::RejectHeldOut,
                Decision::Accept,
                Decision::RejectCalibration,
                Decision::RejectCalibration
            ]
        );

        // A calibration-driven, non-constant proposal path: simpler misses are
        // fixed first, then the saturated rule switches noise weight.
        let path: Vec<(u8, i32)> = proposals(&out)
            .iter()
            .map(|spec| (spec.weight, spec.threshold))
            .collect();
        assert_eq!(path, vec![(0, 5), (1, 4), (2, 3), (3, 2)]);
        let reasons: Vec<&str> = out
            .rounds
            .iter()
            .map(|record| record.proposal.generator_basis.reason.as_str())
            .collect();
        assert_eq!(
            reasons,
            vec![
                "misses_dominate",
                "calibration_saturated",
                "calibration_saturated",
                "calibration_saturated"
            ]
        );
        for record in &out.rounds {
            check_spec(&record.proposal.spec, "test path").unwrap();
        }

        // The winning candidate is the final champion; audit compares the
        // initial baseline with that champion on cases never used earlier.
        let champion = spec_for(1, 4).unwrap();
        assert_eq!(out.summary.active.spec, Some(champion));
        assert_eq!(out.summary.active.confirmed, true);
        assert_eq!(out.summary.active.config_version, 14);
        let quota = &out.summary.holdout_quota;
        assert_eq!(quota.consumed_slices.len(), 2);
        assert_eq!(quota.unused, 3);

        let audit = &out.summary.final_audit;
        assert!(audit.ran);
        assert_eq!(audit.error, None);
        assert_eq!(audit.champion, Some(champion));
        assert_eq!(
            audit.audit_ids,
            dataset.audit.iter().map(|case| case.id).collect::<Vec<_>>()
        );
        let base = audit.initial_baseline.as_ref().unwrap();
        let final_ = audit.final_champion.as_ref().unwrap();
        assert_eq!((base.correct, base.false_alarms), (4, 2));
        assert_eq!((final_.correct, final_.false_alarms), (7, 1));
        let improved = final_.correct > base.correct && final_.false_alarms <= base.false_alarms;
        assert_eq!(audit.improved, Some(improved));
        assert_eq!(audit.improved, Some(true));
        let versions = audit.versions.as_ref().unwrap();
        assert_eq!(versions.start_version, 12);
        assert_eq!(versions.baseline_version, 13);
        assert_eq!(versions.final_version, 14);

        // Final audit ids never appear in any round score/selection detail.
        let audit_ids: BTreeSet<u32> = audit.audit_ids.iter().copied().collect();
        for record in &out.rounds {
            for detail in [
                record.calibration.champion.as_ref(),
                record.calibration.candidate.as_ref(),
            ]
            .into_iter()
            .flatten()
            .chain(
                record
                    .gate
                    .iter()
                    .flat_map(|gate| [gate.champion.as_ref(), gate.candidate.as_ref()])
                    .flatten(),
            ) {
                for observation in &detail.cases {
                    assert!(
                        !audit_ids.contains(&observation.id),
                        "audit case leaked into a round"
                    );
                }
            }
            assert!(
                record
                    .gate
                    .as_ref()
                    .is_none_or(|gate| gate.case_ids.iter().all(|id| !audit_ids.contains(id)))
            );
        }

        // Budget identity: one pool; rounds used 52, audit 16, final 68.
        assert_eq!(out.summary.budget.limit, 88);
        assert_eq!(out.summary.budget.spent, 68);
        let audit_charges: Vec<&Charge> = out
            .summary
            .budget
            .charges
            .iter()
            .filter(|charge| charge.stage.is_audit())
            .collect();
        assert_eq!(audit_charges.len(), 16);
        assert!(audit_charges.iter().all(|charge| charge.round.is_none()));
        assert_eq!(charge_units(&out.summary.budget.charges), 68);
        assert_eq!(driver_starts(&out), 68);
        assert_eq!(worker_starts(&out), 68);
        assert_eq!(out.summary.claims, "synthetic_fixture_only");

        let recomputed = verify_report(&out.rounds, &out.summary).unwrap();
        assert_eq!(recomputed.audit_improved, Some(true));
        assert_eq!(recomputed.final_config_version, 14);
    }

    #[test]
    fn an_unadmitted_delivery_is_refunded_and_not_counted() {
        let mut engine = Engine::new(10, 0, &BTreeMap::new(), LIMIT);
        // An emergency stop makes host.deliver refuse the event (returns 0)
        // before any program starts. The pre-delivery reservation must be
        // refunded: no charge, no spent, and no ProgramStarted event.
        engine.host.estop("refund test");
        let before = engine.host.bus().stats().latest_seq;
        let starts_before = engine
            .host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|event| event.kind == EventKind::ProgramStarted)
            .count();
        assert_eq!(
            engine.classify(
                &baseline_spec(),
                (2, 1),
                ChargeStage::CalibrationChampion,
                Some(1)
            ),
            Err(CallFailure::Unverified)
        );
        assert_eq!(engine.ledger.spent, 0);
        assert_eq!(engine.ledger.charges.len(), 0);
        assert_eq!(engine.host.bus().stats().latest_seq, before);
        let starts_after = engine
            .host
            .bus()
            .snapshot(0)
            .iter()
            .filter(|event| event.kind == EventKind::ProgramStarted)
            .count();
        assert_eq!(starts_after, starts_before);
    }

    #[test]
    fn verifier_binds_stop_reason_skipped_audit_and_limits() {
        let dataset = default_dataset();
        let default_out = run_default();
        let default_values = json_values(&default_out);
        assert!(verify_values(&default_values).is_ok());
        let last = default_values.len() - 1;

        // D1 on the canonical default report: every single-field change to
        // summary.stop_reason must fail, including the three variants that the
        // old verifier silently waved through.
        for stop in [
            "fire_limit_before_round",
            "generator_exhausted",
            "no_rollback_revision",
            "unsettled",
            "holdout_exhausted",
            "restore_unconfirmed",
            "rollback_failed",
            "budget_exhausted_before_round",
        ] {
            let mut v = default_values.clone();
            v[last]["stop_reason"] = json!(stop);
            assert!(
                verify_values(&v).is_err(),
                "default summary.stop_reason tamper {stop} must fail"
            );
        }
        let mut v = default_values.clone();
        v[last]["max_rounds"] = json!(5);
        assert!(verify_values(&v).is_err());
        let mut v = default_values.clone();
        v[last]["max_rounds"] = json!(99);
        assert!(verify_values(&v).is_err());
        let mut v = default_values.clone();
        v[last]["active"]["confirmed"] = json!(false);
        assert!(verify_values(&v).is_err());
        let mut v = default_values.clone();
        v[last]["final_audit"]["skip_reason"] = json!("budget_unavailable");
        assert!(verify_values(&v).is_err());

        // Canonical --budget 0: zero rounds, spent 0, audit skipped because
        // the limit cannot reserve 16. It must verify and survive no tamper.
        let zero = run_opts(
            &dataset,
            RunOptions {
                budget: 0,
                ..RunOptions::default_for(&dataset)
            },
            &BTreeMap::new(),
        );
        assert_eq!(zero.summary.rounds_run, 0);
        assert!(verify_report(&zero.rounds, &zero.summary).is_ok());
        let zero_values = json_values(&zero);
        let zlast = zero_values.len() - 1;
        assert_eq!(
            zero_values[zlast]["stop_reason"],
            json!("budget_exhausted_before_round")
        );
        assert_eq!(zero_values[zlast]["active"]["confirmed"], json!(true));
        assert_eq!(zero_values[zlast]["final_audit"]["ran"], json!(false));
        assert_eq!(
            zero_values[zlast]["final_audit"]["skip_reason"],
            json!("budget_unavailable")
        );
        for stop in [
            "unsettled",
            "fire_limit_before_round",
            "generator_exhausted",
            "no_rollback_revision",
            "round_limit",
            "holdout_exhausted",
            "restore_unconfirmed",
            "rollback_failed",
        ] {
            let mut v = zero_values.clone();
            v[zlast]["stop_reason"] = json!(stop);
            assert!(
                verify_values(&v).is_err(),
                "--budget 0 summary.stop_reason tamper {stop} must fail"
            );
        }
        let mut v = zero_values.clone();
        v[zlast]["active"]["confirmed"] = json!(false);
        assert!(verify_values(&v).is_err());
        for skip in ["fire_limit", "unsettled_state", "unconfirmed_state"] {
            let mut v = zero_values.clone();
            v[zlast]["final_audit"]["skip_reason"] = json!(skip);
            assert!(
                verify_values(&v).is_err(),
                "--budget 0 skip_reason tamper {skip} must fail"
            );
        }
        let mut v = zero_values.clone();
        v[zlast]["final_audit"]["skip_reason"] = Value::Null;
        assert!(verify_values(&v).is_err());
        let mut v = zero_values.clone();
        v[zlast]["final_audit"]["error"] = json!("invented error");
        assert!(verify_values(&v).is_err());
        let mut v = zero_values.clone();
        v[zlast]["max_rounds"] = json!(99);
        assert!(verify_values(&v).is_err());
        let mut v = zero_values.clone();
        v[zlast]["max_rounds"] = json!(5);
        assert!(verify_values(&v).is_err());

        // Canonical --budget 17: still zero rounds, but 16 units can run the
        // baseline-vs-baseline audit, so the skip reason must be null.
        let seventeen = run_opts(
            &dataset,
            RunOptions {
                budget: 17,
                ..RunOptions::default_for(&dataset)
            },
            &BTreeMap::new(),
        );
        assert_eq!(seventeen.summary.rounds_run, 0);
        assert_eq!(seventeen.summary.budget.spent, 16);
        assert_eq!(seventeen.summary.final_audit.ran, true);
        assert!(verify_report(&seventeen.rounds, &seventeen.summary).is_ok());
        let seventeen_values = json_values(&seventeen);
        let slast = seventeen_values.len() - 1;
        for stop in ["unsettled", "fire_limit_before_round", "round_limit"] {
            let mut v = seventeen_values.clone();
            v[slast]["stop_reason"] = json!(stop);
            assert!(verify_values(&v).is_err());
        }
        let mut v = seventeen_values.clone();
        v[slast]["active"]["confirmed"] = json!(false);
        assert!(verify_values(&v).is_err());
        let mut v = seventeen_values.clone();
        v[slast]["final_audit"]["skip_reason"] = json!("budget_unavailable");
        assert!(verify_values(&v).is_err());
        let mut v = seventeen_values.clone();
        v[slast]["max_rounds"] = json!(99);
        assert!(verify_values(&v).is_err());
    }

    #[test]
    fn wrong_alert_during_calibration_is_a_failed_candidate_not_a_panic() {
        let dataset = default_dataset();
        let candidate = spec_for(0, 5).unwrap();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        // Correct (program, version) shell, but on calibration case (5,1) the
        // alert is false where this pin's rule says true. That must be a
        // graceful failed measurement, not a judge panic.
        overrides.insert(
            candidate.program,
            (|value, noise| {
                if (value, noise) == (5, 1) {
                    Ok(false)
                } else {
                    Ok(value >= 5)
                }
            }) as Detector,
        );
        let options = RunOptions {
            max_rounds: 1,
            ..RunOptions::default_for(&dataset)
        };
        let out = run_opts(&dataset, options, &overrides);
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::FailedCandidate);
        assert_eq!(
            record.calibration.champion.as_ref().unwrap().score(),
            Score {
                correct: 3,
                false_alarms: 0
            }
        );
        assert_eq!(
            record.calibration.candidate, None,
            "a partial calibration score is null"
        );
        assert_eq!(
            record.gate, None,
            "calibration failure never consumes a gate slice"
        );
        assert_eq!(
            record.error.as_deref(),
            Some("candidate calibration: misreply")
        );
        assert_eq!(record.restore_confirmed, Some(true));
        assert!(record.confirm.rollback.as_ref().unwrap().ok);
        assert_eq!(record.config.after.spec, Some(baseline_spec()));
        assert_eq!(
            stage_count(&record.budget.charges, ChargeStage::CalibrationCandidate),
            2
        );
        assert_eq!(record.budget.spent_after, 7);

        let events = out.engine.host.bus().snapshot(0);
        // The worker call itself completed (and stays charged); the judge
        // rejected its wrong alert as a failed measurement.
        assert!(events.iter().any(|event| {
            event.trigger == Some(out.engine.worker)
                && event.kind == EventKind::ProgramFinished
                && event.data["program"] == candidate.program
                && event.data["status"] == "finished"
        }));
        assert_eq!(out.summary.holdout_quota.consumed_slices.len(), 0);
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.budget.spent, 23);
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .is_ok(),
            "{:?}",
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .err()
        );
    }

    #[test]
    fn wrong_alert_during_gate_is_a_failed_candidate_not_a_panic() {
        let dataset = default_dataset();
        let candidate = spec_for(0, 5).unwrap();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        // Calibration is canonical (4/4). On the first gate input (6,5) the
        // shell is right but the alert is false where the pin says true.
        overrides.insert(
            candidate.program,
            (|value, noise| {
                if (value, noise) == (6, 5) {
                    Ok(false)
                } else {
                    Ok(value >= 5)
                }
            }) as Detector,
        );
        let options = RunOptions {
            max_rounds: 1,
            ..RunOptions::default_for(&dataset)
        };
        let out = run_opts(&dataset, options, &overrides);
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::FailedCandidate);
        assert_eq!(record.error.as_deref(), Some("gate candidate: misreply"));
        assert_eq!(
            record.calibration.candidate.as_ref().unwrap().score(),
            Score {
                correct: 4,
                false_alarms: 0
            }
        );
        let gate = record.gate.as_ref().unwrap();
        assert!(gate.consumed);
        assert_eq!(gate.slice_index, 0);
        assert_eq!(
            gate.champion.as_ref().unwrap().score(),
            Score {
                correct: 4,
                false_alarms: 0
            }
        );
        assert_eq!(gate.candidate, None, "a partial gate score is null");
        assert_eq!(gate.passed, None);
        assert_eq!(record.confirm.candidate, None);
        assert_eq!(record.restore_confirmed, Some(true));
        assert!(record.confirm.rollback.as_ref().unwrap().ok);
        assert_eq!(record.config.after.spec, Some(baseline_spec()));
        assert_eq!(
            stage_count(&record.budget.charges, ChargeStage::GateCandidate),
            1
        );
        assert_eq!(record.budget.spent_after, 14);
        assert_eq!(out.summary.holdout_quota.consumed_slices.len(), 1);
        assert_eq!(out.summary.accepted, 0);
        assert_eq!(out.summary.budget.spent, 30);
        let events = out.engine.host.bus().snapshot(0);
        // The worker call itself completed and is charged; its alert was
        // wrong, so the judge discarded the partial gate score.
        assert!(events.iter().any(|event| {
            event.trigger == Some(out.engine.worker)
                && event.kind == EventKind::ProgramFinished
                && event.data["program"] == candidate.program
                && event.data["status"] == "finished"
        }));
        assert!(
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .is_ok(),
            "{:?}",
            verify_report_with(
                &out.rounds,
                &out.summary,
                VerifyLimits {
                    max_rounds: 1,
                    gate_capacity: 5
                }
            )
            .err()
        );
    }

    #[test]
    fn champion_calibration_timeout_is_unsettled_and_unconfirmed() {
        let dataset = default_dataset();
        fn slow_baseline(value: u8, noise: u8) -> Result<bool, String> {
            if (value, noise) == (5, 1) {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(value >= 8)
        }
        let baseline = baseline_spec();
        let mut overrides: BTreeMap<u64, Detector> = BTreeMap::new();
        overrides.insert(baseline.program, slow_baseline);
        let options = RunOptions {
            timeout: Duration::from_millis(30),
            ..RunOptions::default_for(&dataset)
        };
        let mut out = run_opts(&dataset, options, &overrides);
        assert_eq!(out.summary.rounds_run, 1);
        assert_eq!(out.summary.stop_reason, StopReason::Unsettled);
        let record = &out.rounds[0];
        assert_eq!(record.decision, Decision::Unsettled);
        assert_eq!(
            record.error.as_deref(),
            Some("champion calibration: unsettled")
        );
        assert_eq!(record.calibration.champion, None);
        assert_eq!(record.calibration.candidate, None);
        assert_eq!(record.gate, None);
        assert!(
            record.config.edits.is_empty(),
            "no route edit happened before the timeout"
        );
        assert_eq!(record.config.after.spec, Some(baseline));
        assert_eq!(record.config.after.config_version, 1);
        // D4: a stop on Unsettled never claims a confirmed route, even though
        // this round had not switched away from the previously confirmed pin.
        assert_eq!(out.summary.active.confirmed, false);
        assert_eq!(out.summary.final_audit.ran, false);
        assert_eq!(
            out.summary.final_audit.skip_reason.as_deref(),
            Some("unconfirmed_state")
        );
        assert_eq!(out.summary.budget.spent, 2);
        assert_eq!(driver_starts(&out), 2);
        assert!(
            verify_report(&out.rounds, &out.summary).is_ok(),
            "{:?}",
            verify_report(&out.rounds, &out.summary).err()
        );

        // Let the late worker finish and the Host settle without a new
        // delivery: the run stays stopped, unconfirmed, at version 1.
        std::thread::sleep(Duration::from_millis(280));
        let settled = perf::drive_until(
            &mut out.engine.host,
            &out.engine.clock,
            Duration::from_secs(2),
            |h| h.rounds().is_empty() && !h.programs_busy(),
        );
        assert!(settled, "the slow baseline worker should eventually finish");
        assert_eq!(out.engine.current_version(), 1);
        assert_eq!(out.engine.actual_spec(), Some(baseline));
        assert_eq!(out.engine.confirmed, false);
        assert_eq!(driver_starts(&out), 2);
    }

    #[test]
    fn generator_exhausted_stop_is_proven_from_the_calibration_ledger() {
        let dataset = default_dataset();
        let options = RunOptions {
            max_rounds: 5,
            ..RunOptions::default_for(&dataset)
        };
        let out = run_opts(&dataset, options, &BTreeMap::new());
        assert_eq!(out.summary.rounds_run, 4);
        assert_eq!(out.summary.stop_reason, StopReason::GeneratorExhausted);
        assert_eq!(out.summary.accepted, 1);
        let limits = VerifyLimits {
            max_rounds: 5,
            gate_capacity: 5,
        };
        assert!(
            verify_report_with(&out.rounds, &out.summary, limits).is_ok(),
            "{:?}",
            verify_report_with(&out.rounds, &out.summary, limits).err()
        );
        // The same report is rejected by the canonical limits (max_rounds 4):
        // no CLI can produce max_rounds=5, so its generator_exhausted proof
        // must not be accepted as canonical.
        assert!(verify_report(&out.rounds, &out.summary).is_err());
    }
}
