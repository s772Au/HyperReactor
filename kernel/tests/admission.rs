use hyperreactor_kernel::{
    Decision, Kernel, Rights,
    admission::{Limits, Refusal},
    harness::Harness,
    triggers::*,
};

const S: u64 = 1_000_000;
fn kernel(base: usize) -> Kernel {
    Kernel::with_limits(
        6,
        Limits {
            base_rpm: base + 1,
            hard_rpm: base + 3,
            voice_rpm: 1,
            concurrency: 2,
            voice_slots: 1,
        },
    )
    .unwrap()
}
fn rule(source: Source) -> Trigger {
    Trigger {
        source,
        target: Target::Llm,
        expires_us: u64::MAX,
        max_fires: 10000.try_into().unwrap(),
        policy: None,
    }
}
fn periodic(first_us: u64, period: u64) -> Trigger {
    rule(Source::Periodic {
        first_us,
        period_us: period.try_into().unwrap(),
    })
}
#[test]
fn lend_until_first_deadline_and_protect_next_tick() {
    let mut k = kernel(2);
    let p = k
        .register_trigger(0, Rights::ALL, periodic(50 * S, 30 * S))
        .unwrap();
    assert!(
        k.register_trigger(2, Rights::ALL, periodic(90 * S, 60 * S))
            .is_none()
    );
    let h = k
        .register_trigger(1, Rights::ALL, rule(Source::Condition { cooldown_us: 0 }))
        .unwrap();
    let t = k.trigger(h, Event::Condition(true), 0, || true).unwrap();
    k.finish(t, Decision::Renew);
    assert!(k.trigger(h, Event::Condition(false), 1, || true).is_none());
    assert!(
        k.trigger(h, Event::Condition(true), 2, || panic!())
            .is_none()
    );
    for sec in [50, 80, 110] {
        let t = k.trigger(p, Event::Timer, sec * S, || true).unwrap();
        k.finish(t, Decision::Renew);
    }
}
#[test]
fn intermediate_expiry_matters_even_if_end_fits() {
    let mut k = kernel(2);
    let p = k
        .register_trigger(0, Rights::ALL, periodic(50 * S, 60 * S))
        .unwrap();
    let h = k
        .register_trigger(1, Rights::ALL, rule(Source::External))
        .unwrap();
    let t = k.trigger(h, Event::External, 0, || true).unwrap();
    k.fail(t);
    assert!(k.trigger(h, Event::External, 10 * S, || true).is_none());
    let t = k.trigger(p, Event::Timer, 50 * S, || true).unwrap();
    k.finish(t, Decision::Renew);
    let t = k.trigger(h, Event::External, 60 * S, || true).unwrap();
    k.fail(t);
}
#[test]
fn voice_survives_saturation_and_local_work_bypasses_limits() {
    let mut k = kernel(1);
    let h = k
        .register_trigger(0, Rights::ALL, rule(Source::External))
        .unwrap();
    let v = k
        .register_trigger(1, Rights::ALL, rule(Source::External))
        .unwrap();
    k.bind_voice(v).unwrap();
    assert!(k.trigger(h, Event::External, 0, || false).is_none());
    let a = k.trigger(h, Event::External, 0, || true).unwrap();
    assert!(k.trigger(h, Event::External, 1, || true).is_none());
    let b = k.trigger(v, Event::External, 1, || true).unwrap();
    let local = k
        .register_trigger(
            2,
            Rights::ALL,
            Trigger {
                target: Target::Program(99),
                ..rule(Source::External)
            },
        )
        .unwrap();
    let c = k.trigger(local, Event::External, 1, || panic!()).unwrap();
    k.fail(c);
    k.fail(b);
    assert!(k.trigger(v, Event::External, 2, || true).is_none());
    assert!(k.trigger(h, Event::External, 61 * S, || true).is_none());
    k.fail(a);
    let t = k.trigger(h, Event::External, 61 * S, || true).unwrap();
    k.fail(t);
}
#[test]
fn boost_is_scoped_expires_and_does_not_reset_spending() {
    let mut k = kernel(1);
    let h = k
        .register_trigger(0, Rights::ALL, rule(Source::External))
        .unwrap();
    let other = k
        .register_trigger(1, Rights::ALL, rule(Source::External))
        .unwrap();
    assert!(k.grant_burst(h, 3, 5).is_none());
    k.grant_burst(h, 2, 5).unwrap();
    for n in 0..2 {
        let t = k.trigger(h, Event::External, n, || true).unwrap();
        k.fail(t);
    }
    assert!(k.trigger(other, Event::External, 3, || true).is_none());
    assert!(k.trigger(h, Event::External, 5, || true).is_none());
    k.grant_burst(h, 1, 10).unwrap();
    assert!(k.trigger(h, Event::External, 6, || true).is_none());
    k.grant_burst(h, 2, 10).unwrap();
    let t = k.trigger(h, Event::External, 7, || true).unwrap();
    k.fail(t);
    assert!(k.trigger(h, Event::External, 8, || true).is_none());
}

#[test]
fn a_full_voice_slot_and_a_spent_voice_quota_are_distinct_refusals() {
    let mut k = kernel(1);
    let v = k
        .register_trigger(0, Rights::ALL, rule(Source::External))
        .unwrap();
    k.bind_voice(v).unwrap();
    let t = k.trigger(v, Event::External, 0, || true).unwrap();
    // The one voice slot is held: the next voice event is refused for the slot.
    assert!(k.trigger(v, Event::External, 1, || true).is_none());
    k.fail(t);
    // The slot is free again but the voice minute is spent: the refusal is
    // now for the voice quota, not for the slot.
    assert!(k.trigger(v, Event::External, 2, || true).is_none());
    let refusals = k.take_admission_refusals();
    assert_eq!(refusals.len(), 2, "{refusals:?}");
    assert_eq!(refusals[0].reason, Refusal::Voice);
    assert_eq!(refusals[1].reason, Refusal::VoiceQuota);
    assert_eq!(refusals[0].reason.reason(), "voice quota or slots spent");
    assert_eq!(refusals[1].reason.reason(), "voice quota or slots spent");
    assert_eq!(k.admission_charges(), (1, 2));
    // The real voice refund admits it again once the minute has passed.
    let t = k.trigger(v, Event::External, 60 * S, || true).unwrap();
    k.fail(t);
    assert_eq!(k.admission_charges(), (2, 2));
}

#[test]
fn ten_hz_has_no_spare_even_with_a_skipped_tick() {
    let mut k = kernel(600);
    let p = k
        .register_trigger(0, Rights::ALL, periodic(0, 100_000))
        .unwrap();
    let h = k
        .register_trigger(1, Rights::ALL, rule(Source::External))
        .unwrap();
    assert!(k.trigger(p, Event::Timer, 0, || false).is_none());
    assert!(k.trigger(h, Event::External, 1, || true).is_none());
    for n in 1..=1200 {
        let t = k.trigger(p, Event::Timer, n * 100_000, || true).unwrap();
        k.finish(t, Decision::Renew);
    }
}
#[test]
fn equal_period_legacy_triggers_share_a_slot_without_starvation() {
    let mut k = Kernel::with_limits(
        2,
        Limits {
            base_rpm: 2,
            hard_rpm: 2,
            voice_rpm: 0,
            concurrency: 1,
            voice_slots: 0,
        },
    )
    .expect("two-minute-rate triggers fit the shared RPM");
    let a = k.register_trigger(0, Rights::ALL, periodic(0, 120 * S)).unwrap();
    let b = k.register_trigger(1, Rights::ALL, periodic(0, 120 * S)).unwrap();
    let mut h = Harness::new(k);
    for cycle in 0..3u64 {
        let at = cycle * 120 * S;
        let mut fired_here = 0;
        loop {
            let mut turns = h.ready(at, |_| true).expect("monotonic clock");
            if turns.is_empty() {
                break;
            }
            for turn in turns.drain(..) {
                fired_here += 1;
                h.kernel_mut().finish(turn, Decision::Renew);
            }
        }
        assert_eq!(fired_here, 2, "both equal-period triggers must fire in cycle {cycle}");
    }
    let kernel = h.kernel();
    assert_eq!(kernel.state(a).unwrap().fires(), 3);
    assert_eq!(kernel.state(b).unwrap().fires(), 3);
}
#[test]
fn model_slot_returns_on_stream_end_only_once() {
    use hyperreactor_kernel::{timing::Window, tools::Action};
    let mut k = kernel(10);
    let h = k
        .register_trigger(0, Rights::ALL, rule(Source::External))
        .unwrap();
    let a = k.trigger(h, Event::External, 0, || true).unwrap();
    let s = k.open_stream(a, 0).unwrap();
    k.close_stream(s, 1).unwrap();
    let b = k.trigger(h, Event::External, 1, || true).unwrap();
    let a = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    k.finish(a, Decision::Renew);
    assert!(k.trigger(h, Event::External, 2, || true).is_none());
    let l = k.register(1, Rights::ALL).unwrap();
    assert!(k.dispatch(l).is_none());
    assert!(k.local_signal(l, Action::Click { x: 1, y: 1 }, 2).is_ok());
    k.fail(b);
}

#[test]
fn kernel_slot_and_admission_configuration_validation_matches_the_documented_contract() {
    use hyperreactor_kernel::host::config::{AdmissionConfig, ConfigError, HostConfig};

    let (config, _) = HostConfig::check(r#"{"device":{"url":"about:blank"}}"#, 0)
        .unwrap_or_else(|errors| panic!("default configuration: {errors:?}"));
    assert_eq!(config.concurrency.slots, 16);
    assert_eq!(config.concurrency.admission, None);
    assert_eq!(config.concurrency.receipt_limit, 1024);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"admission":null}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("null admission: {errors:?}"));
    assert_eq!(config.concurrency.admission, None);

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"admission":{}}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("default admission: {errors:?}"));
    assert_eq!(
        config.concurrency.admission,
        Some(AdmissionConfig {
            base_rpm: 60,
            hard_rpm: 90,
            voice_rpm: 0,
            concurrency: 4,
            voice_slots: 0,
        })
    );

    // Each documented endpoint is inclusive: one slot, equal base/hard RPM,
    // equal voice/base RPM, and equal voice slots/concurrency are all allowed.
    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":1,"admission":{"base_rpm":1,"hard_rpm":1,"voice_rpm":1,"concurrency":1,"voice_slots":1}},"tools":{"enabled":false}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("minimum bounds: {errors:?}"));
    assert_eq!(config.concurrency.slots, 1);
    assert_eq!(
        config.concurrency.admission,
        Some(AdmissionConfig {
            base_rpm: 1,
            hard_rpm: 1,
            voice_rpm: 1,
            concurrency: 1,
            voice_slots: 1,
        })
    );

    let (config, _) = HostConfig::check(
        r#"{"device":{"url":"about:blank"},"kernel":{"slots":1024}}"#,
        0,
    )
    .unwrap_or_else(|errors| panic!("maximum slots: {errors:?}"));
    assert_eq!(config.concurrency.slots, 1024);

    let rejected = |text: &str| match HostConfig::check(text, 0) {
        Ok(_) => panic!("configuration should be refused: {text}"),
        Err(errors) => errors,
    };

    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"kernel":{"slots":0},"tools":{"enabled":false}}"#
        ),
        vec![ConfigError::new(
            "kernel.slots",
            "the slot count must be between 1 and 1024, got 0"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"kernel":{"slots":1025}}"#),
        vec![ConfigError::new(
            "kernel.slots",
            "the slot count must be between 1 and 1024, got 1025"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"base_rpm":0}}}"#),
        vec![ConfigError::new(
            "kernel.admission.base_rpm",
            "must be at least 1"
        )]
    );
    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"base_rpm":10,"hard_rpm":5}}}"#
        ),
        vec![ConfigError::new(
            "kernel.admission.hard_rpm",
            "hard_rpm 5 is below base_rpm 10"
        )]
    );
    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"base_rpm":10,"voice_rpm":11,"voice_slots":1}}}"#
        ),
        vec![ConfigError::new(
            "kernel.admission.voice_rpm",
            "voice_rpm 11 exceeds base_rpm 10"
        )]
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"concurrency":0}}}"#),
        vec![ConfigError::new(
            "kernel.admission.concurrency",
            "must be at least 1"
        )]
    );
    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"concurrency":2,"voice_rpm":1,"voice_slots":3}}}"#
        ),
        vec![ConfigError::new(
            "kernel.admission.voice_slots",
            "voice_slots 3 exceeds concurrency 2"
        )]
    );
    let half_reserved = vec![ConfigError::new(
        "kernel.admission.voice_slots",
        "the voice reservation needs both voice_rpm and voice_slots, or neither",
    )];
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"voice_rpm":1}}}"#),
        half_reserved
    );
    assert_eq!(
        rejected(r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"voice_slots":1}}}"#),
        half_reserved
    );

    // Independent violations are all reported in one pass, ordered by path.
    assert_eq!(
        rejected(
            r#"{"device":{"url":"about:blank"},"kernel":{"admission":{"base_rpm":0,"hard_rpm":0,"voice_rpm":1,"concurrency":0,"voice_slots":1}}}"#
        ),
        vec![
            ConfigError::new("kernel.admission.base_rpm", "must be at least 1"),
            ConfigError::new("kernel.admission.concurrency", "must be at least 1"),
            ConfigError::new(
                "kernel.admission.voice_rpm",
                "voice_rpm 1 exceeds base_rpm 0"
            ),
            ConfigError::new(
                "kernel.admission.voice_slots",
                "voice_slots 1 exceeds concurrency 0"
            ),
        ]
    );
}

#[test]
fn kernel_with_limits_refuses_the_admission_bounds_the_host_refuses() {
    let baseline = Limits {
        base_rpm: 60,
        hard_rpm: 90,
        voice_rpm: 0,
        concurrency: 4,
        voice_slots: 0,
    };
    assert!(Kernel::with_limits(1, baseline).is_some());

    let tight = Limits {
        base_rpm: 1,
        hard_rpm: 1,
        voice_rpm: 1,
        concurrency: 1,
        voice_slots: 1,
    };
    assert!(Kernel::with_limits(1, tight).is_some());

    for (case, limits) in [
        (
            "base_rpm=0",
            Limits {
                base_rpm: 0,
                ..baseline
            },
        ),
        (
            "hard_rpm below base_rpm",
            Limits {
                hard_rpm: 59,
                ..baseline
            },
        ),
        (
            "voice_rpm above base_rpm",
            Limits {
                voice_rpm: 61,
                voice_slots: 1,
                ..baseline
            },
        ),
        (
            "concurrency=0",
            Limits {
                concurrency: 0,
                ..baseline
            },
        ),
        (
            "voice_slots above concurrency",
            Limits {
                voice_rpm: 10,
                voice_slots: 5,
                ..baseline
            },
        ),
        (
            "voice_rpm without voice_slots",
            Limits {
                voice_rpm: 10,
                ..baseline
            },
        ),
        (
            "voice_slots without voice_rpm",
            Limits {
                voice_slots: 1,
                ..baseline
            },
        ),
    ] {
        assert!(
            Kernel::with_limits(1, limits).is_none(),
            "{case} must be refused"
        );
    }
}
