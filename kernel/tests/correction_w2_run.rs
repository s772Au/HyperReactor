//! W2.2 edge: a model -> program switch parked while a model round is in
//! flight, then RUN revoked during the drain. The revocation is monotonic in
//! the generation: the old target cannot restart and the parked program target
//! never acquires RUN; the generation ends Revoked when the old round returns.

use hyperreactor_kernel::{
    Kernel, Rights, Ring,
    contract::{
        Status, TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, ProgramRef, RpmClass, SourceKind, TargetKind},
        perm::Verb,
    },
    entries::{Access, Builtin, Entry},
    harness::{Error as HError, Harness, schema},
    inference::Protocol,
    programs,
    prompt::{CachePoint, Offer},
    triggers::{Event, Target},
};
use serde_json::json;
use std::sync::Arc;

const NOW: u64 = 1_000_000;

fn install_program(k: &mut Kernel, id: u64) {
    assert!(k.install_program(
        id,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    for name in ["predict", "reset"] {
        assert!(k.export(
            id,
            name,
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            },
        ).is_some());
    }
}

fn model_config(channel: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec { channel: channel.into() });
    c.target.kind = TargetKind::Llm;
    c.limits.budget.rpm_class = RpmClass::Shared;
    c.limits.max_fires = Some(50);
    c.limits.expires_at_us = Some(20_000_000);
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "go".into(),
        ..Default::default()
    }];
    c.input.tools.core = true;
    c.input.tools.tail = vec!["click".into(), "speak".into()];
    c
}

fn point() -> Arc<CachePoint> {
    CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap()
}

fn manage(
    h: &mut Harness,
    manager: hyperreactor_kernel::Handle,
    line: &str,
    now: u64,
) -> Result<serde_json::Value, HError> {
    let mut t = h
        .kernel_mut()
        .trigger(
            manager,
            Event::ExternalChannel { channel: "host".into() },
            now,
            || true,
        )
        .expect("a manager round");
    let out = h.tg(&mut t, line, now);
    h.kernel_mut().fail(t);
    out
}

#[test]
fn w2_2_model_to_program_parked_revoke_run_blocks_new_target_and_old_restart() {
    let mut k = Kernel::new(8);
    install_program(&mut k, 17);
    k.define_tool("click", Offer::Direct(Builtin::Click));
    let manager = k
        .register_config(0, Ring::System, Rights::ALL, Arc::new(model_config("host")), 0)
        .unwrap();
    assert!(k.bind_config_prompt(manager, point()));
    // Real model registration rights: a model target does not hold RUN.
    let target = k
        .register_config(
            1,
            Ring::System,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::HID,
            Arc::new(model_config("target")),
            0,
        )
        .unwrap();
    assert!(k.bind_config_prompt(target, point()));
    let mut h = Harness::new(k);
    for op in [
        "read", "write:target", "stop", "run", "revoke", "fire", "renew", "commit",
    ] {
        h.allow(manager, target, op).unwrap();
    }
    assert!(!h.kernel().permits(target, Rights::RUN));
    let old = h
        .kernel_mut()
        .trigger(
            target,
            Event::ExternalChannel { channel: "target".into() },
            NOW,
            || true,
        )
        .unwrap();
    assert_eq!(old.target(), Target::Llm);
    // Park the program replacement behind the in-flight model round.
    let switched = manage(
        &mut h,
        manager,
        r#"set T2 {"target":{"kind":"program","program":{"id":17,"version":null,"function":"predict"},"policy":"ordered"}}"#,
        NOW + 1,
    );
    assert_eq!(switched, Ok(json!(true)), "parked switch: {switched:?}");
    assert_eq!(h.kernel().state(target).unwrap().status(), Status::Draining);
    assert_eq!(h.kernel().config(target).unwrap().target.kind, TargetKind::Llm);
    // Revoke RUN while the kernel slot is still a model target: the command
    // reports no bit taken (the model held none) but is recorded for this
    // generation.
    let revoked = manage(&mut h, manager, "revoke T2 run", NOW + 2);
    match revoked {
        Ok(value) => {
            assert_eq!(value["ok"], json!(true));
            assert_eq!(value["id"], json!("T2"));
            assert_eq!(value["revoked"], json!([]));
            assert_eq!(value["note"], json!("the instance holds none of them"));
        }
        other => panic!("revoke RUN on model: {other:?}"),
    }
    // The old model round is still in flight under its original configuration.
    assert_eq!(h.kernel().config(target).unwrap().target.kind, TargetKind::Llm);
    assert_eq!(old.target(), Target::Llm);
    assert!(
        h.kernel_mut()
            .trigger(target, Event::ExternalChannel { channel: "target".into() }, NOW + 3, || true)
            .is_none()
    );
    // When the old round returns, pending cannot install a program target
    // without the revoked RUN: the generation ends, not the old round.
    let outcome = h.kernel_mut().finish(old, hyperreactor_kernel::Decision::Renew);
    assert!(
        matches!(outcome, hyperreactor_kernel::Outcome::Stale | hyperreactor_kernel::Outcome::Stopped),
        "outcome: {outcome:?}"
    );
    assert_eq!(
        h.kernel().state(target).map(|s| s.status()),
        Some(Status::Revoked),
        "the generation ended because its program target cannot get RUN"
    );
    assert!(h.resolve("T2").is_err(), "the old handle cannot restart");
    assert!(!h.kernel().permits(target, Rights::RUN));
    assert!(!h.kernel().permits(target, Rights::FIRE));
    assert!(
        h.kernel_mut()
            .trigger(target, Event::ExternalChannel { channel: "target".into() }, NOW + 4, || true)
            .is_none(),
        "neither the old model target nor the parked program target may start"
    );
    // A later switch in the same generation (a fresh model instance is needed
    // because this one ended) is not silently granted RUN either.
    let mut k2 = Kernel::new(4);
    install_program(&mut k2, 17);
    let m = k2
        .register_config(0, Ring::System, Rights::ALL, Arc::new(model_config("host")), 0)
        .unwrap();
    let t2 = k2
        .register_config(
            1,
            Ring::System,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::HID,
            Arc::new(model_config("target")),
            0,
        )
        .unwrap();
    let mut h2 = Harness::new(k2);
    for op in ["read", "write:target", "revoke", "stop", "run", "fire", "renew", "commit"] {
        h2.allow(m, t2, op).unwrap();
    }
    assert!(manage(&mut h2, m, "revoke T2 run", NOW).is_ok());
    let switch = manage(
        &mut h2,
        m,
        r#"set T2 {"target":{"kind":"program","program":{"id":17,"version":null,"function":"predict"},"policy":"ordered"}}"#,
        NOW + 1,
    );
    assert_eq!(switch, Err(HError::Invalid), "switch after revoked RUN must be refused");
    assert_eq!(h2.kernel().config(t2).unwrap().target.kind, TargetKind::Llm);
    assert!(!h2.kernel().permits(t2, Rights::RUN));
    let _ = (Verb::Run, NOW);
}
