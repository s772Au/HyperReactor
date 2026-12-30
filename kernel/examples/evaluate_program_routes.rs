//! Evaluate two fixed program proposals on a disposable Host. The driver sends
//! only measurements. Labels, splits and the adoption rule stay with the judge.
//! Run with cargo run --offline --locked --no-default-features --example evaluate_program_routes.
//! Append `-- --max-calls 33` to interrupt the second proposal and verify rollback.
//! An invalid call limit returns `InvalidCallLimit` before any measurements.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        ConfigVersion,
        config::{SignalSpec, SourceKind},
    },
    entries::Access,
    host::{
        Host, HostDeps,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramSpec},
        testing::{
            RecordingDevice,
            perf::{self, Probe, ProbeClock},
        },
    },
    obs::EventKind,
    programs::{Limits, Policy},
    triggers::{Event, ReplaceError, TargetError},
};
use serde_json::json;
use std::ffi::OsString;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const DRIVER: u64 = 10;
const ENTRY: &str = "classify";
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Route {
    id: u64,
    pin: u64,
}

const ORIGINAL: Route = Route { id: 11, pin: 2 };
const SENSITIVE: Route = Route { id: 12, pin: 5 };
const CONTRAST: Route = Route { id: 13, pin: 3 };

// Synthetic change detector. Each pair is (foreground change, background noise).
type Reading = (u8, u8);
type Case = (Reading, bool);
type Detector = fn(u8, u8) -> Result<bool, String>;
const DETECTORS: [(Route, Detector); 3] = [
    (ORIGINAL, |value, _| Ok(value >= 8)),
    (SENSITIVE, |value, _| Ok(value >= 4)),
    (
        CONTRAST,
        |value, noise| Ok(value.saturating_sub(noise) >= 4),
    ),
];
const CALIBRATION: [Case; 4] = [
    ((2, 1), false),
    ((5, 1), true),
    ((3, 2), false),
    ((9, 2), true),
];
// Each proposal has its own previously unused validation set. Never give
// an entry the label, the partition or the other arm's decision.
const TRIALS: [(Route, [Case; 4]); 2] = [
    (
        SENSITIVE,
        [
            ((6, 5), false),
            ((10, 3), true),
            ((7, 6), false),
            ((1, 0), false),
        ],
    ),
    (
        CONTRAST,
        [
            ((5, 4), false),
            ((7, 3), true),
            ((4, 3), false),
            ((11, 5), true),
        ],
    ),
];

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

#[derive(Default)]
struct Exchange {
    input: Option<(Handle, Reading)>,
    answer: Option<(Route, bool)>,
}

struct Trial {
    host: Host,
    clock: Arc<Probe>,
    worker: Handle,
    driver: Handle,
    slot: Arc<Mutex<Exchange>>,
    // One unit per admitted measurement, including failed calls and confirmations.
    calls_left: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum CallFailure {
    Budget,
    Unsettled,
    Unverified,
}

#[derive(Debug, PartialEq, Eq)]
enum TrialFailure {
    InvalidCallLimit,
    BudgetBeforeTrial,
    FireLimitBeforeTrial,
    BudgetRestored { revision: u64 },
    Edit(ReplaceError),
    NoRollbackRevision,
    Baseline(CallFailure),
    Unsettled,
    Restored { revision: u64 },
    RestoreUnconfirmed { revision: u64 },
}

impl Trial {
    fn new() -> Self {
        Self::with_detectors(DETECTORS)
    }

    fn with_detectors(detectors: [(Route, Detector); 3]) -> Self {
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

        for (route, decide) in detectors {
            let classify = Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
                let args = ctx.args().ok_or("missing reading")?;
                let (value, noise): Reading =
                    serde_json::from_value(args.clone()).map_err(|e| format!("{e}"))?;
                let alert = decide(value, noise)?;
                ctx.reply(json!([route.id, route.pin, alert]));
                Ok(())
            }));
            assert!(deps.programs.install(program(
                route.id,
                route.pin,
                ENTRY,
                worker_rights,
                classify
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
        let mut target = perf::external_program(ORIGINAL.id, ENTRY, "", None);
        target.source.kind = SourceKind::Signal;
        target.source.external = None;
        target.source.signal = Some(SignalSpec { name: "*".into() });
        target.target.program.as_mut().unwrap().version = Some(ORIGINAL.pin);
        let worker = host
            .register(1, Ring::Reactor, worker_rights, Arc::new(target), now)
            .unwrap();
        for route in [ORIGINAL, SENSITIVE, CONTRAST] {
            let entry = host.kernel().resolve(route.id, ENTRY).unwrap();
            assert!(host.kernel_mut().set_call_grant(driver, entry, true));
        }
        Self {
            host,
            clock,
            worker,
            driver,
            slot,
            calls_left: usize::MAX,
        }
    }

    fn revision(&self) -> u64 {
        self.host.kernel().config_version(self.worker).unwrap()
    }

    fn next_revision(&self, expected: u64) -> Result<ConfigVersion, ReplaceError> {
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

    // Only this disposable Host is edited. Use the revision the trial owns,
    // never advance past another editor's accepted or parked replacement.
    fn select(&mut self, expected: u64, route: Route) -> Result<u64, ReplaceError> {
        assert!(self.host.rounds().is_empty() && !self.host.programs_busy());
        let version = self.next_revision(expected)?;
        let mut next = self
            .host
            .kernel()
            .config(self.worker)
            .unwrap()
            .as_ref()
            .clone();
        let target = next
            .target
            .program
            .as_mut()
            .ok_or(ReplaceError::Target(TargetError::NoProgram))?;
        target.id = route.id;
        target.version = Some(route.pin);
        self.host.kernel_mut().replace_config(
            self.worker,
            Arc::new(next),
            version,
            self.clock.now_us(),
        )?;
        assert_eq!(self.revision(), version.get());
        Ok(version.get())
    }

    fn classify(&mut self, route: Route, reading: Reading) -> Result<bool, CallFailure> {
        if self.calls_left == 0 {
            return Err(CallFailure::Budget);
        }
        let cursor = self.host.bus().stats().latest_seq;
        {
            let mut slot = self.slot.lock().unwrap();
            assert!(slot.input.replace((self.worker, reading)).is_none());
            assert!(slot.answer.is_none());
        }
        let event = Event::ExternalChannel {
            channel: "measure".into(),
        };
        match self.host.deliver(event, self.clock.now_us()) {
            1 => self.calls_left -= 1,
            0 => {
                self.slot.lock().unwrap().input = None;
                return Err(CallFailure::Unverified);
            }
            _ => return Err(CallFailure::Unsettled),
        }
        if !perf::drive_until(&mut self.host, &self.clock, LIMIT, |h| {
            h.rounds().is_empty() && !h.programs_busy()
        }) {
            return Err(CallFailure::Unsettled);
        }
        let exchange = std::mem::take(&mut *self.slot.lock().unwrap());
        // Require one dispatch and completion on each side. The reply alone
        // cannot establish which program the Host actually dispatched.
        let events = self.host.bus().snapshot(cursor);
        if events
            .iter()
            .any(|e| e.kind == EventKind::ProgramFinished && e.data["detached"] == true)
        {
            return Err(CallFailure::Unsettled);
        }
        for (source, program, entry) in
            [(self.driver, DRIVER, "ask"), (self.worker, route.id, ENTRY)]
        {
            let of_kind = |kind| {
                events
                    .iter()
                    .filter(|e| e.trigger == Some(source) && e.kind == kind)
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
        match exchange.answer {
            Some((actual, alert)) if actual == route => Ok(alert),
            _ => Err(CallFailure::Unverified),
        }
    }

    fn score(&mut self, route: Route, cases: &[Case; 4]) -> Result<Score, CallFailure> {
        let mut score = Score::default();
        for &(reading, expected) in cases {
            // Keep the last measurement for confirmation, including rollback.
            if self.calls_left <= 1 {
                return Err(CallFailure::Budget);
            }
            let alert = self.classify(route, reading)?;
            score.correct += u8::from(alert == expected);
            score.false_alarms += u8::from(alert && !expected);
        }
        Ok(score)
    }

    fn confirm(&mut self, route: Route) -> Result<bool, CallFailure> {
        // This unscored input separates the original from both fixed proposals.
        let alert = self.classify(route, (6, 2))?;
        if alert != (route != ORIGINAL) {
            return Err(CallFailure::Unverified);
        }
        Ok(alert)
    }

    // Each measurement may fire both Triggers. A verified route must still
    // have a fire left on each side for the next caller.
    fn can_spare_fires(&self, measurements: usize) -> bool {
        [self.driver, self.worker].into_iter().all(|handle| {
            self.host.kernel().state(handle).is_some_and(|state| {
                state
                    .remaining_fires()
                    .is_none_or(|n| n > measurements as u64)
            })
        })
    }

    fn compare(
        &mut self,
        active: Route,
        revision: u64,
        proposal: Route,
        held_out: &[Case; 4],
    ) -> Result<(Route, u64, serde_json::Value), TrialFailure> {
        // Do not spend a held-out case on an externally changed baseline.
        // Even the last legal candidate revision needs a successor for undo.
        if !self.host.rounds().is_empty() || self.host.programs_busy() {
            return Err(TrialFailure::Unsettled);
        }
        let next = self.next_revision(revision).map_err(TrialFailure::Edit)?;
        if next.next().is_none() {
            return Err(TrialFailure::NoRollbackRevision);
        }
        let target = &self.host.kernel().config(self.worker).unwrap().target;
        if !target.program.as_ref().is_some_and(|p| {
            p.id == active.id && p.version == Some(active.pin) && p.function == ENTRY
        }) {
            return Err(TrialFailure::Baseline(CallFailure::Unverified));
        }
        // A complete baseline, at least one candidate input and a confirmation.
        let per_arm = CALIBRATION.len() + held_out.len();
        if self.calls_left < per_arm + 2 {
            return Err(TrialFailure::BudgetBeforeTrial);
        }
        if !self.can_spare_fires(self.calls_left.min(2 * per_arm + 1)) {
            return Err(TrialFailure::FireLimitBeforeTrial);
        }
        let scores = |trial: &mut Trial, route| -> Result<_, CallFailure> {
            Ok([
                trial.score(route, &CALIBRATION)?,
                trial.score(route, held_out)?,
            ])
        };
        let baseline = scores(self, active).map_err(TrialFailure::Baseline)?;
        let candidate_version = self
            .select(revision, proposal)
            .map_err(TrialFailure::Edit)?;
        // Even a winning candidate must answer one more call on the same Trigger.
        let attempt = scores(self, proposal).and_then(|candidate| {
            let confirmed = improves(baseline, candidate)
                .then(|| self.confirm(proposal))
                .transpose()?;
            Ok((candidate, confirmed))
        });
        let (candidate, active, revision, confirmed) = match attempt {
            Ok((scores, Some(alert))) => (scores, proposal, candidate_version, alert),
            // This Host is disposable. Never reroute while work may still run.
            Err(CallFailure::Unsettled) => return Err(TrialFailure::Unsettled),
            rejected => {
                let revision = self
                    .select(candidate_version, active)
                    .map_err(TrialFailure::Edit)?;
                // A failed candidate confirmation can make this an extra
                // measurement. Restore the pin even if we cannot verify it.
                if !self.can_spare_fires(1) {
                    return Err(TrialFailure::RestoreUnconfirmed { revision });
                }
                let alert = self
                    .confirm(active)
                    .map_err(|_| TrialFailure::RestoreUnconfirmed { revision })?;
                // A failed call supplies no score. Report the failure only
                // after verifying the restored route by its own receipts.
                let (scores, _) = rejected.map_err(|error| match error {
                    CallFailure::Budget => TrialFailure::BudgetRestored { revision },
                    _ => TrialFailure::Restored { revision },
                })?;
                (scores, active, revision, alert)
            }
        };
        let keep = active == proposal;
        let report = json!({
            "proposal": {"id": proposal.id, "pin": proposal.pin, "config": candidate_version},
            "cases_per_split": CALIBRATION.len(),
            "calibration": {"old": baseline[0], "new": candidate[0]},
            "held_out": {"old": baseline[1], "new": candidate[1]},
            "keep": keep, "confirmation_alert": confirmed,
            "active": {"id": active.id, "pin": active.pin, "config": revision},
        });
        Ok((active, revision, report))
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
struct Score {
    correct: u8,
    false_alarms: u8,
}

fn improves(old: [Score; 2], new: [Score; 2]) -> bool {
    new[0].correct > old[0].correct
        && new[1].correct >= old[1].correct
        && new[1].false_alarms <= old[1].false_alarms
}

fn evaluate(trial: &mut Trial, trials: [(Route, [Case; 4]); 2]) -> Result<(), TrialFailure> {
    let mut active = ORIGINAL;
    let mut revision = trial.revision();
    for (proposal, held_out) in trials {
        let previous = revision;
        let report;
        (active, revision, report) = trial.compare(active, revision, proposal, &held_out)?;
        assert_eq!(report["confirmation_alert"], active != ORIGINAL);
        assert_eq!(report["keep"], proposal == CONTRAST);
        assert_eq!(revision - previous, if active == proposal { 1 } else { 2 });
        println!("{report}");
    }
    assert_eq!((active, revision), (CONTRAST, trial.revision()));
    Ok(())
}

fn call_limit(args: &[OsString]) -> Result<Option<usize>, TrialFailure> {
    match args {
        [] => Ok(None),
        [flag, n] if flag == "--max-calls" => n
            .to_str()
            .and_then(|s| s.parse().ok())
            .map(Some)
            .ok_or(TrialFailure::InvalidCallLimit),
        _ => Err(TrialFailure::InvalidCallLimit),
    }
}

fn main() -> Result<(), TrialFailure> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let Some(limit) = call_limit(&args)? else {
        return evaluate(&mut Trial::new(), TRIALS);
    };
    let mut trial = Trial::new();
    trial.calls_left = limit;
    let result = evaluate(&mut trial, TRIALS);
    eprintln!("measurements={} limit={limit}", limit - trial.calls_left);
    result
}

#[test]
fn invalid_call_limits_are_distinct_from_an_exhausted_budget() {
    let flag = OsString::from("--max-calls");
    assert_eq!(call_limit(&[]), Ok(None));
    assert_eq!(call_limit(&[flag.clone(), "0".into()]), Ok(Some(0)));
    assert_eq!(call_limit(&[flag.clone(), "33".into()]), Ok(Some(33)));
    let overflow = format!("{}0", usize::MAX);
    for value in ["", "-1", &overflow] {
        assert_eq!(
            call_limit(&[flag.clone(), value.into()]),
            Err(TrialFailure::InvalidCallLimit)
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'3', 0xff]);
        assert_eq!(
            call_limit(&[flag, bad]),
            Err(TrialFailure::InvalidCallLimit)
        );
    }
}

#[cfg(test)]
fn check_calls(trial: &Trial, driver: usize, worker: usize) {
    let events = trial.host.bus().snapshot(0);
    for (source, count) in [(trial.driver, driver), (trial.worker, worker)] {
        for kind in [EventKind::ProgramStarted, EventKind::ProgramFinished] {
            let actual = events
                .iter()
                .filter(|e| e.trigger == Some(source) && e.kind == kind)
                .count();
            assert_eq!(actual, count, "{source:?} {kind:?}");
        }
    }
}

#[test]
fn rollback_and_adoption_are_confirmed_by_later_calls() {
    let mut seen = std::collections::BTreeSet::from([(6, 2)]);
    for (reading, _) in CALIBRATION
        .into_iter()
        .chain(TRIALS.into_iter().flat_map(|(_, split)| split))
    {
        assert!(seen.insert(reading), "a validation input was already used");
    }
    for order in [TRIALS, [TRIALS[1], TRIALS[0]]] {
        let mut trial = Trial::new();
        evaluate(&mut trial, order).unwrap();
        // In reverse order the second rollback restores a previous winner.
        check_calls(&trial, 34, 34);
    }
}

#[test]
fn the_call_limit_spans_trials_and_reserves_a_real_rollback_confirmation() {
    use TrialFailure::{BudgetBeforeTrial, BudgetRestored};
    for (limit, used, outcome, revision, active) in [
        (0, 0, Err(BudgetBeforeTrial), 1, ORIGINAL),
        (9, 0, Err(BudgetBeforeTrial), 1, ORIGINAL),
        (10, 10, Err(BudgetRestored { revision: 3 }), 3, ORIGINAL),
        (17, 17, Err(BudgetBeforeTrial), 3, ORIGINAL),
        (33, 33, Err(BudgetRestored { revision: 5 }), 5, ORIGINAL),
        (34, 34, Ok(()), 4, CONTRAST),
    ] {
        let mut trial = Trial::new();
        trial.calls_left = limit;
        assert_eq!(evaluate(&mut trial, TRIALS), outcome);
        assert_eq!(limit - trial.calls_left, used);
        check_calls(&trial, used, used);
        assert_eq!(trial.revision(), revision);
        let target = &trial.host.kernel().config(trial.worker).unwrap().target;
        let program = target.program.as_ref().unwrap();
        assert_eq!((program.id, program.version), (active.id, Some(active.pin)));
    }
}

#[cfg(test)]
fn limit_fires(trial: &mut Trial, handle: Handle, limit: u32) {
    let mut cfg = trial.host.kernel().config(handle).unwrap().clone();
    Arc::make_mut(&mut cfg).limits.max_fires = Some(limit);
    trial
        .host
        .kernel_mut()
        .replace_config(
            handle,
            cfg,
            ConfigVersion::FIRST.next().unwrap(),
            trial.clock.now_us(),
        )
        .unwrap();
}

#[test]
fn each_trigger_needs_one_fire_after_adoption_or_rollback() {
    for (proposal, held_out) in TRIALS {
        for worker in [false, true] {
            for (budget, fires, used) in [
                (34, 16, 0),
                (34, 17, 0),
                (34, 18, 17),
                (10, 10, 0),
                (10, 11, 10),
            ] {
                let mut trial = Trial::new();
                let handle = if worker { trial.worker } else { trial.driver };
                limit_fires(&mut trial, handle, fires);
                trial.calls_left = budget;
                let revision = trial.revision();
                let result = trial.compare(ORIGINAL, revision, proposal, &held_out);
                check_calls(&trial, used, used);
                assert_eq!(trial.calls_left, budget - used);
                let active = if used == 0 {
                    assert_eq!(result, Err(TrialFailure::FireLimitBeforeTrial));
                    assert_eq!(trial.revision(), revision);
                    ORIGINAL
                } else if used == budget {
                    assert_eq!(
                        result,
                        Err(TrialFailure::BudgetRestored {
                            revision: revision + 2
                        })
                    );
                    ORIGINAL
                } else {
                    let (active, _, _) = result.unwrap();
                    let expected = if proposal == CONTRAST {
                        CONTRAST
                    } else {
                        ORIGINAL
                    };
                    assert_eq!(active, expected);
                    active
                };
                // The next caller supplies its own measurement budget.
                trial.calls_left = 1;
                assert_eq!(trial.classify(active, (6, 2)), Ok(active != ORIGINAL));
                check_calls(&trial, used + 1, used + 1);
            }
        }
    }
}

#[test]
fn consecutive_trials_honor_prior_edits_and_already_spent_fires() {
    for (fires, calls) in [(34, 17), (35, 34)] {
        let mut trial = Trial::new();
        let worker = trial.worker;
        limit_fires(&mut trial, worker, fires);
        let result = evaluate(&mut trial, TRIALS);
        check_calls(&trial, calls, calls);
        if fires == 34 {
            assert_eq!(result, Err(TrialFailure::FireLimitBeforeTrial));
            assert_eq!(trial.revision(), 4);
        } else {
            assert_eq!(result, Ok(()));
            assert_eq!(trial.revision(), 5);
        }
    }
}

#[test]
fn trials_check_ownership_and_reserve_the_rollback_before_scoring() {
    for (external, expected) in [
        (2, 1),
        (2, 3),
        (u64::MAX - 1, u64::MAX - 1),
        (u64::MAX - 2, u64::MAX - 2),
    ] {
        let mut trial = Trial::new();
        let mut config = (**trial.host.kernel().config(trial.worker).unwrap()).clone();
        config.limits.max_fires = Some(500);
        trial
            .host
            .kernel_mut()
            .replace_config(
                trial.worker,
                Arc::new(config),
                ConfigVersion::new(external).unwrap(),
                trial.clock.now_us(),
            )
            .unwrap();
        let result = trial.compare(ORIGINAL, expected, SENSITIVE, &TRIALS[0].1);
        if external == u64::MAX - 2 {
            let (active, revision, _) = result.unwrap();
            assert_eq!((active, revision), (ORIGINAL, u64::MAX));
            continue;
        } else if external == expected {
            assert_eq!(result, Err(TrialFailure::NoRollbackRevision));
        } else {
            assert!(matches!(
                result,
                Err(TrialFailure::Edit(ReplaceError::Version { .. }))
            ));
            assert_eq!(
                trial.compare(CONTRAST, external, SENSITIVE, &TRIALS[0].1),
                Err(TrialFailure::Baseline(CallFailure::Unverified))
            );
        }
        assert_eq!(trial.revision(), external);
        assert!(
            trial
                .host
                .bus()
                .snapshot(0)
                .iter()
                .all(|e| e.kind != EventKind::ProgramStarted)
        );
    }
}

#[test]
fn failed_candidate_calls_restore_and_confirm_the_original_pin() {
    for (index, (proposal, held_out)) in TRIALS.into_iter().enumerate() {
        let mut detectors = DETECTORS;
        // Fail during held-out scoring, or only during the winning route's
        // independent confirmation. Both programs really run on Ring 2.
        detectors[index + 1].1 = if index == 0 {
            |v, n| {
                if (v, n) == (7, 6) {
                    Err("held-out failure".into())
                } else {
                    Ok(v >= 4)
                }
            }
        } else {
            |v, n| {
                if (v, n) == (6, 2) {
                    Err("confirmation failure".into())
                } else {
                    Ok(v.saturating_sub(n) >= 4)
                }
            }
        };
        let mut trial = Trial::with_detectors(detectors);
        assert_eq!(
            trial.compare(ORIGINAL, 1, proposal, &held_out),
            Err(TrialFailure::Restored { revision: 3 })
        );
        let events = trial.host.bus().snapshot(0);
        let worker = events
            .iter()
            .filter(|e| e.trigger == Some(trial.worker) && e.kind == EventKind::ProgramFinished)
            .collect::<Vec<_>>();
        assert_eq!(worker.len(), if index == 0 { 16 } else { 18 });
        let failed = worker[worker.len() - 2];
        assert_eq!(failed.data["program"], proposal.id);
        assert_eq!(failed.data["status"], "failed");
        let restored = worker.last().unwrap();
        assert_eq!(restored.data["program"], ORIGINAL.id);
        assert_eq!(restored.data["status"], "finished");
        assert_eq!(trial.classify(ORIGINAL, (6, 2)), Ok(false));
    }
}

#[test]
fn a_denied_candidate_call_restores_the_route_without_restoring_its_grant() {
    let mut trial = Trial::new();
    trial.calls_left = 21;
    let entry = trial.host.kernel().resolve(SENSITIVE.id, ENTRY).unwrap();
    assert!(
        trial
            .host
            .kernel_mut()
            .set_call_grant(trial.driver, entry, false)
    );
    for revision in [1, 3] {
        assert_eq!(
            trial.compare(ORIGINAL, revision, SENSITIVE, &TRIALS[0].1),
            Err(TrialFailure::Restored {
                revision: revision + 2
            })
        );
    }
    assert!(
        trial
            .host
            .bus()
            .snapshot(0)
            .iter()
            .all(|e| { e.kind != EventKind::ProgramStarted || e.data["program"] != SENSITIVE.id })
    );
    assert_eq!(trial.confirm(ORIGINAL), Ok(false));
    assert_eq!(trial.calls_left, 0);
    check_calls(&trial, 21, 19);
}

#[test]
fn a_finished_call_with_the_wrong_confirmation_also_rolls_back() {
    let mut detectors = DETECTORS;
    detectors[2].1 = |v, n| Ok((v, n) != (6, 2) && v.saturating_sub(n) >= 4);
    let mut trial = Trial::with_detectors(detectors);
    assert_eq!(
        trial.compare(ORIGINAL, 1, CONTRAST, &TRIALS[1].1),
        Err(TrialFailure::Restored { revision: 3 })
    );
    assert_eq!(trial.confirm(ORIGINAL), Ok(false));

    // The losing confirmation spent the last unit. Restore the pin but
    // never claim that the restored worker ran without a fresh call.
    let mut capped = Trial::with_detectors(detectors);
    capped.calls_left = 17;
    assert_eq!(
        capped.compare(ORIGINAL, 1, CONTRAST, &TRIALS[1].1),
        Err(TrialFailure::RestoreUnconfirmed { revision: 3 })
    );
    assert_eq!(capped.calls_left, 0);
    check_calls(&capped, 17, 17);
    let target = &capped.host.kernel().config(capped.worker).unwrap().target;
    assert_eq!(target.program.as_ref().unwrap().id, ORIGINAL.id);

    // A second confirmation also needs another fire on both Triggers.
    for (fires, used, outcome) in [
        (18, 17, TrialFailure::RestoreUnconfirmed { revision: 4 }),
        (19, 18, TrialFailure::Restored { revision: 4 }),
    ] {
        let mut limited = Trial::with_detectors(detectors);
        let worker = limited.worker;
        limit_fires(&mut limited, worker, fires);
        assert_eq!(
            limited.compare(ORIGINAL, 2, CONTRAST, &TRIALS[1].1),
            Err(outcome)
        );
        check_calls(&limited, used, used);
        assert_eq!(limited.classify(ORIGINAL, (6, 2)), Ok(false));
    }
}

#[test]
fn failed_rollback_confirmation_is_not_a_verified_recovery() {
    let mut detectors = DETECTORS;
    detectors[0].1 = |v, n| {
        if (v, n) == (6, 2) {
            Err("unconfirmed".into())
        } else {
            Ok(v >= 8)
        }
    };
    let mut trial = Trial::with_detectors(detectors);
    assert_eq!(
        trial.compare(ORIGINAL, 1, SENSITIVE, &TRIALS[0].1),
        Err(TrialFailure::RestoreUnconfirmed { revision: 3 })
    );
    assert_eq!(trial.revision(), 3);
}

#[test]
fn stale_rollback_does_not_overwrite_a_newer_edit() {
    let mut trial = Trial::new();
    let proposal = trial.select(trial.revision(), SENSITIVE).unwrap();
    let newer = trial.select(proposal, CONTRAST).unwrap();
    assert!(matches!(
        trial.select(proposal, ORIGINAL),
        Err(ReplaceError::Version { .. })
    ));
    assert_eq!(trial.revision(), newer);
    assert_eq!(trial.classify(CONTRAST, (6, 1)), Ok(true));
}

#[test]
fn unavailable_pin_leaves_the_existing_route_callable() {
    let mut trial = Trial::new();
    let original = trial.revision();
    let missing = Route {
        pin: SENSITIVE.pin + 1,
        ..SENSITIVE
    };
    assert!(matches!(
        trial.select(original, missing),
        Err(ReplaceError::Target(TargetError::ProgramVersion { program, expected, actual }))
            if program == missing.id && expected == missing.pin && actual == SENSITIVE.pin
    ));
    assert_eq!(trial.revision(), original);
    assert_eq!(trial.classify(ORIGINAL, (6, 2)), Ok(false));
}

#[test]
fn equal_validation_accuracy_with_more_false_alarms_is_a_regression() {
    let score = |correct, false_alarms| Score {
        correct,
        false_alarms,
    };
    assert!(!improves(
        [score(3, 0), score(3, 0)],
        [score(4, 0), score(3, 1)],
    ));
}
