//! Turns dispatched without a trigger must carry the emission time the host
//! injected. A zero stamp puts every freshness deadline in the past.
use hyperreactor_kernel::{Decision, Kernel, Outcome, Rights};

#[test]
fn dispatch_stamps_the_latest_host_time() {
    let mut k = Kernel::new(2);
    let a = k.register(0, Rights::ALL).unwrap();
    let b = k.register(1, Rights::ALL).unwrap();
    k.expire(1_000);
    let t = k.dispatch(a).unwrap();
    assert_eq!(t.fired_us(), 1_000);
    let g = k.dispatch(b).unwrap();
    assert_eq!(g.fired_us(), 1_000);
    k.expire(2_500);
    assert_eq!(k.finish(g, Decision::Silent), Outcome::ScheduleGrace);
    let grace = k.dispatch_grace(b).unwrap();
    assert_eq!(grace.fired_us(), 2_500);
    assert_eq!(k.finish(grace, Decision::Silent), Outcome::Stopped);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
}

#[test]
fn a_trigger_keeps_its_own_emission_time() {
    use hyperreactor_kernel::triggers::{Event, Source, Target, Trigger};
    let mut k = Kernel::new(1);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                policy: None,
                expires_us: 10_000,
                max_fires: 4.try_into().unwrap(),
            },
        )
        .unwrap();
    k.expire(9_000);
    let t = k.trigger(h, Event::External, 500, || true).unwrap();
    assert_eq!(t.fired_us(), 500);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
}
