//! maint contract follow-up: retiring a Trigger (delete, stop all, a
//! capability revocation that ends it, or the old generation of a
//! reincarnate) must remove routes that other executor recipes point at the
//! retired Handle; unrelated routes and other executors stay intact.

use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{
            BlockKind, BlockSpec, ExternalSpec, ProgramRef, SignalSpec, SourceKind, TargetKind,
        },
    },
    entries::{Access, Entry},
    harness::{Harness, schema},
    inference::Protocol,
    programs::{self, Policy},
    prompt::{Block, CachePoint},
    timing::Window,
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::json;
use std::sync::Arc;

const NOW: u64 = 10;

fn root_config() -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: "host".to_owned() });
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "host".to_owned(),
        ..Default::default()
    }];
    c
}

/// A Signal endpoint with a Program target: the slot owns a cancellation
/// token, so revoking its RUN bit is the kernel's `stop all` case.
fn endpoint_config(program_target: bool) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::Signal;
    c.source.signal = Some(SignalSpec { name: "*".to_owned() });
    if program_target {
        c.target.kind = TargetKind::Program;
        c.target.program = Some(ProgramRef {
            id: 17,
            version: None,
            function: "predict".to_owned(),
        });
    }
    c
}

fn install_program(k: &mut Kernel, id: u64) {
    assert!(k.install_program(
        id,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    assert!(
        k.export(
            id,
            "predict",
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .is_some()
    );
}

fn point(tag: &str) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role": "system", "content": tag})],
        vec![schema()],
        Protocol::Functions,
    )
    .expect("a committed prefix")
}

fn executor_trigger() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        max_fires: 10.try_into().unwrap(),
        expires_us: 3_600_000_000,
        policy: None,
    }
}

struct Fixture {
    h: Harness,
    root: Handle,
    survivor: Handle,
    dead: Handle,
    dead_id: String,
    first: Handle,
    second: Handle,
}

fn fixture(program_target: bool) -> Fixture {
    let mut k = Kernel::new(16);
    install_program(&mut k, 17);
    let root = k
        .register_config(
            0,
            Ring::System,
            Rights::ALL,
            Arc::new(root_config()),
            0,
        )
        .unwrap();
    assert!(k.bind_config_prompt(root, point("root")));
    let survivor = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(endpoint_config(program_target)),
            0,
        )
        .unwrap();
    if !program_target {
        assert!(k.bind_config_prompt(survivor, point("survivor")));
    }
    let dead = k
        .register_config(
            2,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(endpoint_config(program_target)),
            0,
        )
        .unwrap();
    if !program_target {
        assert!(k.bind_config_prompt(dead, point("dead")));
    }
    let dead_id = format!("T{}", dead.slot() + 1);
    let first = k
        .register_executor(
            3,
            executor_trigger(),
            point("first"),
            vec![Block::Text("go".to_owned())],
            vec![("dead".to_owned(), dead), ("live".to_owned(), survivor)],
        )
        .expect("first executor registers");
    let second = k
        .register_executor(
            4,
            executor_trigger(),
            point("second"),
            vec![Block::Text("go".to_owned())],
            vec![("other".to_owned(), survivor)],
        )
        .expect("second executor registers");
    let mut h = Harness::new(k);
    for right in ["delete", "stop", "run", "reincarnate"] {
        h.allow(root, dead, right).expect("host root grant");
    }
    Fixture { h, root, survivor, dead, dead_id, first, second }
}

/// The operations an executor's `run` tool actually advertises.
fn menu(f: &mut Fixture, executor: Handle, now: u64) -> Vec<String> {
    let turn = f
        .h
        .kernel_mut()
        .trigger(executor, Event::External, now, || true)
        .expect("executor turn starts");
    let body = f
        .h
        .kernel()
        .responses_request(&turn, now, Window::new(1).snapshot(), |_| None)
        .expect("executor request builds");
    let names: Vec<String> = body["tools"][0]["parameters"]["properties"]["op"]["enum"]
        .as_array()
        .expect("run op enum")
        .iter()
        .map(|name| name.as_str().expect("op name").to_owned())
        .collect();
    f.h.kernel_mut().fail(turn);
    names
}

fn run_command(command: &str, program_target: bool) -> Fixture {
    let mut f = fixture(program_target);
    let first = f.first;
    let second = f.second;
    assert_eq!(menu(&mut f, first, NOW), vec!["dead", "live"]);
    assert_eq!(menu(&mut f, second, NOW), vec!["other"]);
    let mut turn = f
        .h
        .kernel_mut()
        .trigger(
            f.root,
            Event::ExternalChannel { channel: "host".to_owned() },
            NOW,
            || true,
        )
        .expect("root turn starts");
    let command = command.replace("{dead}", &f.dead_id);
    f.h.tg(&mut turn, &command, NOW + 1).unwrap_or_else(|e| {
        panic!("{command}: {e:?}");
    });
    f.h.kernel_mut().fail(turn);
    // The retired route is gone; the surviving route and the other
    // executor's route stay exactly as they were.
    assert_eq!(menu(&mut f, first, NOW + 2), vec!["live"], "{command}");
    assert_eq!(menu(&mut f, second, NOW + 2), vec!["other"], "{command}");
    f
}

#[test]
fn delete_removes_routes_to_the_retired_handle() {
    let f = run_command("delete {dead}", false);
    assert!(f.h.kernel().config(f.survivor).is_some(), "the surviving endpoint stays");
    assert!(f.h.kernel().config(f.dead).is_none(), "the deleted endpoint is gone");
}

#[test]
fn stop_all_removes_routes_to_the_retired_handle() {
    let f = run_command("stop {dead} all", false);
    assert!(f.h.kernel().config(f.survivor).is_some(), "the surviving endpoint stays");
    assert!(f.h.kernel().config(f.dead).is_none(), "the stopped endpoint is gone");
}

#[test]
fn run_capability_revocation_that_ends_the_instance_removes_its_routes() {
    let f = run_command("revoke {dead} run", true);
    assert!(f.h.kernel().config(f.survivor).is_some(), "the surviving endpoint stays");
    assert!(f.h.kernel().config(f.dead).is_none(), "the ended endpoint is gone");
}

#[test]
fn reincarnate_removes_routes_to_the_old_generation() {
    let f = run_command("reincarnate {dead} {\"identity\":{\"owner\":\"T1\"}}", false);
    assert!(f.h.kernel().config(f.survivor).is_some(), "the surviving endpoint stays");
    assert!(f.h.kernel().config(f.dead).is_none(), "the old generation is retired");
}
