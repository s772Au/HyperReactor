use hyperreactor_kernel::{
    Decision, Kernel, Rights,
    admission::{Limits, Refusal},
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
