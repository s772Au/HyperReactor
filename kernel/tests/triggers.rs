use hyperreactor_kernel::{Decision::*, Kernel, Outcome::*, Rights, tools::*, triggers::*};

fn rule(target: Target, source: Source) -> Trigger {
    Trigger {
        target,
        source,
        expires_us: 5000,
        policy: None,
        max_fires: 100.try_into().unwrap(),
    }
}
const P: Target = Target::Program(42);
fn no_model() -> bool {
    panic!("local execution must not consume model quota")
}

#[test]
fn periodic_program_keeps_phase_and_expiry() {
    let mut k = Kernel::new(1);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            rule(
                P,
                Source::Periodic {
                    first_us: 10,
                    period_us: 100.try_into().unwrap(),
                },
            ),
        )
        .unwrap();
    assert!(k.dispatch(h).is_none());
    assert!(k.trigger(h, Event::External, 0, no_model).is_none());
    assert!(k.trigger(h, Event::Timer, 9, no_model).is_none());
    let t = k.trigger(h, Event::Timer, 355, no_model).unwrap();
    assert_eq!(t.target(), P);
    assert_eq!(k.next_due_us(h), Some(410));
    let t = k.open_stream(t, 355).unwrap_err();
    assert_eq!(k.finish(t, Renew), Continued);
    assert!(k.trigger(h, Event::Timer, 409, no_model).is_none());
    assert!(k.trigger(h, Event::Timer, 5000, no_model).is_none());
    assert!(k.register(0, Rights::ALL).is_some());
}

#[test]
fn condition_edge_cooldown_max_and_grace() {
    let mut k = Kernel::new(1);
    let mut config = rule(P, Source::Condition { cooldown_us: 50 });
    config.max_fires = 2.try_into().unwrap();
    let h = k.register_trigger(0, Rights::ALL, config).unwrap();
    let t = k.trigger(h, Event::Condition(true), 0, no_model).unwrap();
    k.finish(t, Renew);
    for (at, v) in [(1, false), (2, true), (50, true), (51, false)] {
        assert!(k.trigger(h, Event::Condition(v), at, no_model).is_none());
    }
    let t = k.trigger(h, Event::Condition(true), 52, no_model).unwrap();
    assert_eq!(k.finish(t, Silent), ScheduleGrace);
    let g = k.trigger(h, Event::Grace, 53, no_model).unwrap();
    assert_eq!(g.target(), P);
    assert_eq!(k.finish(g, Renew), Stopped);
    assert!(k.target(h).is_none());
}

#[test]
fn program_calls_program_then_llm_under_recipient_policy() {
    let mut k = Kernel::new(3);
    let a = k
        .register_trigger(0, Rights::ALL, rule(P, Source::Once { at_us: 1 }))
        .unwrap();
    let b = k
        .register_trigger(
            1,
            Rights::FIRE | Rights::RUN | Rights::SIGNAL | Rights::RENEW,
            rule(Target::Program(9), Source::Signal),
        )
        .unwrap();
    let c = k
        .register_trigger(2, Rights::ALL, rule(Target::Llm, Source::Signal))
        .unwrap();
    let caller = k.trigger(a, Event::Timer, 1, no_model).unwrap();
    assert!(k.signal(&caller, b, 2, |_, _| false, no_model).is_none());
    let child = k
        .signal(&caller, b, 2, |x, y| x == a && y == b, no_model)
        .unwrap();
    assert_eq!(child.target(), Target::Program(9));
    assert!(k.signal(&child, c, 2, |_, _| true, || false).is_none());
    let model = k.signal(&child, c, 3, |_, _| true, || true).unwrap();
    assert_eq!(model.target(), Target::Llm);
    k.revoke(None, a, Rights::SIGNAL, |_, _, _| true);
    assert!(k.signal(&caller, b, 3, |_, _| true, no_model).is_none());
    let s = k
        .program_action(child, Action::Click { x: 1, y: 2 }, 4)
        .unwrap();
    assert!(k.next_job(4).unwrap().is_none());
    assert_eq!(k.collect_program(s, Renew), Ok((Status::Denied, Continued)));
    assert_eq!(k.finish(caller, Renew), Stopped);
    k.finish(model, Renew);
}

#[test]
fn program_shares_model_resources_and_revocation() {
    let mut k = Kernel::new(2);
    let a = k
        .register_trigger(0, Rights::ALL, rule(Target::Llm, Source::External))
        .unwrap();
    let b = k
        .register_trigger(1, Rights::ALL, rule(P, Source::Signal))
        .unwrap();
    let model = k.trigger(a, Event::External, 0, || true).unwrap();
    let prog = k.signal(&model, b, 1, |_, _| true, no_model).unwrap();
    let s = k.open_stream(model, 1).unwrap();
    k.tool_chunk(s, 1, br#"{"action":"capture"}"#, true, 1)
        .unwrap();
    let j = k.next_job(1).unwrap().unwrap();
    let local = k.program_action(prog, Action::Capture, 1).unwrap();
    assert!(k.next_job(1).unwrap().is_none());
    assert_eq!(k.collect_program(local, Renew), Err(Error::Busy));
    k.revoke(None, b, Rights::VIEW, |_, _, _| true);
    k.job_done(j.ticket, true, 2).unwrap();
    assert!(k.next_job(2).unwrap().is_none());
    assert_eq!(
        k.collect_program(local, Renew),
        Ok((Status::Denied, Continued))
    );
}

#[test]
fn bounded_signal_cycle_and_stale_routes() {
    let mut k = Kernel::new(2);
    let a = k
        .register_trigger(0, Rights::ALL, rule(P, Source::External))
        .unwrap();
    let b = k
        .register_trigger(1, Rights::ALL, rule(P, Source::Signal))
        .unwrap();
    let mut t = k.trigger(a, Event::External, 0, no_model).unwrap();
    for n in 1..=16 {
        let next = k.signal(&t, b, n, |_, _| true, no_model).unwrap();
        k.finish(t, Renew);
        t = next;
    }
    assert!(k.signal(&t, b, 17, |_, _| true, no_model).is_none());
    k.finish(t, Renew);
    k.expire(5000);
    let new = k
        .register_trigger(1, Rights::ALL, rule(P, Source::Signal))
        .unwrap();
    assert_ne!(new, b);
    assert_eq!(k.target(b), None);
}
