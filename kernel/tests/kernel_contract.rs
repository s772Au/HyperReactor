//! Contract-configured instances: registration, the five sources, missed slots,
//! in-flight ceiling, priority, pre-roll, pause, terminal states, snapshots,
//! hot and drain replacement, and the event queue.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Outcome, Rights, Ring,
    admission::{Limits, Refusal},
    contract::{
        Actor, ConfigEventKind, ConfigVersion, Status, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ConditionSpec, Edge, ExternalSpec, FeedSpec, FeedWindow,
            KERNEL_PROGRAM_ID, MacroRef, Missed, Policy, ProgramRef, RenewMode, RpmClass,
            SignalSpec, SourceKind, TargetConfig, TargetKind,
        },
    },
    entries::{Access, Builtin, Entry},
    programs,
    triggers::{
        Event, EventRef, RegisterError, ReplaceError, Source, Target, TargetError, Trigger,
    },
};
use std::sync::Arc;

const MS: u64 = 1_000;
const HOUR: u64 = 3_600_000_000;

fn model() -> bool {
    true
}
fn version(n: u64) -> ConfigVersion {
    ConfigVersion::new(n).expect("versions start at 1")
}
fn base() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(HOUR);
    c
}
fn once(at_ms: u64) -> TriggerConfig {
    let mut c = base();
    c.source.kind = SourceKind::Once;
    c.source.at_ms = Some(at_ms);
    c.limits.max_fires = Some(1);
    c
}
fn periodic(first_ms: u64, period_ms: u64) -> TriggerConfig {
    let mut c = base();
    c.source.kind = SourceKind::Periodic;
    c.source.first_ms = Some(first_ms);
    c.source.period_ms = Some(period_ms);
    // A periodic model instance draws from the reserved pool.
    c.limits.budget.rpm_class = RpmClass::Reserved;
    c
}
fn condition(reference: &str, edge: Edge, cooldown_ms: u64) -> TriggerConfig {
    let mut c = base();
    c.source.kind = SourceKind::Condition;
    c.source.condition = Some(ConditionSpec {
        r#ref: reference.to_string(),
        edge,
        cooldown_ms,
    });
    c
}
fn signal(name: &str) -> TriggerConfig {
    let mut c = base();
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec {
        name: name.to_string(),
    });
    c
}
fn external(channel: &str) -> TriggerConfig {
    let mut c = base();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c
}
fn to_function(mut c: TriggerConfig) -> TriggerConfig {
    c.target.kind = TargetKind::Program;
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".to_string(),
    });
    c
}
fn to_kernel(mut c: TriggerConfig) -> TriggerConfig {
    c.target.kind = TargetKind::Program;
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.target.program = Some(ProgramRef {
        id: KERNEL_PROGRAM_ID,
        version: None,
        function: "click".to_string(),
    });
    c
}
fn to_macro(mut c: TriggerConfig, id: u64) -> TriggerConfig {
    c.target.kind = TargetKind::Macro;
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.target.r#macro = Some(MacroRef { id, version: None });
    c
}
fn enabled(c: &TriggerConfig, on: bool) -> TriggerConfig {
    let mut c = c.clone();
    c.lifecycle.enabled = on;
    c
}
fn text(c: &TriggerConfig, value: &str) -> TriggerConfig {
    let mut c = c.clone();
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: value.to_string(),
        ..Default::default()
    }];
    c
}

/// Program 17 with a concurrent `predict` and an exclusive `reset`.
fn install(k: &mut Kernel) {
    assert!(k.install_program(
        17,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    for (name, access) in [
        ("predict", Access::Concurrent(2.try_into().unwrap())),
        ("reset", Access::Exclusive),
    ] {
        assert!(
            k.export(
                17,
                name,
                Entry {
                    access,
                    default: programs::Policy::Ordered,
                    rights: Rights::ALL,
                },
            )
            .is_some()
        );
    }
}
fn reg(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
    k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .unwrap_or_else(|e| panic!("registration failed: {e}"))
}
fn current(k: &Kernel, h: Handle) -> Arc<TriggerConfig> {
    k.config(h).expect("live contract instance").clone()
}
fn kinds(events: &[hyperreactor_kernel::contract::ConfigEvent]) -> Vec<ConfigEventKind> {
    events.iter().map(|e| e.kind).collect()
}
/// Whether one event starts a round; the round is returned at once.
fn fires(k: &mut Kernel, h: Handle, event: Event, at: u64) -> bool {
    match k.trigger(h, event, at, model) {
        Some(t) => {
            k.fail(t);
            true
        }
        None => false,
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Once,
    Periodic,
    Condition,
    Signal,
    External,
}
#[derive(Clone, Copy, Debug)]
enum Dest {
    Llm,
    Function,
    Kernel,
    Macro,
}

#[test]
fn five_sources_times_four_targets_register_and_fire() {
    let mut k = Kernel::new(20);
    install(&mut k);
    let kinds = [
        Kind::Once,
        Kind::Periodic,
        Kind::Condition,
        Kind::Signal,
        Kind::External,
    ];
    let dests = [Dest::Llm, Dest::Function, Dest::Kernel, Dest::Macro];
    for (i, kind) in kinds.iter().enumerate() {
        for (j, dest) in dests.iter().enumerate() {
            let (config, event) = match kind {
                Kind::Once => (once(10), Event::Timer),
                Kind::Periodic => (periodic(10, 100), Event::Timer),
                Kind::Condition => (
                    condition("lane:1", Edge::Rising, 0),
                    Event::ConditionNamed {
                        name: "lane:1".to_string(),
                        value: true,
                    },
                ),
                Kind::Signal => (
                    signal("tick"),
                    Event::Signal {
                        name: "tick".to_string(),
                    },
                ),
                Kind::External => (
                    external("bridge"),
                    Event::ExternalChannel {
                        channel: "bridge".to_string(),
                    },
                ),
            };
            let config = match dest {
                Dest::Llm => config,
                Dest::Function => to_function(config),
                Dest::Kernel => to_kernel(config),
                Dest::Macro => to_macro(config, 5),
            };
            let expected = match dest {
                Dest::Llm => Target::Llm,
                Dest::Function => k.resolve(17, "predict").unwrap(),
                Dest::Kernel => Target::Kernel(Builtin::Click),
                // The kernel pins the numeric macro id/version; the host
                // registry resolves publication and grants at round start.
                Dest::Macro => Target::Macro { id: 5, version: None },
            };
            let h = k
                .register_config(i * 4 + j, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
                .unwrap_or_else(|e| panic!("{kind:?} x {dest:?}: {e}"));
            assert_eq!(k.target(h), Some(expected), "{kind:?} x {dest:?}");
            let t = k
                .trigger(h, event, 20 * MS, model)
                .unwrap_or_else(|| panic!("{kind:?} x {dest:?} did not fire"));
            assert_eq!(t.target(), expected, "{kind:?} x {dest:?}");
            // The round carries the configuration it was emitted with.
            assert!(Arc::ptr_eq(t.config().unwrap(), k.config(h).unwrap()));
            let snapshot = t.config().unwrap();
            assert_eq!(snapshot.target.kind, config_kind(*dest));
            assert_eq!(k.state(h).unwrap().fires(), 1);
            k.finish(t, Decision::Renew);
        }
    }
    // Every registration is reported, and each one-shot instance ends exhausted.
    let events = k.drain_events();
    assert_eq!(events.len(), 24);
    let count = |kind| events.iter().filter(|e| e.kind == kind).count();
    assert_eq!(count(ConfigEventKind::Created), 20);
    assert_eq!(count(ConfigEventKind::Exhausted), 4);
}
fn config_kind(dest: Dest) -> TargetKind {
    match dest {
        Dest::Llm => TargetKind::Llm,
        Dest::Function | Dest::Kernel => TargetKind::Program,
        Dest::Macro => TargetKind::Macro,
    }
}

fn missed_config(missed: Missed, max_catch_up: Option<u32>, max_inflight: u32) -> TriggerConfig {
    let mut c = periodic(0, 100);
    c.schedule.missed = missed;
    c.schedule.max_catch_up = max_catch_up;
    c.schedule.max_inflight = Some(max_inflight);
    c
}

#[test]
fn skip_drops_the_missed_slots_and_keeps_the_phase() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::Skip, None, 1));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    assert_eq!(k.next_due_us(h), Some(100 * MS));
    // Slots at 100, 200 and 300 ms were missed; one round starts, none is queued.
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(k.next_due_us(h), Some(400 * MS));
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert!(k.ready(399 * MS, |_| true).is_empty());
}

#[test]
fn coalesce_starts_one_round_and_rephases_from_now() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::Coalesce, None, 1));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(k.next_due_us(h), Some(450 * MS));
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert_eq!(k.ready(450 * MS, |_| true).len(), 1);
}

#[test]
fn catch_up_makes_up_at_most_max_catch_up_rounds() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::CatchUp, Some(2), 2));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);
    // The late tick 100 fires one follow=true leader in this pass; ticks 200
    // and 300 become two owed opportunities (bounded by max_catch_up=2).
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1, "one leader per pass; the backlog is owed, not sibling-started");
    let ledger = k.tick_ledger(h).expect("tick ledger");
    assert_eq!((ledger.opportunities, ledger.fires, ledger.owed_pending), (4, 2, 2), "one fired current + two bounded owed: {ledger:?}");
    assert_eq!(k.next_due_us(h), Some(200 * MS), "the first owed opportunity keeps its original due");
    k.finish(turns.pop().unwrap(), Decision::Renew);
    // Follow=true allows one owed round per pass, in original-due order.
    let mut owed = Vec::new();
    for _ in 0..2 {
        let mut next = k.ready(350 * MS, |_| true);
        assert_eq!(next.len(), 1, "one owed round per pass");
        owed.push(next[0].opportunity_us());
        k.finish(next.pop().unwrap(), Decision::Renew);
    }
    assert_eq!(owed, vec![200 * MS, 300 * MS]);
    assert_eq!(k.state(h).unwrap().fires(), 4);
    assert_eq!(k.next_due_us(h), Some(400 * MS));
    let ledger = k.tick_ledger(h).expect("tick ledger");
    assert_eq!((ledger.opportunities, ledger.fires, ledger.owed_pending), (4, 4, 0), "all four original ticks fired once: {ledger:?}");
    assert!(k.ready(399 * MS, |_| true).is_empty());
}

#[test]
fn catch_up_debt_survives_a_full_inflight_ceiling() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::CatchUp, Some(3), 1));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);
    // The ceiling of one round lets a single owed round start per pass.
    for expected in [1, 1, 1, 0] {
        let mut turns = k.ready(350 * MS, |_| true);
        assert_eq!(turns.len(), expected);
        for t in turns.drain(..) {
            k.finish(t, Decision::Renew);
        }
    }
    assert_eq!(k.state(h).unwrap().fires(), 4);
    assert_eq!(k.next_due_us(h), Some(400 * MS));
}

#[test]
fn jittered_next_tick_is_not_missed_before_its_due() {
    // Slot 3, generation 1, period 1000 ms, jitter span 400 ms. The
    // deterministic jitter places tick 0 at 1_067_536 us and tick 1 at
    // 2_024_937 us. Firing tick 0 late at 2_010_000 us is before tick 1 is
    // actually due, so no missed-tick policy may consume or promise tick 1.
    for (missed, max_catch_up) in [(Missed::Skip, None), (Missed::CatchUp, Some(1))] {
        let mut config = periodic(1000, 1000);
        config.source.jitter_ms = Some(400);
        config.schedule.missed = missed;
        config.schedule.max_catch_up = max_catch_up;
        let mut k = Kernel::new(4);
        let h = reg(&mut k, 3, config);
        let turn = k.trigger(h, Event::Timer, 2_010_000, model).expect("tick 0 is due");
        assert_eq!(k.finish(turn, Decision::Renew), Outcome::Continued);
        assert_eq!(k.next_due_us(h), Some(2_024_937), "tick 1 keeps its jittered due ({missed:?})");
        let ledger = k.tick_ledger(h).expect("tick ledger");
        assert_eq!(ledger.ticks_skipped, 0, "tick 1 is not skipped before its due ({missed:?})");
        assert_eq!(ledger.owed_pending, 0, "tick 1 is not owed before its due ({missed:?})");
        assert!(k.ready(2_010_000, |_| true).is_empty(), "no early catch-up round ({missed:?})");
    }
}

#[test]
fn catch_up_debt_respects_existing_owed_when_a_fresh_tick_fires() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::CatchUp, Some(1), 2));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);

    // At 350 ms the fresh 100 ms tick fires and leaves one owed opportunity.
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert_eq!(k.tick_ledger(h).unwrap().owed_pending, 1);

    // At 650 ms the fresh 400 ms tick can fire before the older debt. It must
    // not add another owed slot over max_catch_up=1 or remaining debt can grow
    // without bound across repeated late fresh ticks.
    let mut turns = k.ready(650 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(ledger.owed_pending, 1, "existing owed debt still consumes max_catch_up: {ledger:?}");
    k.finish(turns.pop().unwrap(), Decision::Renew);
}

#[test]
fn catch_up_to_skip_hot_edit_settles_owed_debt_and_keeps_checkpoint_restorable() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel, resume_restored_trigger};

    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::CatchUp, Some(1), 2));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert_eq!(k.tick_ledger(h).unwrap().owed_pending, 1);

    // schedule.missed is a hot edit. Switching to Skip must settle the old
    // CatchUp debt instead of leaving a runtime state that its own checkpoint
    // validation refuses to restore.
    let mut next = (*current(&k, h)).clone();
    next.schedule.missed = Missed::Skip;
    next.schedule.max_catch_up = None;
    k.replace_config(h, Arc::new(next), version(2), 350 * MS).unwrap();
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(ledger.owed_pending, 0, "hot switch to skip settles CatchUp debt");
    assert_eq!(ledger.ticks_skipped, 2, "the retired owed tick and the original skipped tick are accounted");
    assert_eq!(k.next_due_us(h), Some(400 * MS));

    let saved = export_kernel(&k).unwrap();
    let mut restored = Kernel::new(1);
    restore_kernel(&mut restored, &saved).expect("a legal hot edit must remain checkpoint-restorable");
    assert!(resume_restored_trigger(&mut restored, h));
    let ledger = restored.tick_ledger(h).unwrap();
    assert_eq!((ledger.owed_pending, ledger.ticks_skipped), (0, 2));
    assert_eq!(restored.next_due_us(h), Some(400 * MS));
}

#[test]
fn catch_up_to_coalesce_hot_edit_collapses_owed_debt_into_one_trailing_tick() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::CatchUp, Some(1), 2));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert_eq!(k.tick_ledger(h).unwrap().owed_pending, 1);

    let mut next = (*current(&k, h)).clone();
    next.schedule.missed = Missed::Coalesce;
    next.schedule.max_catch_up = None;
    k.replace_config(h, Arc::new(next), version(2), 350 * MS).unwrap();
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.owed_pending,
            ledger.ticks_coalesced,
            ledger.trailing_pending
        ),
        (0, 0, true),
        "the retired owed tick is the trailing pending opportunity, not coalesced"
    );
    assert_eq!(k.next_due_us(h), Some(200 * MS), "the newest owed opportunity becomes the one trailing tick");
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].opportunity_us(), 200 * MS);
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert_eq!(k.next_due_us(h), Some(400 * MS));
}

#[test]
fn catch_up_to_coalesce_hot_edit_keeps_ledger_and_single_latest_round() {
    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::CatchUp, Some(2), 2);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);

    // At 350 ms the fresh 100 ms tick starts and the two later ticks, 200 and
    // 300, become owed in addition to the one that just fired.
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    k.fail(turns.pop().unwrap());
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_skipped,
            ledger.owed_pending
        ),
        (4, 2, 0, 2),
        "baseline setup before the hot edit: {ledger:?}"
    );
    let owed_events = k.take_tick_events();
    assert_eq!(
        owed_events.len(),
        2,
        "both owed ticks were reported when recorded: {owed_events:?}"
    );
    assert!(owed_events.iter().all(|event| event.outcome == "owed"));

    // Switching to Coalesce retires both owed opportunities. The newest (300)
    // stays pending as the single trailing tick; only 200 is coalesced into it.
    let mut next = (*current(&k, h)).clone();
    next.schedule.missed = Missed::Coalesce;
    next.schedule.max_catch_up = None;
    k.replace_config(h, Arc::new(next), version(2), 350 * MS)
        .unwrap();
    let ledger = k.tick_ledger(h).unwrap();
    let accounted = ledger.fires
        + ledger.ticks_skipped
        + ledger.ticks_coalesced
        + u64::from(ledger.owed_pending)
        + u64::from(ledger.trailing_pending)
        + u64::from(ledger.current_pending);
    assert_eq!(
        ledger.opportunities, accounted,
        "each opportunity belongs to exactly one bucket after the hot edit: {ledger:?}"
    );
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_coalesced,
            ledger.owed_pending,
            ledger.trailing_pending
        ),
        (4, 2, 1, 0, true),
        "the latest owed tick remains the one trailing opportunity: {ledger:?}"
    );
    let switched = k.take_tick_events();
    assert_eq!(
        switched.len(),
        1,
        "the retired older tick is reported once as coalesced: {switched:?}"
    );
    assert_eq!(
        (
            switched[0].opportunity_us,
            switched[0].outcome,
            switched[0].merged_into
        ),
        (200 * MS, "coalesced", Some(300 * MS)),
        "the retained trailing tick is the merge target: {switched:?}"
    );

    // At 450 ms the nominal base (400) is due while the older trailing tick
    // (300) is still pending. Coalesce must start only the latest round at this
    // instant and account the superseded trailing tick as coalesced.
    let mut turns = k.ready(450 * MS, |_| true);
    assert_eq!(
        turns.len(),
        1,
        "at most one round per trigger at one instant"
    );
    assert_eq!(
        turns[0].opportunity_us(),
        400 * MS,
        "the latest opportunity supersedes the older trailing tick"
    );
    let started = k.take_tick_events();
    assert_eq!(
        started.len(),
        1,
        "the superseded trailing tick gets one coalesced receipt: {started:?}"
    );
    assert_eq!(
        (
            started[0].opportunity_us,
            started[0].outcome,
            started[0].merged_into
        ),
        (300 * MS, "coalesced", Some(400 * MS)),
        "the fresh 400 ms tick absorbs the older trailing tick: {started:?}"
    );
    assert_eq!(
        k.finish(turns.pop().unwrap(), Decision::Renew),
        Outcome::Continued
    );
    assert!(
        k.ready(450 * MS, |_| true).is_empty(),
        "the superseded trailing tick cannot start a second round at the same instant"
    );
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_coalesced,
            ledger.trailing_pending
        ),
        (5, 3, 2, false),
        "the fresh 400 ms tick fires and the 300 ms trailing tick is coalesced: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the ledger stays conserved after the latest round starts: {ledger:?}"
    );
}

#[test]
fn source_hot_edit_preserves_tick_ledger_and_settles_debt() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};

    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::CatchUp, Some(2), 2);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let t = k
        .trigger(h, Event::Timer, 350 * MS, model)
        .expect("the late tick starts");
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    let baseline = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            baseline.opportunities,
            baseline.fires,
            baseline.ticks_skipped,
            baseline.owed_pending
        ),
        (4, 1, 1, 2),
        "baseline: tick 0 fires, 100 and 200 are owed, 300 exceeds max_catch_up: {baseline:?}"
    );
    let observed = k.take_tick_events();
    assert_eq!(
        observed.len(),
        3,
        "two owed and one catch_up_limit receipt: {observed:?}"
    );

    // Clone the live config and change only the source period. The old owed
    // due instants belong to the old window; they must be skipped with
    // receipts while the cumulative ledger survives the rearm.
    let mut next = (*current(&k, h)).clone();
    next.source.period_ms = Some(200);
    k.replace_config(h, Arc::new(next), version(2), 400 * MS)
        .expect("a source period hot edit installs");
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_skipped,
            ledger.owed_pending,
            ledger.trailing_pending,
            ledger.current_pending,
        ),
        (4, 1, 3, 0, false, false),
        "the cumulative ledger survives the rearm and old owed debt is skipped: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "conservation holds across the source hot edit: {ledger:?}"
    );
    let receipts = k.take_tick_events();
    assert_eq!(
        receipts.len(),
        2,
        "each retired owed tick gets one receipt: {receipts:?}"
    );
    assert!(receipts.iter().all(|event| {
        event.outcome == "skipped"
            && event.reason == Some("config_changed")
            && event.at_us == 400 * MS
            && event.merged_into.is_none()
    }));
    assert_eq!(
        receipts
            .iter()
            .map(|event| event.opportunity_us)
            .collect::<Vec<_>>(),
        vec![100 * MS, 200 * MS],
        "receipts keep the original old-window due order"
    );
    // The new source re-arms its own phase: first_ms=0 anchors tick 0 at 0,
    // not the old window's 400 ms base.
    assert_eq!(k.next_due_us(h), Some(0));

    // The preserved ledger restores exactly; the old debt no longer exists.
    let saved = export_kernel(&k).expect("export after the source hot edit");
    let mut restored = Kernel::new(1);
    restore_kernel(&mut restored, &saved).expect("the preserved ledger must restore");
    assert_eq!(
        restored.tick_ledger(h).unwrap(),
        ledger,
        "cumulative counters and settled debt round-trip through checkpoint"
    );
}

#[test]
fn source_hot_edit_under_skip_preserves_ledger_and_empty_debt() {
    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::Skip, None, 1);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let t = k
        .trigger(h, Event::Timer, 350 * MS, model)
        .expect("the late tick starts");
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    let before = k.tick_ledger(h).unwrap();
    assert_eq!(
        (before.opportunities, before.fires, before.ticks_skipped),
        (4, 1, 3),
        "baseline skip ledger: {before:?}"
    );
    k.take_tick_events();

    let mut next = (*current(&k, h)).clone();
    next.source.first_ms = None;
    next.source.period_ms = Some(250);
    k.replace_config(h, Arc::new(next), version(2), 400 * MS)
        .expect("a source period hot edit installs under Skip");
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_skipped,
            ledger.owed_pending
        ),
        (4, 1, 3, 0),
        "Skip keeps its cumulative counts and has no pending debt to settle: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the Skip ledger stays conserved across the rearm: {ledger:?}"
    );
    assert!(
        k.take_tick_events().is_empty(),
        "an empty pending set emits no settlement receipts"
    );
    assert_eq!(
        k.next_due_us(h),
        Some(650 * MS),
        "the new source re-arms one 250 ms period after the edit at 400 ms"
    );

    // The new source continues the same cumulative ledger.
    let t = k
        .trigger(h, Event::Timer, 650 * MS, model)
        .expect("the new 250 ms tick fires");
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (ledger.opportunities, ledger.fires, ledger.ticks_skipped),
        (5, 2, 3),
        "after the rearm the next fresh tick counts once: {ledger:?}"
    );
}

#[test]
fn source_hot_edit_under_coalesce_settles_trailing_with_receipt() {
    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::Coalesce, None, 1);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let tick0 = k.trigger(h, Event::Timer, 0, model).expect("tick 0 starts");
    // The 100 ms tick is blocked by the single in-flight leader and becomes
    // the one trailing opportunity.
    assert!(k.ready(100 * MS, |_| true).is_empty());
    let before = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            before.opportunities,
            before.fires,
            before.ticks_coalesced,
            before.trailing_pending
        ),
        (2, 1, 0, true),
        "baseline Coalesce ledger: {before:?}"
    );
    assert!(k.take_tick_events().is_empty());

    // A source rearm resets base/tick, so the old trailing opportunity cannot
    // silently vanish with arm: Coalesce settles it into the new first due.
    let mut next = (*current(&k, h)).clone();
    next.source.first_ms = None;
    next.source.period_ms = Some(250);
    k.replace_config(h, Arc::new(next), version(2), 100 * MS)
        .expect("a source period hot edit installs under Coalesce");
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_coalesced,
            ledger.trailing_pending,
            ledger.current_pending
        ),
        (2, 1, 1, false, false),
        "the old trailing tick is coalesced once and cumulative counts survive: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the Coalesce ledger stays conserved: {ledger:?}"
    );
    let receipts = k.take_tick_events();
    assert_eq!(
        receipts.len(),
        1,
        "the retired trailing tick gets one coalesced receipt: {receipts:?}"
    );
    assert_eq!(
        (
            receipts[0].opportunity_us,
            receipts[0].outcome,
            receipts[0].reason,
            receipts[0].merged_into,
            receipts[0].at_us
        ),
        (
            100 * MS,
            "coalesced",
            Some("config_changed"),
            Some(350 * MS),
            100 * MS
        ),
        "the retired trailing merges into the new source's first due: {receipts:?}"
    );
    assert_eq!(
        k.next_due_us(h),
        Some(350 * MS),
        "the new source re-arms one 250 ms period after the edit at 100 ms"
    );
    k.fail(tick0);
    let mut turns = k.ready(350 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].opportunity_us(), 350 * MS);
    k.finish(turns.pop().unwrap(), Decision::Renew);
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (ledger.opportunities, ledger.fires, ledger.ticks_coalesced),
        (3, 2, 1),
        "the new schedule continues the cumulative ledger: {ledger:?}"
    );
}

#[test]
fn source_hot_edit_after_admission_refusal_settles_pending_tick() {
    let mut k = one_slot_kernel();
    let mut config = periodic(1_010, 120_000);
    config.limits.max_fires = Some(10);
    let a = reg(&mut k, 0, config.clone());
    let b = reg(&mut k, 1, config);
    let turns = k.ready(1_010 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), a);
    let ledger = k.tick_ledger(b).expect("tick ledger");
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_admission_refused,
            ledger.current_pending,
            ledger.ticks_skipped
        ),
        (1, 0, 1, true, 0),
        "the refused round keeps its due tick pending: {ledger:?}"
    );
    k.take_tick_events();

    let mut next = (*current(&k, b)).clone();
    next.source.first_ms = None;
    next.source.period_ms = Some(60_000);
    k.replace_config(b, Arc::new(next), version(2), 1_010 * MS)
        .expect("a source hot edit installs while the slot is blocked by another Trigger");
    let ledger = k.tick_ledger(b).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_admission_refused,
            ledger.ticks_skipped,
            ledger.current_pending
        ),
        (1, 0, 1, 1, false),
        "the pending due tick is skipped once and admission_refused survives: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the ledger is conserved after settling the pending current tick: {ledger:?}"
    );
    let receipts = k.take_tick_events();
    assert_eq!(
        receipts.len(),
        1,
        "the retired current tick gets one receipt: {receipts:?}"
    );
    assert_eq!(
        (
            receipts[0].opportunity_us,
            receipts[0].outcome,
            receipts[0].reason
        ),
        (1_010 * MS, "skipped", Some("config_changed"))
    );
    assert_eq!(k.next_due_us(b), Some(61_010 * MS));
    k.finish(turns.into_iter().next().unwrap(), Decision::Renew);
}

#[test]
fn source_hot_edit_settles_large_catch_up_debt_within_the_receipt_bound() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};

    const LIMIT: u32 = 65_536;
    let mut k = Kernel::new(1);
    let mut config = periodic(0, 1);
    config.schedule.missed = Missed::CatchUp;
    config.schedule.max_catch_up = Some(LIMIT);
    let h = reg(&mut k, 0, config);
    let late = u64::from(LIMIT) * MS;
    let t = k
        .trigger(h, Event::Timer, late, model)
        .expect("the late tick fires");
    k.fail(t);
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.owed_pending,
            ledger.ticks_skipped
        ),
        (65_537, 1, LIMIT, 0),
        "baseline maximum catch-up debt: {ledger:?}"
    );
    k.take_tick_events();

    let mut next = (*current(&k, h)).clone();
    next.source.period_ms = Some(2);
    next.source.first_ms = None;
    k.replace_config(h, Arc::new(next), version(2), late)
        .expect("the source hot edit installs");
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.owed_pending,
            ledger.ticks_skipped,
            ledger.trailing_pending
        ),
        (65_537, 1, 0, u64::from(LIMIT), false),
        "all retired debt moves to skipped without losing the cumulative counts: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the maximum-debt ledger stays conserved within format limits: {ledger:?}"
    );
    let receipts = k.take_tick_events();
    assert_eq!(
        receipts.len(),
        128,
        "one settlement emits at most 128 receipts: {}",
        receipts.len()
    );
    assert!(receipts.iter().all(|event| {
        event.outcome == "skipped" && event.reason == Some("config_changed") && event.at_us == late
    }));
    assert_eq!(
        (receipts[0].opportunity_us, receipts[127].opportunity_us),
        (MS, 128 * MS),
        "the bounded observation is the deterministic prefix in original due order"
    );
    assert_eq!(k.next_due_us(h), Some(late + 2 * MS));
    let saved = export_kernel(&k).expect("export after settling maximum debt");
    let mut restored = Kernel::new(1);
    restore_kernel(&mut restored, &saved).expect("the settled ledger must restore");
    assert_eq!(restored.tick_ledger(h).unwrap(), ledger);
}

#[test]
fn source_hot_edit_preserves_event_ledger_and_drops_pending_offer() {
    let mut k = Kernel::new(1);
    let mut config = signal("tick");
    config.schedule.max_inflight = Some(1);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let tick = Event::Signal {
        name: "tick".to_string(),
    };
    let first = k
        .deliver_with(tick.clone(), None, 10 * MS, |_| true)
        .expect("broadcast delivery");
    assert_eq!(first.len(), 1, "the first signal starts a round");
    let first = first.into_iter().next().unwrap();
    assert!(
        k.deliver_with(tick, None, 20 * MS, |_| panic!(
            "a capped signal must not admit"
        ))
        .unwrap()
        .is_empty()
    );
    let before = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            before.offered,
            before.admitted,
            before.merged,
            before.dropped,
            before.pending
        ),
        (2, 1, 0, 0, 1),
        "baseline event ledger: {before:?}"
    );
    k.take_event_notices();

    let mut next = (*current(&k, h)).clone();
    next.source.signal = Some(SignalSpec {
        name: "other".to_string(),
    });
    k.replace_config(h, Arc::new(next), version(2), 30 * MS)
        .expect("a signal name hot edit installs");
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 1, 0),
        "the dropped pending offer is the only new outcome and cumulative event history survives the rearm: {ledger:?}"
    );
    assert_eq!(
        ledger.offered,
        ledger.admitted + ledger.merged + ledger.dropped + u64::from(ledger.pending),
        "event ledger conservation after the source hot edit: {ledger:?}"
    );
    let notices = k.take_event_notices();
    assert_eq!(
        notices.len(),
        1,
        "the config edit drops the pending offer visibly: {notices:?}"
    );
    assert_eq!(
        (
            notices[0].outcome,
            notices[0].reason,
            notices[0].opportunity_us
        ),
        ("dropped", Some("config_changed"), 20 * MS)
    );
    k.fail(first);
}

#[test]
fn source_kind_hot_edit_keeps_periodic_tick_ledger_separate_from_signal_fires() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, periodic(0, 100));
    let timer = k
        .trigger(h, Event::Timer, 0, model)
        .expect("the periodic source fires once");
    k.finish(timer, Decision::Renew);

    let before = k.tick_ledger(h).expect("periodic ledger");
    assert_eq!((before.opportunities, before.fires), (1, 1));

    let mut next = (*current(&k, h)).clone();
    next.source.kind = SourceKind::Signal;
    next.source.at_ms = None;
    next.source.first_ms = None;
    next.source.period_ms = None;
    next.source.jitter_ms = None;
    next.source.signal = Some(SignalSpec {
        name: "tick".to_string(),
    });
    next.limits.budget.rpm_class = RpmClass::Shared;
    k.replace_config(h, Arc::new(next), version(2), 10 * MS)
        .expect("periodic to signal source edit installs");

    let signal = k
        .trigger(
            h,
            Event::Signal {
                name: "tick".to_string(),
            },
            20 * MS,
            model,
        )
        .expect("the signal source fires once");
    k.finish(signal, Decision::Renew);

    let after = k.tick_ledger(h).expect("ledger after source edit");
    assert_eq!(after.opportunities, 1);
    assert_eq!(
        after.fires, 1,
        "signal fires do not inflate the periodic tick ledger: {after:?}"
    );
    assert_eq!(after.opportunities, after.fires);
}

#[test]
fn coalesce_fresh_due_absorbs_existing_trailing() {
    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::Coalesce, None, 1);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let tick0 = k.trigger(h, Event::Timer, 0, model).unwrap();

    // The 100 ms tick is blocked by the single in-flight leader and leaves a
    // trailing opportunity. Tick 0 remains in flight until after this pass.
    assert!(k.ready(100 * MS, |_| true).is_empty());
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_coalesced,
            ledger.trailing_pending
        ),
        (2, 1, 0, true),
        "the blocked 100 ms tick is the single trailing opportunity: {ledger:?}"
    );
    assert_eq!(k.next_due_us(h), Some(100 * MS));

    k.finish(tick0, Decision::Renew);
    let mut turns = k.ready(250 * MS, |_| true);
    assert_eq!(turns.len(), 1, "the fresh 200 ms tick starts once");
    assert_eq!(
        turns[0].opportunity_us(),
        200 * MS,
        "the latest fresh due supersedes the older trailing tick"
    );
    assert_eq!(
        k.finish(turns.pop().unwrap(), Decision::Renew),
        Outcome::Continued
    );
    assert!(
        k.ready(250 * MS, |_| true).is_empty(),
        "the absorbed 100 ms trailing tick cannot start a second round at the same instant"
    );
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_coalesced,
            ledger.trailing_pending
        ),
        (3, 2, 1, false),
        "the fresh 200 ms tick fires and the 100 ms trailing tick is coalesced: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the ledger stays conserved across the fresh absorption: {ledger:?}"
    );
    let absorbed = k.take_tick_events();
    assert_eq!(
        absorbed.len(),
        1,
        "the superseded trailing tick gets one coalesced receipt: {absorbed:?}"
    );
    assert_eq!(
        (
            absorbed[0].opportunity_us,
            absorbed[0].outcome,
            absorbed[0].merged_into
        ),
        (100 * MS, "coalesced", Some(200 * MS)),
        "the fresh 200 ms tick absorbs the older 100 ms trailing tick: {absorbed:?}"
    );
}

#[test]
fn inflight_ceiling_stops_emission_without_queueing() {
    // 10 Hz with rounds that take 300 ms: three rounds are in flight when the
    // next slot arrives, four right after it starts.
    let mut k = Kernel::new(1);
    let mut c = periodic(0, 100);
    // Independent sibling concurrency path: follow=true is a single leader.
    c.context.follow = false;
    assert_eq!(c.effective_max_inflight(), 4);
    let h = reg(&mut k, 0, c);
    let mut live: Vec<(u64, hyperreactor_kernel::Turn)> = Vec::new();
    let mut peak = 0;
    for step in 0..=10 {
        let at = step * 100 * MS;
        let before = k.state(h).unwrap().inflight();
        let mut turns = k.ready(at, |_| true);
        assert_eq!(turns.len(), 1, "at {at} us");
        assert!(before <= 3, "at {at} us: {before} rounds were in flight");
        peak = peak.max(k.state(h).unwrap().inflight());
        live.extend(turns.drain(..).map(|t| (at + 300 * MS, t)));
        // Rounds that started 300 ms ago return after the pass.
        let (done, running): (Vec<_>, Vec<_>) = live.drain(..).partition(|(end, _)| *end <= at);
        live = running;
        for (_, t) in done {
            k.fail(t);
        }
    }
    assert_eq!(peak, 4);
    for (_, t) in live {
        k.fail(t);
    }

    // Rounds that outlast four slots: the fifth slot finds the ceiling reached,
    // starts nothing and is not queued.
    let mut k = Kernel::new(1);
    let mut sibling = periodic(0, 100);
    sibling.context.follow = false;
    let h = reg(&mut k, 0, sibling);
    let mut rounds = Vec::new();
    for (at, expected) in [(0, 1), (100, 1), (200, 1), (300, 1), (400, 0)] {
        let turns = k.ready(at * MS, |_| true);
        assert_eq!(turns.len(), expected, "at {at} ms");
        rounds.extend(turns);
    }
    assert_eq!(k.state(h).unwrap().inflight(), 4);
    assert_eq!(k.next_due_us(h), Some(500 * MS));
    // A round that ends first leaves three in flight; the consumed slot does not
    // come back, the next one starts.
    k.fail(rounds.remove(0));
    assert_eq!(k.state(h).unwrap().inflight(), 3);
    assert!(k.ready(400 * MS, |_| true).is_empty());
    let mut more = k.ready(500 * MS, |_| true);
    assert_eq!(more.len(), 1);
    assert_eq!(k.state(h).unwrap().inflight(), 4);
    for t in rounds.into_iter().chain(more.drain(..)) {
        k.fail(t);
    }

    let mut k = Kernel::new(1);
    let mut c = periodic(0, 100);
    c.schedule.max_inflight = Some(2);
    c.context.follow = false;
    let h = reg(&mut k, 0, c);
    assert_eq!(k.ready(0, |_| true).len(), 1);
    assert_eq!(k.ready(100 * MS, |_| true).len(), 1);
    assert!(k.ready(200 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().inflight(), 2);
}

#[test]
fn higher_priority_fires_first_then_earlier_due_time() {
    let mut k = Kernel::new(3);
    let mut a = periodic(100, 100);
    a.schedule.priority = 1;
    let mut b = periodic(100, 100);
    b.schedule.priority = 5;
    let mut c = periodic(50, 100);
    c.schedule.priority = 5;
    let (a, b, c) = (reg(&mut k, 0, a), reg(&mut k, 1, b), reg(&mut k, 2, c));
    let turns = k.ready(100 * MS, |_| true);
    let order: Vec<Handle> = turns.iter().map(|t| t.source()).collect();
    assert_eq!(order, vec![c, b, a]);
    for t in turns {
        k.fail(t);
    }
}

#[test]
fn pre_roll_deadline_is_the_due_time_minus_the_largest_pre_roll() {
    let mut k = Kernel::new(2);
    let mut c = periodic(1_000, 1_000);
    c.limits.max_fires = None;
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Image,
        source: Some("feed:2".to_string()),
        preroll_ms: 200,
        ..Default::default()
    }];
    c.capture.feeds = vec![FeedSpec {
        id: 2,
        window: FeedWindow {
            preroll_ms: Some(300),
            fps: Some(10.0),
            ..Default::default()
        },
        ..Default::default()
    }];
    let h = reg(&mut k, 0, c);
    assert_eq!(k.next_due_us(h), Some(1_000 * MS));
    assert_eq!(k.next_pre_roll_us(h), Some(700 * MS));
    let t = k.trigger(h, Event::Timer, 1_000 * MS, model).unwrap();
    k.finish(t, Decision::Renew);
    assert_eq!(k.next_pre_roll_us(h), Some(1_700 * MS));
    // No timer or no pre-roll: no pre-roll event.
    let event_driven = reg(&mut k, 1, external("bridge"));
    assert_eq!(k.next_pre_roll_us(event_driven), None);
    let mut plain = periodic(1_000, 1_000);
    plain.limits.max_fires = None;
    let mut k = Kernel::new(1);
    let plain = reg(&mut k, 0, plain);
    assert_eq!(k.next_pre_roll_us(plain), None);
}

#[test]
fn pause_keeps_phase_and_quota_and_resume_restores_them() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, periodic(100, 100));
    let paused = enabled(&current(&k, h), false);
    k.replace_config(h, Arc::new(paused), version(2), 50 * MS).unwrap();
    assert_eq!(k.state(h).unwrap().status(), Status::Paused);
    assert_eq!(k.next_due_us(h), None);
    assert!(k.ready(150 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().fires(), 0);
    let resumed = enabled(&current(&k, h), true);
    k.replace_config(h, Arc::new(resumed), version(3), 160 * MS).unwrap();
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.next_due_us(h), Some(100 * MS));
    let mut turns = k.ready(160 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    k.finish(turns.pop().unwrap(), Decision::Renew);
    assert_eq!(k.next_due_us(h), Some(200 * MS));
    assert_eq!(
        kinds(&k.drain_events()),
        vec![
            ConfigEventKind::Created,
            ConfigEventKind::Paused,
            ConfigEventKind::Resumed
        ]
    );
}

#[test]
fn exhausted_ends_the_instance_when_its_last_round_returns() {
    let mut k = Kernel::new(2);
    let mut c = periodic(0, 100);
    c.limits.max_fires = Some(2);
    let h = reg(&mut k, 0, c);
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    let t = k.trigger(h, Event::Timer, 100 * MS, model).unwrap();
    // No round is left: the instance ends, whatever the round decided.
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    let s = k.state(h).unwrap();
    assert_eq!(s.status(), Status::Exhausted);
    assert_eq!(s.fires(), 2);
    assert_eq!(s.remaining_fires(), Some(0));
    assert_eq!(s.inflight(), 0);
    assert_eq!(k.next_due_us(h), None);
    let events = k.drain_events();
    assert_eq!(
        kinds(&events),
        vec![ConfigEventKind::Created, ConfigEventKind::Exhausted]
    );
    assert_eq!(events[1].by, Actor::System);
    assert!(k.drain_events().is_empty());

    // A one-shot source is exhausted by its single round.
    let h = reg(&mut k, 1, once(0));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Silent), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(0));
}

#[test]
fn pending_confirmation_never_outlives_a_spent_edit_while_older_turns_drain() {
    for park in [false, true] {
        let mut k = Kernel::new(1);
        let mut c = periodic(0, 100);
        c.context.follow = false;
        let h = reg(&mut k, 0, c);
        let old = k.trigger(h, Event::Timer, 0, model).unwrap();
        let new = k.trigger(h, Event::Timer, 100 * MS, model).unwrap();
        assert_eq!(k.finish(new, Decision::Silent), Outcome::ScheduleGrace);
        let mut next = (*current(&k, h)).clone();
        if park {
            next.input.tools.core = !next.input.tools.core;
            next.limits.max_fires = Some(2);
        } else {
            next.lifecycle.renew_mode = RenewMode::Once;
        }
        k.replace_config(h, Arc::new(next), version(2), 101 * MS)
            .unwrap();
        let state = k.state(h).unwrap();
        assert_eq!(state.inflight(), 1);
        if park {
            assert_eq!(state.status(), Status::Draining);
            assert_eq!(state.version(), version(1));
        } else {
            assert_eq!(state.version(), version(2));
        }
        assert!(
            k.ready(102 * MS, |_| panic!("cannot admit another round"))
                .is_empty()
        );
        assert!(k.trigger(h, Event::Grace, 103 * MS, model).is_none());
        assert_eq!(k.finish(old, Decision::Renew), Outcome::Stale);
        assert_eq!(k.live_instances(), 0);
        let mut expected = vec![ConfigEventKind::Created, ConfigEventKind::Edited];
        if park {
            let state = k.state(h).unwrap();
            assert_eq!(state.status(), Status::Exhausted);
            assert_eq!(state.version(), version(2));
            expected.push(ConfigEventKind::Exhausted);
        } else {
            assert!(k.state(h).is_none());
        }
        assert_eq!(kinds(&k.drain_events()), expected);
        assert!(k.drain_events().is_empty());
    }
}

#[test]
fn a_spent_edit_releases_an_idle_slot_but_preserves_a_fire_only_stop() {
    for stopped in [false, true] {
        let mut k = Kernel::new(1);
        let h = reg(&mut k, 0, periodic(0, 100));
        let turn = k.trigger(h, Event::Timer, 0, model).unwrap();
        assert_eq!(k.finish(turn, Decision::Renew), Outcome::Continued);
        if stopped {
            assert!(k.stop_firing(h));
        }
        let mut next = (*current(&k, h)).clone();
        next.limits.max_fires = Some(1);
        k.replace_config(h, Arc::new(next), version(2), MS).unwrap();
        if stopped {
            assert!(k.is_stopped(h));
            assert_eq!(k.live_instances(), 1);
            assert_eq!(
                kinds(&k.drain_events()),
                vec![ConfigEventKind::Created, ConfigEventKind::Edited]
            );
        } else {
            assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
            let replacement = k
                .register_config(
                    0,
                    Ring::Reactor,
                    Rights::ALL,
                    Arc::new(external("next")),
                    2 * MS,
                )
                .unwrap();
            assert_ne!(replacement, h);
            let events = k.drain_events();
            assert_eq!(
                kinds(&events),
                vec![
                    ConfigEventKind::Created,
                    ConfigEventKind::Edited,
                    ConfigEventKind::Exhausted,
                    ConfigEventKind::Created
                ]
            );
            assert_eq!(events[2].version, version(2));
            assert_eq!(events[2].at_us, MS);
        }
    }
}

#[test]
fn expiry_drains_inflight_rounds_then_reports_expired() {
    let mut k = Kernel::new(2);
    let mut c = external("bridge");
    c.limits.expires_at_us = Some(500 * MS);
    let h = reg(&mut k, 0, c);
    let t = k.trigger(h, Event::ExternalChannel { channel: "bridge".into() }, 10 * MS, model)
        .unwrap();
    k.expire(500 * MS);
    assert_eq!(k.state(h).unwrap().status(), Status::Draining);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Expired);
    let events = k.drain_events();
    assert_eq!(
        kinds(&events),
        vec![ConfigEventKind::Created, ConfigEventKind::Expired]
    );
    assert_eq!(events[1].at_us, 500 * MS);
    assert_eq!(events[1].by, Actor::System);

    // A timer slot at or after expiry never becomes due.
    let mut c = periodic(600, 100);
    c.limits.expires_at_us = Some(500 * MS);
    assert_eq!(
        k.register_config(1, Ring::Reactor, Rights::ALL, Arc::new(c), 0),
        Err(RegisterError::NeverFires)
    );
}

#[test]
fn revoking_fire_reports_revoked_with_the_actor() {
    let mut k = Kernel::new(2);
    let h = reg(&mut k, 0, external("bridge"));
    let caller = k
        .trigger(h, Event::ExternalChannel { channel: "bridge".into() }, 0, model)
        .unwrap();
    let victim = reg(&mut k, 1, signal("tick"));
    assert!(k.revoke(Some(&caller), victim, Rights::FIRE, |_, _, _| true));
    assert_eq!(k.state(victim).unwrap().status(), Status::Revoked);
    assert!(k.trigger(victim, Event::Signal { name: "tick".into() }, 1, model).is_none());
    let events = k.drain_events();
    assert_eq!(
        kinds(&events),
        vec![ConfigEventKind::Created, ConfigEventKind::Created, ConfigEventKind::Revoked]
    );
    assert_eq!(events[2].by, Actor::Trigger("T1".to_string()));
    k.fail(caller);

    // The trusted host is the actor of its own revocation.
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, external("bridge"));
    assert!(k.revoke(None, h, Rights::FIRE, |_, _, _| true));
    let events = k.drain_events();
    assert_eq!(kinds(&events), vec![ConfigEventKind::Created, ConfigEventKind::Revoked]);
    assert_eq!(events[1].by, Actor::Host);
}

#[test]
fn hot_edit_reaches_the_next_round_and_not_the_inflight_one() {
    let mut k = Kernel::new(1);
    let mut base = periodic(0, 100);
    // Hot edit overlap is the explicit follow=false sibling path.
    base.context.follow = false;
    let h = reg(&mut k, 0, text(&base, "old"));
    let old = k.trigger(h, Event::Timer, 0, model).unwrap();
    let before = current(&k, h);
    let next = text(&before, "new");
    k.replace_config(h, Arc::new(next), version(2), 10 * MS).unwrap();
    // Effective at once for later rounds; the in-flight round keeps its snapshot.
    assert_eq!(k.config(h).unwrap().input.blocks[0].text, "new");
    assert_eq!(old.config().unwrap().input.blocks[0].text, "old");
    assert!(!Arc::ptr_eq(old.config().unwrap(), k.config(h).unwrap()));
    let new = k.trigger(h, Event::Timer, 100 * MS, model).unwrap();
    assert_eq!(new.config().unwrap().input.blocks[0].text, "new");
    assert!(Arc::ptr_eq(new.config().unwrap(), k.config(h).unwrap()));
    let s = k.state(h).unwrap();
    assert_eq!(s.version(), version(2));
    assert_eq!(s.inflight(), 2);
    k.fail(old);
    k.fail(new);
}

#[test]
fn drain_edit_takes_effect_only_after_the_inflight_rounds_drain() {
    let mut k = Kernel::new(1);
    install(&mut k);
    let h = reg(&mut k, 0, periodic(0, 100));
    let old = k.trigger(h, Event::Timer, 0, model).unwrap();
    let before = current(&k, h);
    let next = to_function((*before).clone());
    k.replace_config(h, Arc::new(next), version(2), 10 * MS).unwrap();
    // Parked: the old configuration stays effective and no new round starts.
    assert_eq!(k.state(h).unwrap().status(), Status::Draining);
    assert!(Arc::ptr_eq(k.config(h).unwrap(), &before));
    assert_eq!(k.next_due_us(h), None);
    assert!(k.ready(100 * MS, |_| true).is_empty());
    assert!(k.trigger(h, Event::Timer, 100 * MS, model).is_none());
    // No event before the replacement takes effect.
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Created]);
    assert_eq!(old.target(), Target::Llm);
    assert_eq!(k.finish(old, Decision::Renew), Outcome::Continued);
    // Drained: the new configuration is effective and reported.
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.state(h).unwrap().version(), version(2));
    assert_eq!(k.config(h).unwrap().target.kind, TargetKind::Program);
    assert_eq!(k.target(h), k.resolve(17, "predict"));
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Edited]);
    assert!(k.trigger(h, Event::Timer, 100 * MS, model).is_some());
}

#[test]
fn drain_edit_without_inflight_rounds_is_immediate_and_latest_version_wins() {
    let mut k = Kernel::new(1);
    install(&mut k);
    let h = reg(&mut k, 0, periodic(0, 100));
    let first = k.trigger(h, Event::Timer, 0, model).unwrap();
    let before = current(&k, h);
    k.replace_config(h, Arc::new(to_kernel((*before).clone())), version(2), 10 * MS)
        .unwrap();
    // A second parked replacement must follow the parked version, not the effective one.
    assert_eq!(
        k.replace_config(h, Arc::new(to_function((*before).clone())), version(2), 11 * MS),
        Err(ReplaceError::Version {
            current: version(2),
            given: version(2)
        })
    );
    k.replace_config(h, Arc::new(to_function((*before).clone())), version(3), 12 * MS)
        .unwrap();
    k.fail(first);
    assert_eq!(k.state(h).unwrap().version(), version(3));
    assert_eq!(k.target(h), k.resolve(17, "predict"));
    // The event describes what actually changed.
    let events = k.drain_events();
    assert_eq!(kinds(&events), vec![ConfigEventKind::Created, ConfigEventKind::Edited]);
    assert_eq!(events[1].version, version(3));
    assert_eq!(events[1].after.as_ref().unwrap().target.kind, TargetKind::Program);

    // With nothing in flight a drain edit is effective at once.
    let mut k = Kernel::new(1);
    install(&mut k);
    let h = reg(&mut k, 0, periodic(0, 100));
    let before = current(&k, h);
    k.replace_config(h, Arc::new(to_kernel((*before).clone())), version(2), 10 * MS).unwrap();
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.target(h), Some(Target::Kernel(Builtin::Click)));
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Created, ConfigEventKind::Edited]);
}

#[test]
fn replace_refuses_a_stale_version_and_keeps_the_configuration() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, text(&periodic(0, 100), "old"));
    let before = current(&k, h);
    assert_eq!(
        k.replace_config(h, Arc::new(text(&before, "new")), version(1), 10 * MS),
        Err(ReplaceError::Version {
            current: version(1),
            given: version(1)
        })
    );
    assert!(Arc::ptr_eq(k.config(h).unwrap(), &before));
    assert!(k.drain_events().iter().all(|e| e.kind == ConfigEventKind::Created));
    k.replace_config(h, Arc::new(text(&before, "new")), version(2), 20 * MS).unwrap();
    assert_eq!(
        k.replace_config(h, Arc::new(text(&current(&k, h), "third")), version(2), 30 * MS),
        Err(ReplaceError::Version {
            current: version(2),
            given: version(2)
        })
    );
    assert_eq!(k.config(h).unwrap().input.blocks[0].text, "new");
}

#[test]
fn replace_refuses_fields_outside_hot_and_drain() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, periodic(0, 100));
    let before = current(&k, h);

    let mut ring = (*before).clone();
    ring.identity.ring = hyperreactor_kernel::contract::config::Ring::System;
    assert!(matches!(
        k.replace_config(h, Arc::new(ring), version(2), 10 * MS),
        Err(ReplaceError::NotEditable { class, .. }) if class == hyperreactor_kernel::contract::ChangeClass::NewGeneration
    ));
    let mut grace = (*before).clone();
    grace.lifecycle.grace = true;
    assert!(matches!(
        k.replace_config(h, Arc::new(grace), version(2), 10 * MS),
        Err(ReplaceError::NotEditable { class, .. }) if class == hyperreactor_kernel::contract::ChangeClass::Immutable
    ));
    let mut owner = (*before).clone();
    owner.identity.owner = "someone".to_string();
    assert!(matches!(
        k.replace_config(h, Arc::new(owner), version(2), 10 * MS),
        Err(ReplaceError::NotEditable { .. })
    ));
    let mut broken = (*before).clone();
    broken.source.period_ms = Some(0);
    assert!(matches!(
        k.replace_config(h, Arc::new(broken), version(2), 10 * MS),
        Err(ReplaceError::Invalid(_))
    ));
    assert!(Arc::ptr_eq(k.config(h).unwrap(), &before));
    assert_eq!(k.state(h).unwrap().version(), version(1));
    // The runtime-assigned id is not an edit: it is restored before the
    // difference is taken, and a configuration that differs only in the id is
    // no change at all.
    let mut blank = (*before).clone();
    blank.identity.id = String::new();
    assert_eq!(
        k.replace_config(h, Arc::new(blank.clone()), version(2), 10 * MS),
        Err(ReplaceError::NoChange)
    );
    blank.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "kept".to_string(),
        ..Default::default()
    }];
    k.replace_config(h, Arc::new(blank), version(2), 10 * MS).unwrap();
    assert_eq!(k.config(h).unwrap().identity.id, "T1");
    assert_eq!(k.config(h).unwrap().input.blocks[0].text, "kept");
}

fn limited(capacity: usize, base_rpm: usize) -> Kernel {
    Kernel::with_limits(
        capacity,
        Limits {
            base_rpm,
            hard_rpm: base_rpm,
            concurrency: 8,
            voice_rpm: 0,
            voice_slots: 0,
        },
    )
    .unwrap()
}

#[test]
fn replace_runs_admission_again_for_budget_changes_only() {
    let mut k = limited(3, 100);
    let mut slow = periodic(0, 2_000);
    slow.limits.max_fires = None;
    let a = reg(&mut k, 0, slow);
    let mut mid = periodic(0, 1_000);
    mid.limits.max_fires = None;
    let b = reg(&mut k, 1, mid);
    assert_eq!(k.drain_events().len(), 2);

    // 60 + 60 rounds per minute exceed the 100 left after the other instance.
    let before = current(&k, a);
    let mut faster = (*before).clone();
    faster.source.period_ms = Some(1_000);
    assert_eq!(
        k.replace_config(a, Arc::new(faster), version(2), 10 * MS),
        Err(ReplaceError::Admission)
    );
    assert!(Arc::ptr_eq(k.config(a).unwrap(), &before));
    assert_eq!(k.state(a).unwrap().version(), version(1));

    // A text edit has no budget impact and is not admitted again.
    k.replace_config(a, Arc::new(text(&before, "hello")), version(2), 20 * MS).unwrap();
    assert_eq!(k.config(a).unwrap().input.blocks[0].text, "hello");

    // A slower period frees quota: the instance's own load is replaced, not added.
    let mut slower = (*current(&k, b)).clone();
    slower.source.period_ms = Some(4_000);
    k.replace_config(b, Arc::new(slower), version(2), 30 * MS).unwrap();
    assert_eq!(k.config(b).unwrap().source.period_ms, Some(4_000));
    assert_eq!(k.drain_events().len(), 2);

    // Registration is admitted too.
    let mut hog = periodic(0, 1_000);
    hog.limits.max_fires = None;
    assert_eq!(
        k.register_config(2, Ring::Reactor, Rights::ALL, Arc::new(hog), 40 * MS),
        Err(RegisterError::Admission)
    );
    assert!(k.drain_events().is_empty());
}

#[test]
fn registration_failures_name_the_reason_and_take_no_slot() {
    let mut k = Kernel::new(2);
    install(&mut k);
    // Program 18 exports an entry that grants less than the trigger asks for;
    // program 19 itself grants less.
    assert!(k.install_program(
        18,
        programs::Limits {
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 1.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    assert!(
        k.export(
            18,
            "predict",
            Entry {
                access: Access::Concurrent(1.try_into().unwrap()),
                default: programs::Policy::Ordered,
                rights: Rights::FIRE | Rights::RUN,
            },
        )
        .is_some()
    );
    assert!(k.install_program(
        19,
        programs::Limits {
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 1.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::FIRE | Rights::RUN,
        }
    ));
    assert!(
        k.export(
            19,
            "predict",
            Entry {
                access: Access::Concurrent(1.try_into().unwrap()),
                default: programs::Policy::Ordered,
                rights: Rights::FIRE | Rights::RUN,
            },
        )
        .is_some()
    );
    let narrow = |program: u64, function: &str| {
        let mut c = to_function(external("bridge"));
        let p = c.target.program.as_mut().unwrap();
        p.id = program;
        p.function = function.to_string();
        c
    };
    let ok = |k: &mut Kernel, slot: usize, c: TriggerConfig| {
        k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
    };
    assert!(matches!(ok(&mut k, 0, base()), Err(RegisterError::Invalid(_))));
    let mut missing = to_function(external("bridge"));
    missing.target.program.as_mut().unwrap().id = 99;
    assert_eq!(
        ok(&mut k, 0, missing),
        Err(RegisterError::Target(TargetError::ProgramNotInstalled(99)))
    );
    let mut no_entry = to_function(external("bridge"));
    no_entry.target.program.as_mut().unwrap().function = "absent".to_string();
    assert_eq!(
        ok(&mut k, 0, no_entry),
        Err(RegisterError::Target(TargetError::EntryNotFound {
            program: 17,
            function: "absent".to_string()
        }))
    );
    let mut parallel = to_function(external("bridge"));
    parallel.target.program.as_mut().unwrap().function = "reset".to_string();
    parallel.target.policy = Policy::Parallel;
    assert_eq!(
        ok(&mut k, 0, parallel),
        Err(RegisterError::Target(TargetError::Policy {
            policy: Policy::Parallel,
            access: Access::Exclusive
        }))
    );
    assert_eq!(
        k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(narrow(18, "predict")), 0),
        Err(RegisterError::Target(TargetError::EntryRights))
    );
    assert_eq!(
        k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(narrow(19, "predict")), 0),
        Err(RegisterError::Target(TargetError::ProgramRights))
    );
    // A local macro target needs the executable RUN bit like a program.
    assert_eq!(
        k.register_config(0, Ring::Reactor, Rights::FIRE, Arc::new(to_macro(external("bridge"), 5)), 0),
        Err(RegisterError::Target(TargetError::Rights))
    );
    // A macro target without target.macro fails the contract validator before
    // the target check; no slot is taken.
    let mut incomplete_macro = external("bridge");
    incomplete_macro.target.kind = TargetKind::Macro;
    incomplete_macro.limits.budget.rpm_class = RpmClass::Shared;
    assert!(matches!(
        ok(&mut k, 0, incomplete_macro),
        Err(RegisterError::Invalid(violations))
            if violations.iter().any(|v| v.path == "target.macro" && v.rule == "target.macro.required")
    ));
    let mut expired = external("bridge");
    expired.limits.expires_at_us = Some(1);
    match k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(expired), 10 * MS) {
        Err(RegisterError::Invalid(violations)) => {
            assert_eq!(violations[0].rule, "limits.expires_at_us.past");
        }
        other => panic!("an expired instance must be refused: {other:?}"),
    }
    assert_eq!(ok(&mut k, 0, once(HOUR / MS)), Err(RegisterError::NeverFires));
    assert_eq!(ok(&mut k, 2, external("bridge")), Err(RegisterError::NoSuchSlot));
    assert_eq!(
        k.register_config(0, Ring::Reactor, Rights::RUN, Arc::new(external("bridge")), 0),
        Err(RegisterError::Rights)
    );
    // Nothing above took the slot: a valid configuration still binds to it.
    let h = ok(&mut k, 0, external("bridge")).unwrap();
    assert_eq!(ok(&mut k, 0, external("bridge")), Err(RegisterError::Occupied));
    assert_eq!(k.state(h).unwrap().generation(), 1);
    assert_eq!(k.drain_events().len(), 1);
    // Positive: with Rights::ALL a macro target now binds to the vacant slot.
    let macro_handle = ok(&mut k, 1, to_macro(external("bridge"), 17)).expect("a direct macro target registers");
    assert_eq!(k.target(macro_handle), Some(Target::Macro { id: 17, version: None }));
    let state = k.state(macro_handle).expect("the macro instance is live");
    assert_eq!(state.status(), Status::Running);
}

#[test]
fn condition_edges_and_cooldown() {
    let sample = |k: &mut Kernel, h: Handle, at: u64, value: bool| {
        fires(
            k,
            h,
            Event::ConditionNamed {
                name: "lane:1".to_string(),
                value,
            },
            at,
        )
    };
    let mut k = Kernel::new(4);
    let rising = reg(&mut k, 0, condition("lane:1", Edge::Rising, 0));
    assert!(!sample(&mut k, rising, 0, false));
    assert!(sample(&mut k, rising, 1, true));
    assert!(!sample(&mut k, rising, 2, true));
    assert!(!sample(&mut k, rising, 3, false));
    assert!(sample(&mut k, rising, 4, true));

    let falling = reg(&mut k, 1, condition("lane:1", Edge::Falling, 0));
    assert!(!sample(&mut k, falling, 0, true));
    assert!(sample(&mut k, falling, 1, false));
    assert!(!sample(&mut k, falling, 2, false));
    assert!(!sample(&mut k, falling, 3, true));
    assert!(sample(&mut k, falling, 4, false));

    let both = reg(&mut k, 2, condition("lane:1", Edge::Both, 0));
    assert!(!sample(&mut k, both, 0, true));
    assert!(sample(&mut k, both, 1, false));
    assert!(!sample(&mut k, both, 2, false));
    assert!(sample(&mut k, both, 3, true));

    // No repeat inside the cooldown; the edge that falls inside it is lost.
    let cool = reg(&mut k, 3, condition("lane:1", Edge::Rising, 50));
    assert!(sample(&mut k, cool, 0, true));
    assert!(!sample(&mut k, cool, 10 * MS, false));
    assert!(!sample(&mut k, cool, 20 * MS, true));
    assert!(!sample(&mut k, cool, 60 * MS, false));
    assert!(sample(&mut k, cool, 70 * MS, true));

    // A sample of another condition leaves the edge state alone.
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, condition("lane:1", Edge::Rising, 0));
    let other = Event::ConditionNamed {
        name: "lane:2".to_string(),
        value: false,
    };
    assert!(!fires(&mut k, h, other, 0));
    assert!(sample(&mut k, h, 1, true));
    // The legacy unnamed sample only reaches a subscriber without a name.
    assert!(!fires(&mut k, h, Event::Condition(false), 2));
    assert!(!fires(&mut k, h, Event::Condition(true), 3));
}

#[test]
fn both_edge_supersedes_its_pending_offer_and_admits_the_latest_edge() {
    let mut k = Kernel::new(4);
    let mut config = condition("lane:both", Edge::Both, 0);
    config.schedule.max_inflight = Some(1);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let sample = |value| Event::ConditionNamed {
        name: "lane:both".to_string(),
        value,
    };
    let t0 = 10 * MS;
    // Prime the observed state at false: Both does not fire on its first sample.
    assert!(
        k.deliver_with(sample(false), None, t0, |_| true)
            .unwrap()
            .is_empty()
    );
    // The first false -> true edge starts and holds the single in-flight slot.
    let first = k
        .deliver_with(sample(true), None, t0 + 10, |_| true)
        .unwrap();
    assert_eq!(first.len(), 1);
    let first = first.into_iter().next().unwrap();
    // While capped, the true -> false edge becomes the one pending offer.
    assert!(
        k.deliver_with(sample(false), None, t0 + 100, |_| panic!(
            "capped must not admit"
        ))
        .unwrap()
        .is_empty()
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (2, 1, 0, 0, 1)
    );
    assert_eq!(ledger.pending_since_us, Some(t0 + 100));
    // A fresh opposite edge while still capped supersedes the old pending offer
    // instead of reverting it: Both edges are valid opportunities.
    assert!(
        k.deliver_with(sample(true), None, t0 + 200, |_| panic!(
            "capped must not admit"
        ))
        .unwrap()
        .is_empty()
    );
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (3, 1, 1, 0, 1)
    );
    assert_eq!(ledger.pending_since_us, Some(t0 + 200));
    assert_eq!(ledger.pending_superseded, 1);
    let notices = k.take_event_notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].outcome, "merged");
    assert_eq!(notices[0].reason, None);
    assert_eq!(notices[0].source, "condition");
    assert_eq!(notices[0].name.as_deref(), Some("lane:both"));
    assert_eq!(notices[0].opportunity_us, t0 + 100);
    assert_eq!(notices[0].merged_into, Some(t0 + 200));
    assert_eq!(notices[0].waited_us, 100);
    k.fail(first);
    let released = t0 + 300;
    let turns = k.ready(released, |_| true);
    assert_eq!(turns.len(), 1);
    let second = turns.into_iter().next().unwrap();
    assert_eq!(second.opportunity_us(), t0 + 200);
    assert_eq!(second.fired_us(), released);
    assert_eq!(k.state(h).unwrap().fires(), 2);
    let ledger = k.event_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.offered,
            ledger.admitted,
            ledger.merged,
            ledger.dropped,
            ledger.pending
        ),
        (3, 2, 1, 0, 0)
    );
    assert_eq!(ledger.pending_since_us, None);
    assert_eq!(ledger.pending_superseded, 0);
    k.fail(second);
    assert!(k.ready(released + 1, |_| true).is_empty());
}

#[test]
fn signals_and_external_events_match_names_and_wildcards() {
    let mut k = Kernel::new(8);
    let tick = reg(&mut k, 0, signal("tick"));
    let tock = reg(&mut k, 1, signal("tock"));
    let any = reg(&mut k, 2, signal("*"));
    let bridge = reg(&mut k, 3, external("bridge"));
    let any_channel = reg(&mut k, 4, external("*"));
    let fire = |k: &mut Kernel, h: Handle, event: Event| fires(k, h, event, 1);
    let sig = |name: &str| Event::Signal {
        name: name.to_string(),
    };
    let chan = |name: &str| Event::ExternalChannel {
        channel: name.to_string(),
    };
    assert!(fire(&mut k, tick, sig("tick")));
    assert!(!fire(&mut k, tick, sig("tock")));
    assert!(fire(&mut k, tick, sig("*")));
    assert!(fire(&mut k, tock, sig("tock")));
    assert!(fire(&mut k, any, sig("tick")));
    assert!(fire(&mut k, any, sig("whatever")));
    assert!(fire(&mut k, bridge, chan("bridge")));
    assert!(!fire(&mut k, bridge, chan("voice")));
    assert!(fire(&mut k, bridge, chan("*")));
    assert!(fire(&mut k, any_channel, chan("voice")));
    // The unnamed legacy forms reach only a subscriber without a name.
    assert!(!fire(&mut k, bridge, Event::External));
    assert!(fire(&mut k, any_channel, Event::External));
    // A signal event never starts an external instance and the other way round.
    assert!(!fire(&mut k, bridge, sig("bridge")));
    assert!(!fire(&mut k, tick, chan("tick")));

    // One delivery reaches every subscriber, highest priority first.
    let mut k = Kernel::new(4);
    let mut low = signal("tick");
    low.schedule.priority = 1;
    let mut high = signal("tick");
    high.schedule.priority = 9;
    let (low, high) = (reg(&mut k, 0, low), reg(&mut k, 1, high));
    let other = reg(&mut k, 2, signal("tock"));
    let turns = k.deliver(sig("tick"), 5, |_| true);
    let order: Vec<Handle> = turns.iter().map(|t| t.source()).collect();
    assert_eq!(order, vec![high, low]);
    for t in turns {
        k.fail(t);
    }
    assert!(k.deliver(sig("tock"), 6, |_| true).len() == 1);
    assert_eq!(k.state(other).unwrap().fires(), 1);
}

// ------------------------- admission refusals keep a due round due (D-2)

fn one_slot_kernel() -> Kernel {
    Kernel::with_limits(
        6,
        Limits {
            base_rpm: 60,
            hard_rpm: 90,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        },
    )
    .expect("valid limits")
}

#[test]
fn a_periodic_round_the_admission_refuses_stays_due_and_is_not_counted() {
    let mut k = one_slot_kernel();
    let mut config = periodic(1_010, 120_000);
    config.limits.max_fires = Some(1);
    let a = reg(&mut k, 0, config.clone());
    let b = reg(&mut k, 1, config);
    // Both are due at 1010 ms; the one concurrency slot goes to the lower slot.
    let turns = k.ready(1_010 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), a);
    assert_eq!(k.admission_charges(), (1, 1), "one round charged, one refused");
    // The refused round spent nothing: it is still due, and its instance is
    // not exhausted.
    assert_eq!(k.next_due_us(b), Some(1_010 * MS));
    assert_eq!(k.state(b).unwrap().fires(), 0);
    // The slot returns; the retry inside the same period starts it, once.
    k.finish(turns.into_iter().next().expect("a turn"), Decision::Renew);
    let turns = k.ready(1_011 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), b);
    assert_eq!(k.admission_charges(), (2, 1), "the retry is charged once");
    assert_eq!(k.state(b).unwrap().fires(), 1);
    assert_eq!(k.next_due_us(b), None, "its only fire is spent");
    k.finish(turns.into_iter().next().expect("a turn"), Decision::Renew);
    assert!(k.ready(1_012 * MS, |_| true).is_empty());
}

#[test]
fn a_late_periodic_round_still_skips_the_slots_that_went_by() {
    let mut k = one_slot_kernel();
    let mut config = periodic(1_010, 120_000);
    config.limits.max_fires = Some(10);
    let a = reg(&mut k, 0, config);
    // Three periods go by without a pass.
    let turns = k.ready(1_010 * MS + 3 * 120_000 * MS + 5, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(k.state(a).unwrap().fires(), 1);
    k.finish(turns.into_iter().next().expect("a turn"), Decision::Renew);
    assert_eq!(
        k.next_due_us(a),
        Some(1_010 * MS + 4 * 120_000 * MS),
        "the three slots that went by are dropped"
    );
}

#[test]
fn a_round_that_waited_several_periods_fires_once_when_it_is_admitted() {
    let mut k = one_slot_kernel();
    let mut config = periodic(1_010, 120_000);
    config.limits.max_fires = Some(10);
    let a = reg(&mut k, 0, config.clone());
    let b = reg(&mut k, 1, config);
    let turns = k.ready(1_010 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), a);
    // The second instance is offered in later passes and refused each time;
    // it stays due and spends nothing.
    for at in [1_011 * MS, 130_000 * MS, 250_000 * MS] {
        assert!(k.ready(at, |_| true).is_empty());
        assert_eq!(k.next_due_us(b), Some(1_010 * MS));
        assert_eq!(k.state(b).unwrap().fires(), 0);
    }
    // The slot returns after three periods: one round, not four.
    k.finish(turns.into_iter().next().expect("a turn"), Decision::Renew);
    let turns = k.ready(371_010 * MS, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), b);
    assert_eq!(k.state(b).unwrap().fires(), 1);
    assert_eq!(
        k.next_due_us(b),
        Some(1_010 * MS + 4 * 120_000 * MS),
        "the slots that went by are skipped"
    );
    assert_eq!(k.admission_charges().0, 2, "each admitted round is charged once");
    k.finish(turns.into_iter().next().expect("a turn"), Decision::Renew);
}

#[test]
fn every_refusal_of_one_delivery_is_kept_until_the_host_takes_it() {
    // 300 subscribers, one concurrency slot: 299 refusals in a single
    // delivery. None is dropped, however many there are.
    let mut k = Kernel::with_limits(
        400,
        Limits {
            base_rpm: 60,
            hard_rpm: 90,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        },
    )
    .expect("valid limits");
    for slot in 0..300 {
        reg(&mut k, slot, external("bridge"));
    }
    let turns = k.deliver(
        Event::ExternalChannel {
            channel: "bridge".to_string(),
        },
        1_000,
        |_| true,
    );
    assert_eq!(turns.len(), 1, "one round starts");
    assert_eq!(k.admission_charges(), (1, 299));
    let refusals = k.take_admission_refusals();
    assert_eq!(refusals.len(), 299, "every refused handle is recorded");
    let mut refused: Vec<Handle> = refusals.iter().map(|refusal| refusal.handle).collect();
    refused.sort_by_key(|handle| handle.slot());
    refused.dedup();
    assert_eq!(refused.len(), 299, "one record per handle");
    assert!(refusals.iter().all(|refusal| refusal.reason == Refusal::Concurrency));
    assert!(k.take_admission_refusals().is_empty(), "taking empties the queue");
    k.fail(turns.into_iter().next().expect("a turn"));
}

#[test]
fn a_turn_emits_a_named_signal_to_authorized_subscribers() {
    let mut k = Kernel::new(3);
    let caller = reg(&mut k, 0, external("bridge"));
    let exact = reg(&mut k, 1, signal("tick"));
    let wildcard = reg(&mut k, 2, signal("*"));
    let caller_turn = k
        .trigger(
            caller,
            Event::ExternalChannel {
                channel: "bridge".to_string(),
            },
            0,
            model,
        )
        .unwrap();
    // A delivery the ACL refuses reaches nobody.
    assert!(k.signal_named(&caller_turn, "tick", 1, |_, _| false, model).is_empty());
    let children = k.signal_named(
        &caller_turn,
        "tick",
        2,
        |from, to| from == caller && to != wildcard,
        model,
    );
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].source(), exact);
    k.fail(children.into_iter().next().unwrap());
    // The wildcard subscriber receives the same named signal.
    let children = k.signal_named(&caller_turn, "tick", 3, |_, _| true, model);
    assert_eq!(children.len(), 2);
    for child in children {
        k.fail(child);
    }
    // The legacy handle-addressed form reaches only a subscriber without a name.
    assert!(k.signal(&caller_turn, exact, 4, |_, _| true, model).is_none());
    let child = k.signal(&caller_turn, wildcard, 4, |_, _| true, model).unwrap();
    assert_eq!(child.source(), wildcard);
    k.fail(caller_turn);
    k.fail(child);
}

#[test]
fn event_queue_reports_every_lifecycle_step_once() {
    let mut k = Kernel::new(3);
    let mut c = text(&periodic(0, 100), "one");
    c.limits.max_fires = Some(1);
    let h = reg(&mut k, 0, c);
    let mut events = k.drain_events();
    assert_eq!(kinds(&events), vec![ConfigEventKind::Created]);
    assert_eq!(events[0].after.as_ref().unwrap().input.blocks[0].text, "one");
    assert_eq!(events[0].by, Actor::Host);

    k.replace_config(h, Arc::new(text(&current(&k, h), "two")), version(2), 5 * MS)
        .unwrap();
    let mut anchor = (*current(&k, h)).clone();
    anchor.context.anchor = "self".to_string();
    k.replace_config(h, Arc::new(anchor), version(3), 6 * MS).unwrap();
    k.replace_config(h, Arc::new(enabled(&current(&k, h), false)), version(4), 7 * MS)
        .unwrap();
    k.replace_config(h, Arc::new(enabled(&current(&k, h), true)), version(5), 8 * MS)
        .unwrap();
    let t = k.trigger(h, Event::Timer, 100 * MS, model).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    let mut more = k.drain_events();
    events.append(&mut more);
    assert_eq!(
        kinds(&events),
        vec![
            ConfigEventKind::Created,
            ConfigEventKind::Edited,
            ConfigEventKind::Retargeted,
            ConfigEventKind::Paused,
            ConfigEventKind::Resumed,
            ConfigEventKind::Exhausted,
        ]
    );
    assert_eq!(events[1].version, version(2));
    assert_eq!(events[1].before.as_ref().unwrap().input.blocks[0].text, "one");
    assert_eq!(events[1].after.as_ref().unwrap().input.blocks[0].text, "two");
    assert_eq!(events[1].changes.len(), 1);
    assert!(k.drain_events().is_empty());

    // Two more instances end by expiry and by revocation.
    let mut expiring = external("bridge");
    expiring.limits.expires_at_us = Some(200 * MS);
    let e = reg(&mut k, 1, expiring);
    let v = reg(&mut k, 2, external("bridge"));
    k.expire(200 * MS);
    assert!(k.revoke(None, v, Rights::FIRE, |_, _, _| true));
    assert_eq!(
        kinds(&k.drain_events()),
        vec![
            ConfigEventKind::Created,
            ConfigEventKind::Created,
            ConfigEventKind::Expired,
            ConfigEventKind::Revoked,
        ]
    );
    assert_eq!(k.state(e).unwrap().status(), Status::Expired);
    assert_eq!(k.state(v).unwrap().status(), Status::Revoked);
    assert!(k.drain_events().is_empty());
}

#[test]
fn restart_distinguishes_a_natural_vacancy_from_a_fire_only_stop() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel, resume_restored_trigger};

    let mut k = Kernel::new(2);
    let mut config = periodic(0, 100);
    config.lifecycle.renew_mode = RenewMode::Once;
    let done = reg(&mut k, 0, config);
    let held = reg(&mut k, 1, periodic(0, 100));
    let turn = k.trigger(done, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(turn, Decision::Renew), Outcome::Stopped);
    assert!(k.stop_firing(held));
    let saved = export_kernel(&k).unwrap();
    let mut wire = serde_json::to_value(&saved).unwrap();
    assert_eq!(wire["slots"][0]["naturally_ended"], true);
    assert!(wire["slots"][1].get("naturally_ended").is_none());
    let mut restored = Kernel::new(2);
    restore_kernel(&mut restored, &saved).unwrap();
    assert_eq!(restored.live_instances(), 1);
    assert!(restored.is_stopped(held));
    assert!(!resume_restored_trigger(&mut restored, held));
    assert!(restored.state(done).is_none());
    let new = reg(&mut restored, 0, periodic(0, 100));
    assert_ne!(new, done);
    assert!(!restored.permits(done, Rights::FIRE));
    assert!(restored.trigger(new, Event::Timer, 0, model).is_some());

    // Ambiguous older records must keep their reservation.
    wire["slots"][0]
        .as_object_mut()
        .unwrap()
        .remove("naturally_ended");
    let mut old = Kernel::new(2);
    restore_kernel(&mut old, &serde_json::from_value(wire).unwrap()).unwrap();
    assert!(old.is_stopped(done) && old.is_stopped(held));
    assert_eq!(old.live_instances(), 2);

    // Reject contradictory records before replacing any live slot.
    for i in 0..4 {
        let mut invalid = saved.clone();
        let entry = &mut invalid.slots[0];
        match i {
            0 => entry.stopped = false,
            1 => entry.pending_grace = true,
            2 => entry.terminal = Some("exhausted".to_owned()),
            _ => entry.rights = Rights::ALL.bits(),
        }
        assert!(restore_kernel(&mut restored, &invalid).is_err());
        assert!(restored.permits(new, Rights::FIRE));
    }
}

#[test]
fn checkpoint_preserves_unstarted_grace_and_never_replays_a_started_confirmation() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel, resume_restored_trigger};
    let mut k = Kernel::new(2);
    let h = reg(&mut k, 0, periodic(0, 100));
    let turn = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(turn, Decision::Silent), Outcome::ScheduleGrace);
    let restore = |k: &Kernel| {
        let bytes = serde_json::to_vec(&export_kernel(k).unwrap()).unwrap();
        let mut fresh = Kernel::new(2);
        restore_kernel(&mut fresh, &serde_json::from_slice(&bytes).unwrap()).unwrap();
        fresh
    };
    let mut paused = restore(&k);
    assert_eq!(paused.state(h).unwrap().status(), Status::Paused);
    assert!(paused.ready(1, |_| true).is_empty());
    let mut resumed = restore(&paused);
    assert!(resume_restored_trigger(&mut resumed, h));
    assert_eq!(resumed.state(h).unwrap().status(), Status::PendingGrace);
    assert!(resumed.trigger(h, Event::Timer, 100 * MS, model).is_none());
    let mut batch = resumed.ready(100 * MS, |_| true);
    assert_eq!(batch.len(), 1);
    let grace = batch.pop().unwrap();
    assert!(grace.is_grace());
    assert_eq!(resumed.state(h).unwrap().fires(), 1);

    let mut interrupted = restore(&resumed);
    assert!(!resume_restored_trigger(&mut interrupted, h));
    assert!(interrupted.ready(200 * MS, |_| true).is_empty());
    assert!(interrupted.trigger(h, Event::Grace, 200 * MS, model).is_none());
    assert_eq!(resumed.finish(grace, Decision::Silent), Outcome::Stopped);
    let mut finished = restore(&resumed);
    assert!(!resume_restored_trigger(&mut finished, h));
    assert!(finished.ready(300 * MS, |_| true).is_empty());
}

#[test]
fn auto_renew_keeps_running_and_explicit_renew_schedules_grace() {
    let mut k = Kernel::new(2);
    let mut auto = periodic(0, 100);
    auto.lifecycle.renew_mode = RenewMode::Auto;
    let h = reg(&mut k, 0, auto);
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Silent), Outcome::Continued);
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.ready(100 * MS, |_| true).len(), 1);

    let h = reg(&mut k, 1, periodic(0, 100));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Silent), Outcome::ScheduleGrace);
    assert_eq!(k.state(h).unwrap().status(), Status::PendingGrace);
    assert_eq!(k.next_due_us(h), None);
    // Grace does not consume a round and a silent Grace ends the instance.
    let mut grace = k.ready(1, |_| true);
    assert_eq!(grace.len(), 1);
    assert!(grace[0].is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.state(h).unwrap().status(), Status::InGrace);
    assert_eq!(k.finish(grace.pop().unwrap(), Decision::Silent), Outcome::Stopped);
    assert!(k.state(h).is_none());
}

#[test]
fn jitter_is_deterministic_per_slot_and_generation() {
    let build = || {
        let mut k = Kernel::new(2);
        let mut c = periodic(1_000, 1_000);
        c.source.jitter_ms = Some(400);
        c.limits.max_fires = None;
        let a = reg(&mut k, 0, c.clone());
        let b = reg(&mut k, 1, c);
        (k, a, b)
    };
    let (mut k, a, b) = build();
    let (k2, a2, b2) = build();
    let due = |k: &Kernel, h| k.next_due_us(h).unwrap();
    assert_eq!(due(&k, a), due(&k2, a2));
    assert_eq!(due(&k, b), due(&k2, b2));
    assert_ne!(due(&k, a), due(&k, b));
    for h in [a, b] {
        let d = due(&k, h);
        assert!((1_000 * MS..1_400 * MS).contains(&d));
        let t = k.trigger(h, Event::Timer, d, model).unwrap();
        k.fail(t);
        // Every slot stays inside its own window and never overlaps the next one.
        let next = due(&k, h);
        assert!((2_000 * MS..2_400 * MS).contains(&next));
    }
    // Without jitter the slot is exact.
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, periodic(1_000, 1_000));
    assert_eq!(k.next_due_us(h), Some(1_000 * MS));
}

#[test]
fn legacy_trigger_converts_through_compat_and_registers() {
    let mut k = Kernel::new(2);
    install(&mut k);
    let legacy = Trigger {
        target: k.resolve(17, "predict").unwrap(),
        source: Source::Periodic {
            first_us: 10 * MS,
            period_us: (100 * MS).try_into().unwrap(),
        },
        expires_us: HOUR,
        max_fires: 3.try_into().unwrap(),
        policy: None,
    };
    let (config, lost) = k.config_of(&legacy);
    assert!(!lost.is_empty());
    assert_eq!(config.target.program.as_ref().unwrap().function, "predict");
    let h = reg(&mut k, 0, config);
    assert_eq!(k.target(h), k.resolve(17, "predict"));
    assert_eq!(k.next_due_us(h), Some(10 * MS));
    let t = k.trigger(h, Event::Timer, 10 * MS, model).unwrap();
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(2));
    k.fail(t);

    // A legacy signal trigger has no name: it becomes the `*` wildcard.
    let legacy = Trigger {
        target: Target::Llm,
        source: Source::Signal,
        expires_us: u64::MAX,
        max_fires: 5.try_into().unwrap(),
        policy: None,
    };
    let (config, _) = k.config_of(&legacy);
    assert_eq!(config.source.signal.as_ref().unwrap().name, "*");
    let h = reg(&mut k, 1, config);
    assert!(k.trigger(h, Event::Signal { name: "anything".into() }, 1, model).is_some());
}

#[test]
fn legacy_slots_and_contract_slots_do_not_leak_into_each_other() {
    let mut k = Kernel::new(2);
    let legacy = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::Periodic {
                    first_us: 0,
                    period_us: (100 * MS).try_into().unwrap(),
                },
                expires_us: HOUR,
                max_fires: 4.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let h = reg(&mut k, 1, periodic(0, 100));
    // The legacy state is derived from its schedule.
    let s = k.state(legacy).unwrap();
    assert_eq!(s.status(), Status::Running);
    assert_eq!(s.remaining_fires(), Some(4));
    assert_eq!(s.next_due_us(), Some(0));
    assert!(k.config(legacy).is_none());
    // The contract pass leaves legacy slots to the legacy scheduler.
    let turns = k.ready(0, |_| true);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source(), h);
    assert!(turns[0].config().is_some());
    // The legacy dispatch path never starts a round of a contract instance.
    assert!(k.dispatch(h).is_none());
    assert!(k.dispatch_grace(h).is_none());
    assert!(
        k.local_signal(h, hyperreactor_kernel::tools::Action::Click { x: 1, y: 1 }, 1)
            .is_err()
    );
    // The legacy trigger still fires through its own API.
    assert!(k.trigger(legacy, Event::Timer, 0, model).is_some());
}

#[test]
fn changing_the_source_rearms_the_schedule() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, periodic(0, 100));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.fail(t);
    assert_eq!(k.next_due_us(h), Some(100 * MS));
    // A new period without a first slot starts one period after the edit.
    let mut next = (*current(&k, h)).clone();
    next.source.first_ms = None;
    next.source.period_ms = Some(250);
    k.replace_config(h, Arc::new(next), version(2), 50 * MS).unwrap();
    assert_eq!(k.next_due_us(h), Some(300 * MS));
    let t = k.trigger(h, Event::Timer, 300 * MS, model).unwrap();
    k.fail(t);
    assert_eq!(k.next_due_us(h), Some(550 * MS));

    // A drain edit that changes the source kind re-arms when it takes effect.
    let old = k.trigger(h, Event::Timer, 550 * MS, model).unwrap();
    let mut once = (*current(&k, h)).clone();
    once.source.kind = SourceKind::Once;
    once.source.at_ms = Some(900);
    once.source.first_ms = None;
    once.source.period_ms = None;
    once.source.jitter_ms = None;
    once.limits.budget.rpm_class = RpmClass::Shared;
    k.replace_config(h, Arc::new(once), version(3), 560 * MS).unwrap();
    assert_eq!(k.next_due_us(h), None);
    k.fail(old);
    assert_eq!(k.next_due_us(h), Some(900 * MS));
    let t = k.trigger(h, Event::Timer, 900 * MS, model).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
    assert_eq!(k.state(h).unwrap().fires(), 4);
}

#[test]
fn contract_model_rounds_go_through_admission_voice_and_burst() {
    let mut k = Kernel::with_limits(
        2,
        Limits {
            base_rpm: 60,
            hard_rpm: 61,
            concurrency: 2,
            voice_rpm: 0,
            voice_slots: 0,
        },
    )
    .unwrap();
    // A one-second model period reserves the whole base pool of 60 rounds.
    let h = reg(&mut k, 0, periodic(0, 1_000));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.fail(t);
    // The host's own admission is asked for every model round.
    assert!(k.trigger(h, Event::Timer, 1_000, || false).is_none());
    // An event-driven model round cannot borrow from a spent reservation.
    let e = reg(&mut k, 1, external("bridge"));
    let on = |channel: &str| Event::ExternalChannel {
        channel: channel.to_string(),
    };
    assert!(k.trigger(e, on("bridge"), 2_000, model).is_none());
    // A burst grant opens the extra lane until its deadline.
    k.grant_burst(e, 1, 5_000).unwrap();
    let t = k.trigger(e, on("bridge"), 3_000, model).unwrap();
    k.fail(t);
    assert!(k.trigger(e, on("bridge"), 4_000, model).is_none());
    assert!(k.trigger(e, on("bridge"), 6_000, model).is_none());

    let mut k = Kernel::with_limits(
        3,
        Limits {
            base_rpm: 2,
            hard_rpm: 2,
            concurrency: 2,
            voice_rpm: 1,
            voice_slots: 1,
        },
    )
    .unwrap();
    install(&mut k);
    let h = reg(&mut k, 0, periodic(0, 60_000));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.fail(t);
    // The voice reservation answers while the base pool is spent.
    let v = reg(&mut k, 1, external("voice"));
    k.bind_voice(v).unwrap();
    let t = k
        .trigger(
            v,
            on("voice"),
            7_000,
            model,
        )
        .unwrap();
    k.fail(t);
    // A local round never asks for model quota.
    let local = reg(&mut k, 2, to_function(external("bridge")));
    let t = k
        .trigger(
            local,
            on("bridge"),
            8_000,
            || panic!("a local round must not consume model quota"),
        )
        .unwrap();
    k.fail(t);
}

#[test]
fn an_ended_generation_is_reported_even_after_its_slot_is_reused() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, once(0));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    let again = reg(&mut k, 0, external("bridge"));
    assert_ne!(again, h);
    assert!(k.state(h).is_none());
    assert_eq!(k.state(again).unwrap().generation(), 2);
    let events = k.drain_events();
    assert_eq!(
        kinds(&events),
        vec![
            ConfigEventKind::Created,
            ConfigEventKind::Exhausted,
            ConfigEventKind::Created
        ]
    );
}

#[test]
fn a_second_replacement_during_a_drain_stays_parked() {
    let mut k = Kernel::new(1);
    install(&mut k);
    let h = reg(&mut k, 0, text(&periodic(0, 100), "old"));
    let old = k.trigger(h, Event::Timer, 0, model).unwrap();
    let before = current(&k, h);
    k.replace_config(h, Arc::new(to_function(text(&before, "new"))), version(2), 10 * MS)
        .unwrap();
    assert_eq!(k.state(h).unwrap().status(), Status::Draining);
    // The second replacement changes only text against the parked configuration,
    // but its target still differs from the configuration in effect.
    k.replace_config(h, Arc::new(to_function(text(&before, "third"))), version(3), 20 * MS)
        .unwrap();
    assert_eq!(k.state(h).unwrap().status(), Status::Draining);
    assert_eq!(k.state(h).unwrap().version(), version(1));
    assert!(Arc::ptr_eq(k.config(h).unwrap(), &before));
    assert_eq!(k.target(h), Some(Target::Llm));
    assert!(k.ready(100 * MS, |_| true).is_empty());
    assert!(k.trigger(h, Event::Timer, 100 * MS, model).is_none());
    assert_eq!(old.target(), Target::Llm);
    // Only the drain ends the wait.
    k.fail(old);
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.state(h).unwrap().version(), version(3));
    assert_eq!(k.config(h).unwrap().input.blocks[0].text, "third");
    assert_eq!(k.target(h), k.resolve(17, "predict"));
    let events = k.drain_events();
    assert_eq!(kinds(&events), vec![ConfigEventKind::Created, ConfigEventKind::Edited]);
    assert_eq!(events[1].version, version(3));
    assert_eq!(events[1].before.as_ref().unwrap().target.kind, TargetKind::Llm);
    assert_eq!(events[1].after.as_ref().unwrap().target.kind, TargetKind::Program);

    // A second replacement that differs from the effective configuration in hot
    // leaves only takes effect at once and drops the parked one.
    let mut k = Kernel::new(1);
    install(&mut k);
    let h = reg(&mut k, 0, text(&periodic(0, 100), "old"));
    let old = k.trigger(h, Event::Timer, 0, model).unwrap();
    let before = current(&k, h);
    k.replace_config(h, Arc::new(to_function((*before).clone())), version(2), 10 * MS)
        .unwrap();
    k.replace_config(h, Arc::new(text(&before, "back")), version(3), 20 * MS)
        .unwrap();
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.state(h).unwrap().version(), version(3));
    assert_eq!(k.target(h), Some(Target::Llm));
    k.fail(old);
    let events = k.drain_events();
    assert_eq!(kinds(&events), vec![ConfigEventKind::Created, ConfigEventKind::Edited]);
    assert_eq!(events[1].after.as_ref().unwrap().target.kind, TargetKind::Llm);
}

#[test]
fn an_ending_instance_cannot_be_replaced() {
    let mut k = Kernel::new(1);
    let mut c = external("bridge");
    c.limits.expires_at_us = Some(500 * MS);
    let h = reg(&mut k, 0, c);
    let t = k
        .trigger(
            h,
            Event::ExternalChannel {
                channel: "bridge".to_string(),
            },
            10 * MS,
            model,
        )
        .unwrap();
    k.expire(500 * MS);
    let before = current(&k, h);
    assert_eq!(k.state(h).unwrap().status(), Status::Draining);
    assert_eq!(
        k.replace_config(h, Arc::new(text(&before, "late")), version(2), 600 * MS),
        Err(ReplaceError::Ended)
    );
    assert!(Arc::ptr_eq(k.config(h).unwrap(), &before));
    assert_eq!(k.state(h).unwrap().version(), version(1));
    k.fail(t);
    assert_eq!(
        kinds(&k.drain_events()),
        vec![ConfigEventKind::Created, ConfigEventKind::Expired]
    );
    assert_eq!(
        k.replace_config(h, Arc::new(text(&before, "late")), version(2), 700 * MS),
        Err(ReplaceError::Unknown)
    );
}

#[test]
fn replace_refuses_an_unchanged_configuration_and_one_that_never_fires() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, periodic(0, 100));
    let before = current(&k, h);
    assert_eq!(
        k.replace_config(h, before.clone(), version(2), 10 * MS),
        Err(ReplaceError::NoChange)
    );
    assert_eq!(k.state(h).unwrap().version(), version(1));
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Created]);
    let mut never = (*before).clone();
    never.source.first_ms = Some(2_000);
    never.limits.expires_at_us = Some(1_000 * MS);
    assert_eq!(
        k.replace_config(h, Arc::new(never), version(2), 10 * MS),
        Err(ReplaceError::NeverFires)
    );
    assert!(Arc::ptr_eq(k.config(h).unwrap(), &before));
    assert_eq!(k.state(h).unwrap().version(), version(1));
    assert_eq!(k.next_due_us(h), Some(0));
    assert!(k.drain_events().is_empty());
}

#[test]
fn the_first_end_keeps_its_time_and_its_actor() {
    let on = |channel: &str| Event::ExternalChannel {
        channel: channel.to_string(),
    };
    // A later pass over a draining instance does not move the terminal time.
    let mut k = Kernel::new(1);
    let mut c = external("bridge");
    c.limits.expires_at_us = Some(500 * MS);
    let h = reg(&mut k, 0, c);
    let t = k.trigger(h, on("bridge"), 10 * MS, model).unwrap();
    k.expire(500 * MS);
    k.expire(700 * MS);
    assert!(k.ready(900 * MS, |_| true).is_empty());
    k.fail(t);
    let events = k.drain_events();
    assert_eq!(kinds(&events), vec![ConfigEventKind::Created, ConfigEventKind::Expired]);
    assert_eq!(events[1].at_us, 500 * MS);
    assert_eq!(events[1].by, Actor::System);

    // A revocation that leaves the instance running is not the actor of its end.
    let mut k = Kernel::new(2);
    let caller = reg(&mut k, 0, external("bridge"));
    let caller = k.trigger(caller, on("bridge"), 0, model).unwrap();
    let victim = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::FIRE | Rights::HID,
            Arc::new(external("bridge")),
            0,
        )
        .unwrap();
    assert!(k.revoke(Some(&caller), victim, Rights::HID, |_, _, _| true));
    assert_eq!(k.state(victim).unwrap().status(), Status::Running);
    let round = k.trigger(victim, on("bridge"), 1, model).unwrap();
    // Renewal asked for without the right to renew ends the instance.
    assert_eq!(k.finish(round, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(victim).unwrap().status(), Status::Revoked);
    let events = k.drain_events();
    assert_eq!(events.last().unwrap().kind, ConfigEventKind::Revoked);
    assert_eq!(events.last().unwrap().by, Actor::Host);
    // The revocation that does end it is the actor.
    let victim = reg(&mut k, 1, external("bridge"));
    assert!(k.revoke(Some(&caller), victim, Rights::HID, |_, _, _| true));
    assert!(k.revoke(Some(&caller), victim, Rights::FIRE, |_, _, _| true));
    let events = k.drain_events();
    assert_eq!(events.last().unwrap().kind, ConfigEventKind::Revoked);
    assert_eq!(events.last().unwrap().by, Actor::Trigger("T1".to_string()));
    k.fail(caller);
}

#[test]
fn a_replaced_target_keeps_its_cancellation_token_in_step() {
    let mut k = Kernel::new(1);
    install(&mut k);
    let h = reg(&mut k, 0, periodic(0, 100));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    assert!(t.cancellation().is_none());
    k.replace_config(h, Arc::new(to_function((*current(&k, h)).clone())), version(2), 10 * MS)
        .unwrap();
    k.fail(t);
    let t = k.trigger(h, Event::Timer, 100 * MS, model).unwrap();
    assert!(t.cancellation().is_some());
    k.fail(t);
    let mut back = (*current(&k, h)).clone();
    back.target = TargetConfig::default();
    back.limits.budget.rpm_class = RpmClass::Reserved;
    k.replace_config(h, Arc::new(back), version(3), 110 * MS).unwrap();
    let t = k.trigger(h, Event::Timer, 200 * MS, model).unwrap();
    assert!(t.cancellation().is_none());
    k.fail(t);
}

#[test]
fn a_borrowed_event_is_copy() {
    let mut k = Kernel::new(3);
    let tick = reg(&mut k, 0, signal("tick"));
    let any = reg(&mut k, 1, signal("*"));
    let other = reg(&mut k, 2, signal("tock"));
    let event = EventRef::Signal { name: "tick" };
    // The borrowed view is `Copy`: one value serves both subscribers.
    let a = k.trigger(tick, event, 1, model).unwrap();
    let b = k.trigger(any, event, 1, model).unwrap();
    k.fail(a);
    k.fail(b);
    let owned = Event::from(event);
    assert_eq!(owned, Event::Signal { name: "tick".to_string() });
    assert_eq!(EventRef::from(&owned), event);
    for t in k.deliver(event, 2, |_| true) {
        k.fail(t);
    }
    // The wildcard subscriber receives every name.
    let reached: Vec<Handle> = k
        .deliver(EventRef::Signal { name: "tock" }, 2, |_| true)
        .iter()
        .map(|t| t.source())
        .collect();
    assert_eq!(reached.len(), 2);
    assert!(reached.contains(&any) && reached.contains(&other));
    assert_eq!(k.state(other).unwrap().fires(), 1);
}

#[test]
fn hot_expiry_before_next_due_is_accepted_and_expires_without_a_second_fire() {
    let mut k = Kernel::new(1);
    let mut c = periodic(0, 1_000);
    c.limits.max_fires = Some(10);
    c.limits.expires_at_us = Some(5_000 * MS);
    let h = reg(&mut k, 0, c);
    let first = k.trigger(h, Event::Timer, 0, model).expect("first round at zero");
    assert_eq!(k.finish(first, Decision::Renew), Outcome::Continued);
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.next_due_us(h), Some(1_000 * MS));
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Created]);

    // Hot edit at 700 ms: expiry 800 ms is still in the future but strictly
    // before the already-armed next due at 1000 ms. This must be accepted, not
    // refused as NeverFires: the first round already fired.
    let mut shortened = (*current(&k, h)).clone();
    shortened.limits.expires_at_us = Some(800 * MS);
    k.replace_config(h, Arc::new(shortened), version(2), 700 * MS)
        .expect("shortening expiry below the next due is a valid hot edit");
    assert_eq!(current(&k, h).limits.expires_at_us, Some(800 * MS));
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert_eq!(k.state(h).unwrap().version(), version(2));
    // The due at 1000 ms now lies at/after expiry, so it is not offered.
    assert_eq!(k.next_due_us(h), None);
    assert!(k.ready(799 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().status(), Status::Running);

    // At expiry the scheduler expires the instance without starting the second
    // round, and the later due cannot revive or fire it.
    assert!(k.ready(800 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().status(), Status::Expired);
    assert!(k.trigger(h, Event::Timer, 1_000 * MS, model).is_none());
    assert_eq!(k.state(h).unwrap().fires(), 1, "the second due never fires");
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(9));
    let events = k.drain_events();
    assert_eq!(
        kinds(&events),
        vec![ConfigEventKind::Edited, ConfigEventKind::Expired],
        "the edit is applied once and expiry ends the instance: {events:?}"
    );
    assert_eq!(events[0].version, version(2));
    assert_eq!(events[0].changes.len(), 1);
    assert_eq!(events[0].changes[0].path.to_string(), "limits.expires_at_us");
    assert_eq!(events[1].at_us, 800 * MS);
    assert_eq!(events[1].by, Actor::System);
    assert!(k.drain_events().is_empty());
}

#[test]
fn hot_source_or_schedule_edits_that_can_never_fire_stay_refused() {
    let mut k = Kernel::new(2);
    // First slot 0 fires; with a 2000 ms period and 1500 ms expiry the next
    // slot is already beyond expiry and is not offered.
    let mut c = periodic(0, 2_000);
    c.limits.max_fires = Some(10);
    c.limits.expires_at_us = Some(1_500 * MS);
    let h = reg(&mut k, 0, c);
    let first = k.trigger(h, Event::Timer, 0, model).expect("first round at zero");
    k.finish(first, Decision::Renew);
    assert_eq!(k.next_due_us(h), None);
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Created]);
    let before = current(&k, h);

    // Structural source change: first_slot 2500 ms is at/after expiry 1500 ms.
    let mut source = (*before).clone();
    source.source.first_ms = Some(2_500);
    assert_eq!(
        k.replace_config(h, Arc::new(source), version(2), 500 * MS),
        Err(ReplaceError::NeverFires),
        "moving the first slot beyond expiry is still NeverFires"
    );
    // Structural schedule change: the already-armed due at 2000 ms is at/after
    // expiry, so scheduling-only edits that re-evaluate it are still refused.
    let mut schedule = (*before).clone();
    schedule.schedule.priority = 5;
    assert_eq!(
        k.replace_config(h, Arc::new(schedule), version(2), 500 * MS),
        Err(ReplaceError::NeverFires),
        "a schedule change re-evaluating the armed slot beyond expiry is still NeverFires"
    );
    assert_eq!(k.state(h).unwrap().version(), version(1));
    assert_eq!(k.next_due_us(h), None);
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert!(k.drain_events().is_empty(), "refused edits change nothing and emit nothing");

    // A pure limits.max_fires reduction does not decide when rounds start either:
    // even with the armed next due already at/after expiry it is a valid hot edit,
    // does not rearm, and expiry remains the stop bound before the second due.
    let mut lowered = (*before).clone();
    lowered.limits.max_fires = Some(2);
    k.replace_config(h, Arc::new(lowered), version(2), 500 * MS)
        .expect("lowering max_fires near expiry is accepted");
    assert_eq!(k.state(h).unwrap().version(), version(2));
    assert_eq!(current(&k, h).limits.max_fires, Some(2));
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(1), "one fire spent, lowered cap 2");
    assert_eq!(k.next_due_us(h), None, "the armed due 2000 ms is still at/after expiry");
    let edited = k.drain_events();
    assert_eq!(kinds(&edited), vec![ConfigEventKind::Edited], "only the limit changed");
    assert_eq!(edited[0].changes[0].path.to_string(), "limits.max_fires");
    assert!(k.ready(1_499 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().status(), Status::Running);
    assert!(k.ready(1_500 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().status(), Status::Expired);
    assert!(k.trigger(h, Event::Timer, 2_000 * MS, model).is_none());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    let ended = k.drain_events();
    assert_eq!(kinds(&ended), vec![ConfigEventKind::Expired]);
    assert_eq!(ended[0].at_us, 1_500 * MS);
}

#[test]
fn hot_limit_edits_lower_max_fires_and_reject_past_expiry_without_bypass() {
    let mut k = Kernel::new(2);
    let mut c = periodic(0, 1_000);
    c.limits.max_fires = Some(5);
    c.limits.expires_at_us = Some(1_100 * MS);
    let h = reg(&mut k, 0, c);
    let first = k.trigger(h, Event::Timer, 0, model).expect("first round at zero");
    k.finish(first, Decision::Renew);
    assert_eq!(k.next_due_us(h), Some(1_000 * MS));
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(4));
    assert_eq!(kinds(&k.drain_events()), vec![ConfigEventKind::Created]);

    // Lowering max_fires is a hot limits edit even while the next due is before
    // expiry; it is accepted and reduces the remaining budget without rearming.
    let mut lower = (*current(&k, h)).clone();
    lower.limits.max_fires = Some(2);
    k.replace_config(h, Arc::new(lower), version(2), 500 * MS)
        .expect("lowering max_fires is accepted as a hot limits edit");
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(1), "one fire spent, max 2 left");
    assert_eq!(k.state(h).unwrap().status(), Status::Running);

    // Expiry not later than now is still rejected by validate_at; the failed
    // edit neither advances the version nor changes config/state.
    let mut past = (*current(&k, h)).clone();
    past.limits.expires_at_us = Some(500 * MS);
    let refused = k.replace_config(h, Arc::new(past), version(3), 500 * MS);
    assert!(matches!(refused, Err(ReplaceError::Invalid(_))), "past expiry is Invalid: {refused:?}");
    assert_eq!(k.state(h).unwrap().version(), version(2));
    assert_eq!(current(&k, h).limits.expires_at_us, Some(1_100 * MS));
    assert_eq!(current(&k, h).limits.max_fires, Some(2));

    // Hot expiry shortening still wins over the remaining lowered max_fires:
    // expires at 700 ms, the next due at 1000 ms never fires.
    let mut short = (*current(&k, h)).clone();
    short.limits.expires_at_us = Some(700 * MS);
    k.replace_config(h, Arc::new(short), version(3), 600 * MS)
        .expect("shortening expiry below next due is accepted");
    assert_eq!(k.next_due_us(h), None);
    assert!(k.ready(699 * MS, |_| true).is_empty());
    assert!(k.ready(700 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().status(), Status::Expired);
    assert!(k.trigger(h, Event::Timer, 1_000 * MS, model).is_none());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.state(h).unwrap().remaining_fires(), Some(1));
    let events = k.drain_events();
    assert_eq!(
        kinds(&events),
        vec![ConfigEventKind::Edited, ConfigEventKind::Edited, ConfigEventKind::Expired]
    );
    assert_eq!(events[0].version, version(2));
    assert_eq!(events[1].version, version(3));
    assert_eq!(events[2].at_us, 700 * MS);
}

#[test]
fn catch_up_at_checkpoint_ceiling_round_trips() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};

    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::CatchUp, Some(65_536), 1);
    config.limits.expires_at_us = Some(10_000_000_000);
    let h = reg(&mut k, 0, config);

    let first = k
        .trigger(h, Event::Timer, 0, model)
        .expect("first round at zero");
    assert_eq!(k.finish(first, Decision::Renew), Outcome::Continued);

    let mut turns = k.ready(6_553_700_000, |_| true);
    assert_eq!(
        turns.len(),
        1,
        "one current round starts while debt is retained"
    );
    assert_eq!(k.tick_ledger(h).unwrap().owed_pending, 65_536);
    k.fail(turns.pop().unwrap());

    let checkpoint = export_kernel(&k).expect("legal ceiling debt exports");
    let mut restored = Kernel::new(1);
    let handles = restore_kernel(&mut restored, &checkpoint).expect("ceiling debt restores");
    assert_eq!(handles.len(), 1);
    assert_eq!(restored.tick_ledger(h).unwrap().owed_pending, 65_536);
}

/// The restore format caps catch-up debt at 65,536 entries per slot and
/// 1,000,000 entries across the whole snapshot. The contract must not accept a
/// `max_catch_up` that lets a late tick build more debt than that.
#[test]
fn max_catch_up_is_bounded_by_the_checkpoint_debt_ceiling() {
    use hyperreactor_kernel::contract::validate;

    const FORMAT_LIMIT: u32 = 65_536;
    let mut over = periodic(0, 1);
    over.schedule.missed = Missed::CatchUp;
    over.schedule.max_catch_up = Some(FORMAT_LIMIT + 1);
    let violations =
        validate(&over).expect_err("65,537 catch-up rounds exceed the per-slot format ceiling");
    assert!(
        violations
            .iter()
            .any(|v| v.path == "schedule.max_catch_up" && v.rule == "schedule.max_catch_up.ceiling"),
        "the upper-bound violation names schedule.max_catch_up: {violations:?}"
    );

    // No runtime allocation for an extreme value: registration refuses it
    // before a scheduler pass can materialize a single owed tick.
    for too_many in [FORMAT_LIMIT + 1, 70_000, u32::MAX] {
        let mut config = periodic(0, 1);
        config.schedule.missed = Missed::CatchUp;
        config.schedule.max_catch_up = Some(too_many);
        let mut k = Kernel::new(1);
        let refused = k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0);
        assert!(
            matches!(refused, Err(RegisterError::Invalid(ref violations)) if violations.iter().any(|v| v.path == "schedule.max_catch_up")),
            "max_catch_up={too_many} must be refused by the contract before scheduling: {refused:?}"
        );
        assert_eq!(
            k.live_instances(),
            0,
            "a refused registration takes no slot"
        );
    }

    // The boundary itself is still a legal contract value.
    let mut boundary = periodic(0, 1);
    boundary.schedule.missed = Missed::CatchUp;
    boundary.schedule.max_catch_up = Some(FORMAT_LIMIT);
    assert_eq!(validate(&boundary), Ok(()));
}

/// `schedule.max_catch_up` is a hot field; the same ceiling must hold on that
/// path, not only on creation.
#[test]
fn hot_max_catch_up_edit_cannot_cross_the_checkpoint_debt_ceiling() {
    let mut k = Kernel::new(1);
    let h = reg(&mut k, 0, missed_config(Missed::CatchUp, Some(2), 1));
    let t = k.trigger(h, Event::Timer, 0, model).unwrap();
    k.finish(t, Decision::Renew);

    let mut over = (*current(&k, h)).clone();
    over.schedule.max_catch_up = Some(70_000);
    let refused = k.replace_config(h, Arc::new(over), version(2), 0);
    assert!(
        matches!(refused, Err(ReplaceError::Invalid(ref violations)) if violations.iter().any(|v| v.path == "schedule.max_catch_up")),
        "a hot edit to 70,000 catch-up rounds must be refused: {refused:?}"
    );
    assert_eq!(current(&k, h).schedule.max_catch_up, Some(2));
    assert_eq!(k.state(h).unwrap().version(), version(1));
}

/// A legal maximum-ceiling configuration can still materialize all 65,536
/// owed rounds, but one late tick reports at most 128 TickEvents and keeps
/// the debt restorable. Before the fix every owed round pushed its own
/// TickEvent (65,536 events here).
#[test]
fn legal_max_catch_up_debt_must_be_restorable_and_bounded() {
    use hyperreactor_kernel::checkpoint::{MAX_CHECKPOINT_BYTES, export_kernel, restore_kernel};

    const LIMIT: u32 = 65_536;
    let mut k = Kernel::new(1);
    let mut config = periodic(0, 1);
    config.schedule.missed = Missed::CatchUp;
    config.schedule.max_catch_up = Some(LIMIT);
    let h = reg(&mut k, 0, config);
    // Ticks 0..=65,536 elapsed by this instant: tick 0 fires at the late host
    // and ticks 1..=65,536 become owed with their original due times.
    let late = u64::from(LIMIT) * MS;
    let t = k
        .trigger(h, Event::Timer, late, model)
        .expect("the late tick fires");
    k.fail(t);

    let ledger = k.tick_ledger(h).expect("tick ledger");
    assert_eq!(
        (ledger.opportunities, ledger.fires, ledger.owed_pending),
        (65_537, 1, LIMIT),
        "{ledger:?}"
    );
    assert_eq!(ledger.ticks_skipped, 0, "{ledger:?}");
    let accounted = ledger.fires
        + ledger.ticks_skipped
        + ledger.ticks_coalesced
        + u64::from(ledger.owed_pending)
        + u64::from(ledger.trailing_pending)
        + u64::from(ledger.current_pending);
    assert_eq!(
        ledger.opportunities, accounted,
        "the tick ledger still conserves every opportunity: {ledger:?}"
    );

    let events = k.take_tick_events();
    assert_eq!(
        events.len(),
        128,
        "one late tick must emit at most the 128-event observation bound, got {}",
        events.len()
    );
    assert!(
        events.iter().all(|event| event.outcome == "owed"),
        "the first 128 owed opportunities are reported: {:?}",
        events[0]
    );

    let saved = export_kernel(&k).expect("export a legal maximum-ceiling debt");
    let bytes = serde_json::to_vec(&saved).expect("serialize kernel checkpoint");
    assert!(
        bytes.len() as u64 <= MAX_CHECKPOINT_BYTES,
        "catch-up debt must fit the checkpoint size bound: {} bytes",
        bytes.len()
    );
    let mut restored = Kernel::new(1);
    restore_kernel(&mut restored, &serde_json::from_slice(&bytes).unwrap())
        .expect("maximum legal catch-up debt must restore");
    let restored_ledger = restored.tick_ledger(h).expect("restored tick ledger");
    assert_eq!(restored_ledger.owed_pending, LIMIT, "{restored_ledger:?}");
}

/// The original counterexample: `max_catch_up=70,000` was accepted and produced
/// 70,000 owed entries that exported fine but restore rejected with the
/// 65,536 per-slot format limit, making durable recovery fail permanently.
/// The contract must now refuse the configuration; if a runtime ever accepts
/// it anyway, the state must still be bounded and restorable.
#[test]
fn catch_up_debt_above_the_per_slot_ceiling_never_becomes_unrestorable() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};

    let mut k = Kernel::new(1);
    let mut config = periodic(0, 1);
    config.schedule.missed = Missed::CatchUp;
    config.schedule.max_catch_up = Some(70_000);
    let late = 70_000 * MS;
    match k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config), 0) {
        Err(RegisterError::Invalid(violations)) => {
            assert!(
                violations.iter().any(|v| v.path == "schedule.max_catch_up"),
                "the refusal names schedule.max_catch_up: {violations:?}"
            );
        }
        Ok(h) => {
            // Baseline path: reproduce the export-succeeds/restore-fails hole
            // and require a bound even if an unvalidated config slips through.
            let t = k
                .trigger(h, Event::Timer, late, model)
                .expect("the late tick fires");
            k.fail(t);
            let saved = export_kernel(&k).expect("export succeeds for 70,000 owed rounds");
            let mut restored = Kernel::new(1);
            restore_kernel(&mut restored, &saved)
                .expect("accepted catch-up debt must be restorable");
            let events = k.take_tick_events();
            assert!(
                events.len() <= 128,
                "one late tick must not emit {} TickEvents",
                events.len()
            );
        }
        Err(other) => panic!("unexpected registration refusal: {other}"),
    }
}

/// The per-slot ceiling alone is not enough: sixteen slots at 65,536 owed
/// rounds total 1,048,576 entries, above the format total of 1,000,000. The
/// runtime must budget aggregate catch-up debt across slots so any accepted
/// state restores.
#[test]
fn catch_up_debt_across_slots_stays_within_the_total_checkpoint_ceiling() {
    use hyperreactor_kernel::checkpoint::{MAX_CHECKPOINT_BYTES, export_kernel, restore_kernel};

    const SLOTS: usize = 16;
    const LIMIT: u32 = 65_536;
    const TOTAL_LIMIT: u64 = 1_000_000;
    let mut k = Kernel::new(SLOTS);
    let mut handles = Vec::new();
    for slot in 0..SLOTS {
        let mut config = periodic(0, 1);
        config.schedule.missed = Missed::CatchUp;
        config.schedule.max_catch_up = Some(LIMIT);
        handles.push(reg(&mut k, slot, config));
    }
    let late = u64::from(LIMIT) * MS;
    for h in &handles {
        let t = k
            .trigger(*h, Event::Timer, late, model)
            .expect("each late tick fires");
        k.fail(t);
    }
    let total: u64 = handles
        .iter()
        .map(|h| u64::from(k.tick_ledger(*h).expect("tick ledger").owed_pending))
        .sum();
    let saved = export_kernel(&k).expect("export sixteen catch-up slots");
    let bytes = serde_json::to_vec(&saved).expect("serialize kernel checkpoint");
    assert!(
        bytes.len() as u64 <= MAX_CHECKPOINT_BYTES,
        "the snapshot must stay under 32 MiB: {} bytes",
        bytes.len()
    );
    let mut restored = Kernel::new(SLOTS);
    restore_kernel(&mut restored, &saved).expect("aggregate catch-up debt must stay restorable");
    assert_eq!(
        total, TOTAL_LIMIT,
        "accepted debt fills the total budget without exceeding it"
    );
    for (slot, h) in handles.iter().enumerate() {
        let ledger = k.tick_ledger(*h).expect("tick ledger");
        let accounted = ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending);
        assert_eq!(
            ledger.opportunities, accounted,
            "slot {slot} conserves every opportunity: {ledger:?}"
        );
    }
}

/// A fresh Coalesce tick can both absorb an older trailing opportunity (one
/// coalesced receipt pushed before the settlement) and record a large number
/// of newly missed slots. The whole settlement must still report at most 128
/// TickEvents while the ledger accounts every missed tick exactly.
#[test]
fn fresh_coalesce_absorption_with_many_missed_keeps_tick_events_within_128() {
    let mut k = Kernel::new(1);
    let mut config = missed_config(Missed::Coalesce, None, 1);
    config.limits.max_fires = Some(10);
    let h = reg(&mut k, 0, config);
    let tick0 = k.trigger(h, Event::Timer, 0, model).expect("tick 0 starts");

    // The 100 ms tick is blocked by the single in-flight leader and becomes
    // the one trailing opportunity while tick 0 stays in flight.
    assert!(k.ready(100 * MS, |_| true).is_empty());
    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_coalesced,
            ledger.trailing_pending,
        ),
        (2, 1, 0, true),
        "setup: the blocked 100 ms tick is the trailing opportunity: {ledger:?}"
    );
    k.finish(tick0, Decision::Renew);

    // 200 periods (20 s) elapsed after the armed 200 ms base: the fresh 200 ms
    // tick fires, absorbs the trailing 100 ms tick, and 200 further ticks are
    // missed. The fresh tick rephases the coalesced target to `late + period`.
    let late = 20_200 * MS;
    let mut turns = k.ready(late, |_| true);
    assert_eq!(turns.len(), 1, "the fresh 200 ms tick starts once");
    assert_eq!(turns[0].opportunity_us(), 200 * MS);
    assert_eq!(
        k.finish(turns.pop().unwrap(), Decision::Renew),
        Outcome::Continued
    );
    assert!(k.ready(late, |_| true).is_empty());

    let ledger = k.tick_ledger(h).unwrap();
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_skipped,
            ledger.ticks_coalesced,
            ledger.trailing_pending,
        ),
        (203, 2, 0, 201, false),
        "the absorbed trailing tick and all 200 missed ticks stay accounted: {ledger:?}"
    );
    assert_eq!(
        ledger.opportunities,
        ledger.fires
            + ledger.ticks_skipped
            + ledger.ticks_coalesced
            + u64::from(ledger.owed_pending)
            + u64::from(ledger.trailing_pending)
            + u64::from(ledger.current_pending),
        "the tick ledger stays conserved: {ledger:?}"
    );

    let events = k.take_tick_events();
    assert_eq!(
        events.len(),
        128,
        "one settlement emits at most 128 TickEvents even when a fresh tick absorbs a trailing tick and misses many slots: {}",
        events.len()
    );
    assert_eq!(
        (
            events[0].opportunity_us,
            events[0].outcome,
            events[0].merged_into,
        ),
        (100 * MS, "coalesced", Some(200 * MS)),
        "the absorbed trailing tick keeps its own merged_into: {events:?}"
    );
    let merged_into = Some(late + 100 * MS);
    assert!(
        events[1..]
            .iter()
            .all(|event| { event.outcome == "coalesced" && event.merged_into == merged_into }),
        "the fresh tick coalesces the missed slots into the next due: {:?}",
        events[1]
    );
    assert_eq!(
        (events[1].opportunity_us, events[127].opportunity_us),
        (300 * MS, 12_900 * MS),
        "the 127-event prefix keeps original due order: {:?}",
        (events[1].opportunity_us, events[127].opportunity_us)
    );
}

/// CatchUp debt on terminal instances can never be repaid. Expiry must
/// settle that debt as skipped (bounded receipts, conserved ledger) and
/// release the aggregate budget so a new live CatchUp instance can still owe
/// ticks. Before the fix sixteen expired slots kept 1,000,000 entries counted
/// forever and the new instance fell back to skipped/catch_up_limit with
/// owed_pending 0.
#[test]
fn terminal_catch_up_slots_settle_debt_and_release_the_budget() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};

    const SLOTS: usize = 16;
    const LIMIT: u32 = 65_536;
    const TOTAL_LIMIT: u64 = 1_000_000;
    const EXPIRES: u64 = 66_000 * MS;
    let mut k = Kernel::new(SLOTS + 1);
    let mut handles = Vec::new();
    for slot in 0..SLOTS {
        let mut config = periodic(0, 1);
        config.schedule.missed = Missed::CatchUp;
        config.schedule.max_catch_up = Some(LIMIT);
        config.limits.expires_at_us = Some(EXPIRES);
        handles.push(reg(&mut k, slot, config));
    }

    // Late host at 65.536 s: each instance starts its current tick and books
    // as much debt as the shared 1,000,000 budget still allows.
    let late = u64::from(LIMIT) * MS;
    let mut rounds = k.ready(late, |_| true);
    assert_eq!(rounds.len(), SLOTS, "each slot starts one current round");
    let total_owed: u64 = handles
        .iter()
        .map(|h| u64::from(k.tick_ledger(*h).expect("live tick ledger").owed_pending))
        .sum();
    assert_eq!(total_owed, TOTAL_LIMIT, "the aggregate budget is full");
    assert!(
        k.take_tick_events().len() <= SLOTS * 128,
        "the late tick itself stays bounded per slot"
    );

    // Expiry takes all sixteen instances terminal while their one round is
    // still in flight, so the ledgers remain observable during the settle.
    k.expire(EXPIRES);
    let events = k.take_tick_events();
    for (slot, h) in handles.iter().enumerate() {
        let ledger = k.tick_ledger(*h).expect("draining terminal ledger");
        assert_eq!(
            (ledger.opportunities, ledger.fires, ledger.owed_pending),
            (u64::from(LIMIT) + 1, 1, 0),
            "slot {slot} settles terminal debt and stays conserved: {ledger:?}"
        );
        assert_eq!(
            ledger.ticks_skipped,
            u64::from(LIMIT),
            "slot {slot} accounts every missed opportunity as skipped: {ledger:?}"
        );
        assert_eq!(
            ledger.opportunities,
            ledger.fires
                + ledger.ticks_skipped
                + ledger.ticks_coalesced
                + u64::from(ledger.owed_pending)
                + u64::from(ledger.trailing_pending)
                + u64::from(ledger.current_pending),
            "slot {slot} conserves every opportunity: {ledger:?}"
        );
        let receipts: Vec<_> = events.iter().filter(|event| event.trigger == *h).collect();
        assert_eq!(receipts.len(), 128, "slot {slot} emits the bounded prefix");
        assert!(
            receipts.iter().all(|event| event.outcome == "skipped"
                && event.reason == Some("expired")
                && event.merged_into.is_none()
                && event.at_us == EXPIRES),
            "slot {slot} reports terminal skipped receipts: {:?}",
            receipts.first()
        );
        assert_eq!(
            (receipts[0].opportunity_us, receipts[127].opportunity_us),
            (MS, 128 * MS),
            "slot {slot} keeps the original due order: {:?}",
            (receipts[0], receipts[127])
        );
    }

    // The released aggregate budget lets a fresh CatchUp instance owe a tick
    // instead of skipping it with catch_up_limit.
    let mut fresh = periodic(67_000, 100);
    fresh.schedule.missed = Missed::CatchUp;
    fresh.schedule.max_catch_up = Some(1);
    fresh.schedule.max_inflight = Some(1);
    let new_h = k
        .register_config(SLOTS, Ring::Reactor, Rights::ALL, Arc::new(fresh), EXPIRES)
        .expect("a fresh CatchUp instance after terminal slots");
    let new_late = 67_200 * MS;
    let mut fresh_rounds = k.ready(new_late, |_| true);
    assert_eq!(fresh_rounds.len(), 1);
    let ledger = k.tick_ledger(new_h).expect("fresh tick ledger");
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_skipped,
            ledger.owed_pending
        ),
        (3, 1, 1, 1),
        "the live slot may owe again after terminal debt is released: {ledger:?}"
    );
    let fresh_events: Vec<_> = k
        .take_tick_events()
        .into_iter()
        .filter(|event| event.trigger == new_h)
        .collect();
    assert_eq!(
        fresh_events
            .iter()
            .map(|event| (event.outcome, event.reason))
            .collect::<Vec<_>>(),
        vec![("owed", None), ("skipped", Some("catch_up_limit"))],
        "the fresh tick owes one and skips one: {fresh_events:?}"
    );
    k.fail(fresh_rounds.pop().unwrap());

    // Drain the old rounds so the terminal status is stable, then verify the
    // terminal snapshot no longer carries dead debt and still restores.
    for round in rounds.drain(..) {
        k.fail(round);
    }
    for h in &handles {
        assert_eq!(k.state(*h).unwrap().status(), Status::Expired);
    }
    let saved = export_kernel(&k).expect("terminal snapshot exports");
    for slot in saved.slots.iter().filter(|slot| slot.slot < SLOTS) {
        assert_eq!(slot.runtime.owed, 0, "slot {} has no dead owed", slot.slot);
        assert!(
            slot.runtime.owed_due.is_empty(),
            "slot {} has no dead owed_due",
            slot.slot
        );
    }
    let mut restored = Kernel::new(SLOTS + 1);
    restore_kernel(&mut restored, &saved).expect("terminal slots do not exhaust the debt budget");
    for h in &handles {
        assert_eq!(restored.state(*h).unwrap().status(), Status::Expired);
    }
    assert_eq!(
        restored
            .tick_ledger(new_h)
            .expect("restored fresh ledger")
            .owed_pending,
        1,
        "the fresh owed tick round-trips"
    );
}

/// A checkpoint written before terminal settlement could already contain a
/// terminal slot that still carries `owed`/`owed_due`. Restore keeps that
/// historical debt as-is (no silent rewrite); it still occupies the aggregate
/// budget until the slot is reused or deleted. The new terminal settlement
/// only prevents new dead debt.
#[test]
fn restored_pre_settlement_terminal_debt_still_occupies_the_budget() {
    use hyperreactor_kernel::checkpoint::{export_kernel, restore_kernel};

    const SLOTS: usize = 16;
    const LIMIT: u32 = 65_536;
    let mut k = Kernel::new(SLOTS + 1);
    let mut handles = Vec::new();
    for slot in 0..SLOTS {
        let mut config = periodic(0, 1);
        config.schedule.missed = Missed::CatchUp;
        config.schedule.max_catch_up = Some(LIMIT);
        handles.push(reg(&mut k, slot, config));
    }
    let late = u64::from(LIMIT) * MS;
    for h in &handles {
        let turn = k
            .trigger(*h, Event::Timer, late, model)
            .expect("each late tick fires");
        k.fail(turn);
    }
    let mut saved = export_kernel(&k).expect("fill the aggregate debt and export");
    for slot in saved.slots.iter_mut().filter(|slot| slot.slot < SLOTS) {
        slot.terminal = Some("expired".to_owned());
    }
    let mut restored = Kernel::new(SLOTS + 1);
    restore_kernel(&mut restored, &saved)
        .expect("a pre-settlement terminal snapshot still restores");
    let mut fresh = periodic(67_000, 100);
    fresh.schedule.missed = Missed::CatchUp;
    fresh.schedule.max_catch_up = Some(1);
    fresh.schedule.max_inflight = Some(1);
    let new_h = restored
        .register_config(
            SLOTS,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(fresh),
            66_000 * MS,
        )
        .expect("a fresh CatchUp instance beside restored terminal slots");
    let fresh_rounds = restored.ready(67_200 * MS, |_| true);
    assert_eq!(fresh_rounds.len(), 1);
    let ledger = restored.tick_ledger(new_h).expect("fresh tick ledger");
    assert_eq!(
        (
            ledger.opportunities,
            ledger.fires,
            ledger.ticks_skipped,
            ledger.owed_pending
        ),
        (3, 1, 2, 0),
        "restored terminal debt still occupies the budget: {ledger:?}"
    );
}
