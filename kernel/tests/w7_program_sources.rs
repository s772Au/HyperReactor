//! W7.2: one program revision invoked by periodic, condition, signal and a
//! named call with arguments, with no model configured. The local stages cost
//! zero model RPM, the call carries arguments and returns the reply, and a
//! handle-addressed call does not fire a broadcast subscriber.

use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            ConditionSpec, Edge, ExternalSpec, Policy as QueuePolicy, ProgramRef, RenewMode,
            SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::Access,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        program::{Body, EntrySpec, ProgramCtx, ProgramRegistry, ProgramSpec},
        testing::{RecordingDevice, scene},
    },
    programs::{Limits, Policy},
    triggers::Event,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const NOW: u64 = 1_000_000;

fn limits() -> Limits {
    Limits {
        concurrency: 4.try_into().unwrap(),
        pending_per_trigger: 8.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::ALL,
    }
}

fn entry(name: &str, body: hyperreactor_kernel::host::program::ProgramFn) -> EntrySpec {
    EntrySpec {
        name: name.to_owned(),
        access: Access::Concurrent(4.try_into().unwrap()),
        default: Policy::Ordered,
        rights: Rights::ALL,
        body: Body::Thread(body),
    }
}

fn trigger(kind: SourceKind) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = kind;
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef {
        id: 50,
        version: None,
        function: "work".to_owned(),
    });
    c.target.policy = QueuePolicy::Ordered;
    c.lifecycle.renew_mode = RenewMode::Auto;
    c.limits.max_fires = Some(1);
    c.limits.budget.rpm_class = hyperreactor_kernel::contract::config::RpmClass::Shared;
    c.limits.expires_at_us = Some(u64::MAX / 2);
    c
}

#[test]
fn periodic_condition_signal_and_named_call_reach_the_same_program_with_zero_model_cost() {
    let work: Arc<Mutex<Vec<(Handle, Option<Value>)>>> = Arc::new(Mutex::new(Vec::new()));
    let work_log = work.clone();
    let work_body: hyperreactor_kernel::host::program::ProgramFn =
        Arc::new(move |ctx: &mut ProgramCtx| {
            work_log
                .lock()
                .unwrap()
                .push((ctx.source(), ctx.args().cloned()));
            let reply = match ctx.args() {
                Some(args) => json!({"echo": args}),
                None => json!({"ok": true}),
            };
            ctx.reply(reply);
            Ok(())
        });
    let target_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let caller_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let caller_seen = caller_log.clone();
    let caller_target = target_cell.clone();
    let caller_body: hyperreactor_kernel::host::program::ProgramFn =
        Arc::new(move |ctx: &mut ProgramCtx| {
            let target = caller_target
                .lock()
                .unwrap()
                .expect("the callable target is bound before the caller starts");
            let value = ctx
                .call_and_wait(target, json!({"x": 7}))
                .map_err(|error| format!("{error:?}"))?;
            caller_seen.lock().unwrap().push(value.to_string());
            Ok(())
        });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(50, limits()).entry(entry("work", work_body)));
    registry.install(ProgramSpec::new(51, limits()).entry(entry("ask", caller_body)));

    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    config.programs.call_timeout_ms = 2_000;
    let mut deps = HostDeps::new(device);
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);
    assert!(!host.model_configured(), "the local program path has no model");

    // 1. Periodic source.
    let mut periodic = trigger(SourceKind::Periodic);
    periodic.source.period_ms = Some(1_000);
    periodic.source.first_ms = Some(NOW / 1_000 + 20);
    let periodic_h = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(periodic), NOW)
        .unwrap();
    // 2. Condition source, delivered as a named rising edge.
    let mut condition = trigger(SourceKind::Condition);
    condition.source.condition = Some(ConditionSpec {
        r#ref: "flag".to_owned(),
        edge: Edge::Rising,
        cooldown_ms: 0,
    });
    let condition_h = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(condition), NOW)
        .unwrap();
    // 3. Broadcast signal source named "go".
    let mut broadcast = trigger(SourceKind::Signal);
    broadcast.source.signal = Some(SignalSpec {
        name: "go".to_owned(),
    });
    let broadcast_h = host
        .register(2, Ring::Reactor, Rights::ALL, Arc::new(broadcast), NOW)
        .unwrap();
    // 4. Handle-addressed callable endpoint with the same program entry.
    let mut callable = trigger(SourceKind::Signal);
    callable.source.signal = Some(SignalSpec {
        name: "*".to_owned(),
    });
    callable.source.call_only = Some(true);
    let callable_h = host
        .register(3, Ring::Reactor, Rights::ALL, Arc::new(callable), NOW)
        .unwrap();
    *target_cell.lock().unwrap() = Some(callable_h);

    // A local program caller (no model) asks the callable entry with arguments.
    let mut ask = TriggerConfig::default();
    ask.source.kind = SourceKind::External;
    ask.source.external = Some(ExternalSpec {
        channel: "ask".to_owned(),
    });
    ask.target.kind = TargetKind::Program;
    ask.target.program = Some(ProgramRef {
        id: 51,
        version: None,
        function: "ask".to_owned(),
    });
    ask.target.policy = QueuePolicy::Ordered;
    ask.lifecycle.renew_mode = RenewMode::Auto;
    ask.limits.expires_at_us = Some(u64::MAX / 2);
    let caller_h = host
        .register(4, Ring::Reactor, Rights::ALL, Arc::new(ask), NOW)
        .unwrap();
    let entry_target = host.kernel().target(callable_h).unwrap();
    assert!(host
        .kernel_mut()
        .set_call_grant(caller_h, entry_target, true));

    host.deliver(
        Event::ConditionNamed {
            name: "flag".to_owned(),
            value: true,
        },
        NOW + 1,
    );
    host.deliver(
        Event::Signal {
            name: "go".to_owned(),
        },
        NOW + 2,
    );
    host.deliver(
        Event::ExternalChannel {
            channel: "ask".to_owned(),
        },
        NOW + 3,
    );
    for _ in 0..500 {
        let now = clock.advance(1_000);
        host.step(now);
        if work.lock().unwrap().len() >= 4 && !caller_log.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let worked = work.lock().unwrap().clone();
    assert_eq!(worked.len(), 4, "one invocation from each source: {worked:?}");
    let count = |handle: Handle| worked.iter().filter(|(source, _)| *source == handle).count();
    assert_eq!(count(periodic_h), 1, "periodic fired once");
    assert_eq!(count(condition_h), 1, "condition fired on the rising edge");
    assert_eq!(count(broadcast_h), 1, "only the explicit broadcast reached the broadcaster");
    assert_eq!(count(callable_h), 1, "the named call reached exactly the callable endpoint");
    let call_args = worked
        .iter()
        .find(|(source, _)| *source == callable_h)
        .and_then(|(_, args)| args.clone());
    assert_eq!(call_args, Some(json!({"x": 7})), "the call carried its arguments");
    let replies = caller_log.lock().unwrap().clone();
    assert_eq!(replies, vec![json!({"echo": {"x": 7}}).to_string()], "the caller received the reply");

    assert_eq!(host.model_counters(), (0, 0), "no model round or RPM charge");
    assert_eq!(host.kernel().admission_charges(), (0, 0), "local stages are not model admissions");
    assert!(host.llm_rounds().is_empty(), "no model round exists");
    host.estop("test cleanup");
}

#[test]
fn a_cross_program_call_needs_its_grant_and_waits_for_the_reply() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    let callee_entered = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(AtomicBool::new(false));
    let body_entered = callee_entered.clone();
    let body_gate = gate.clone();
    let work_body: hyperreactor_kernel::host::program::ProgramFn =
        Arc::new(move |ctx: &mut ProgramCtx| {
            body_entered.fetch_add(1, Ordering::SeqCst);
            while !body_gate.load(Ordering::SeqCst) && !ctx.cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            ctx.reply(json!({"echo": ctx.args().cloned()}));
            Ok(())
        });
    let results: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let body_results = results.clone();
    let target_cell: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
    let body_target = target_cell.clone();
    let caller_body: hyperreactor_kernel::host::program::ProgramFn =
        Arc::new(move |ctx: &mut ProgramCtx| {
            let target = body_target
                .lock()
                .unwrap()
                .expect("the callable target is bound before the caller runs");
            let result = ctx
                .call_and_wait(target, json!({"x": 9}))
                .map(|value| value.to_string())
                .map_err(|error| format!("{error:?}"));
            body_results.lock().unwrap().push(format!("{result:?}"));
            Ok(())
        });
    let mut registry = ProgramRegistry::new();
    registry.install(ProgramSpec::new(50, limits()).entry(entry("work", work_body)));
    registry.install(ProgramSpec::new(51, limits()).entry(entry("ask", caller_body)));
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/app", 1, 1)));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.slots = 16;
    config.programs.call_timeout_ms = 2_000;
    let mut deps = HostDeps::new(device);
    deps.programs = registry;
    let clock = Arc::new(ManualClock::new(NOW));
    deps.clock = clock.clone();
    let mut host = Host::new(config, deps);

    let mut target = trigger(SourceKind::Signal);
    target.source.signal = Some(SignalSpec { name: "*".to_owned() });
    target.source.call_only = Some(true);
    target.limits.max_fires = None;
    let target_h = host
        .register(0, Ring::Reactor, Rights::ALL, Arc::new(target), NOW)
        .unwrap();
    *target_cell.lock().unwrap() = Some(target_h);
    let mut ask = TriggerConfig::default();
    ask.source.kind = SourceKind::External;
    ask.source.external = Some(ExternalSpec { channel: "ask".to_owned() });
    ask.target.kind = TargetKind::Program;
    ask.target.program = Some(ProgramRef {
        id: 51,
        version: None,
        function: "ask".to_owned(),
    });
    ask.target.policy = QueuePolicy::Ordered;
    ask.lifecycle.renew_mode = RenewMode::Auto;
    ask.limits.expires_at_us = Some(u64::MAX / 2);
    let caller_h = host
        .register(1, Ring::Reactor, Rights::ALL, Arc::new(ask), NOW)
        .unwrap();
    let step = |host: &mut Host| {
        for _ in 0..2_000 {
            let now = clock.advance(1_000);
            host.step(now);
            std::thread::sleep(Duration::from_millis(1));
            if host.rounds().is_empty() && !host.programs_busy() {
                return;
            }
        }
        panic!("the program rounds did not settle");
    };

    // Without a call grant the named entry is refused before it starts.
    host.deliver(Event::ExternalChannel { channel: "ask".to_owned() }, NOW + 1);
    step(&mut host);
    assert_eq!(callee_entered.load(Ordering::SeqCst), 0, "the ungranted callee never ran");
    let refused = results.lock().unwrap().clone();
    assert_eq!(refused.len(), 1, "one terminal result: {refused:?}");
    assert!(refused[0].contains("Refused"), "the refusal is reported to the caller: {refused:?}");
    assert!(refused[0].contains("the call was refused"), "{refused:?}");

    // With the grant, the caller blocks until the callee actually replies.
    let entry = host.kernel().target(target_h).unwrap();
    assert!(host.kernel_mut().set_call_grant(caller_h, entry, true));
    gate.store(false, Ordering::SeqCst);
    host.deliver(Event::ExternalChannel { channel: "ask".to_owned() }, NOW + 2);
    for _ in 0..2_000 {
        let now = clock.advance(1_000);
        host.step(now);
        if callee_entered.load(Ordering::SeqCst) >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(callee_entered.load(Ordering::SeqCst), 1, "the granted call reached the callee");
    for _ in 0..50 {
        let now = clock.advance(1_000);
        host.step(now);
    }
    assert_eq!(results.lock().unwrap().len(), 1, "the caller is still waiting for the reply");
    gate.store(true, Ordering::SeqCst);
    step(&mut host);
    let answered = results.lock().unwrap().clone();
    assert_eq!(answered.len(), 2, "the caller resumed after the reply: {answered:?}");
    assert!(answered[1].contains("echo"), "the reply carried the callee's return value: {answered:?}");
    assert!(answered[1].contains("x"), "the reply echoed the arguments: {answered:?}");
    assert_eq!(host.model_counters(), (0, 0), "no model round or RPM charge");
    host.estop("test cleanup");
}
