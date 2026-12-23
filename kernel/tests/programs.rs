use hyperreactor_kernel::{Decision::*, Kernel, Rights, programs::*, triggers::*};
fn limits(cap: usize) -> Limits {
    Limits {
        concurrency: cap.try_into().unwrap(),
        pending_per_trigger: 2.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::FIRE | Rights::RUN | Rights::RENEW,
    }
}
fn cfg(policy: Option<Policy>) -> Trigger {
    Trigger {
        target: Target::Program(9),
        policy,
        source: Source::External,
        expires_us: 500,
        max_fires: 50.try_into().unwrap(),
    }
}
#[expect(
    clippy::result_large_err,
    reason = "exercise the kernel retry API without boxing"
)]
fn add(k: &mut Kernel, h: hyperreactor_kernel::Handle, n: u64) -> Result<Option<u64>, Invocation> {
    let turn = k.trigger(h, Event::External, n, || unreachable!()).unwrap();
    k.enqueue_program(Invocation { turn, event: n })
}
fn pop(k: &mut Kernel) -> Option<Invocation> {
    k.next_program(9, 80, |_| panic!())
}
#[test]
fn latest_coalesces_only_own_pending_events_and_ordered_is_serial() {
    let mut k = Kernel::new(2);
    assert!(k.install_program(9, limits(3)));
    let frames = k
        .register_trigger(0, limits(1).rights, cfg(Some(Policy::Latest)))
        .unwrap();
    let signals = k.register_trigger(1, limits(1).rights, cfg(None)).unwrap();
    add(&mut k, frames, 1).unwrap();
    let f = pop(&mut k).unwrap();
    add(&mut k, frames, 2).unwrap();
    add(&mut k, signals, 3).unwrap();
    assert_eq!(add(&mut k, frames, 4).unwrap(), Some(2));
    add(&mut k, signals, 5).unwrap();
    let s = pop(&mut k).unwrap();
    assert_eq!(s.event, 3);
    assert!(pop(&mut k).is_none());
    k.finish(f.turn, Renew);
    let fresh = pop(&mut k).unwrap();
    assert_eq!(fresh.event, 4);
    k.finish(s.turn, Renew);
    assert_eq!(pop(&mut k).unwrap().event, 5);
}
#[test]
fn parallel_is_bounded_and_overflow_returns_original() {
    let mut k = Kernel::new(1);
    k.install_program(9, limits(2));
    let h = k
        .register_trigger(0, limits(1).rights, cfg(Some(Policy::Parallel)))
        .unwrap();
    add(&mut k, h, 1).unwrap();
    add(&mut k, h, 2).unwrap();
    let held = add(&mut k, h, 3).unwrap_err();
    assert_eq!(held.event, 3);
    let one = pop(&mut k).unwrap();
    let two = pop(&mut k).unwrap();
    k.enqueue_program(held).unwrap();
    assert!(pop(&mut k).is_none());
    k.fail(two.turn);
    assert_eq!(pop(&mut k).unwrap().event, 3);
    k.finish(one.turn, Renew);
}
#[test]
fn serial_program_cannot_be_overridden_and_queued_revoke_recycles_events() {
    let mut k = Kernel::new(2);
    k.install_program(9, limits(1));
    assert!(k.register_trigger(0, Rights::ALL, cfg(None)).is_none());
    let a = k
        .register_trigger(0, limits(1).rights, cfg(Some(Policy::Parallel)))
        .unwrap();
    let b = k.register_trigger(1, limits(1).rights, cfg(None)).unwrap();
    add(&mut k, a, 1).unwrap();
    add(&mut k, b, 2).unwrap();
    let active = pop(&mut k).unwrap();
    assert!(pop(&mut k).is_none());
    k.revoke(None, b, Rights::FIRE, |_, _, _| true);
    let mut cancelled = vec![];
    assert!(k.next_program(9, 100, |id| cancelled.push(id)).is_none());
    assert_eq!(cancelled, vec![2]);
    k.finish(active.turn, Renew);
    assert!(k.register_trigger(1, limits(1).rights, cfg(None)).is_some());
}
#[cfg(windows)]
#[test]
fn denied_before_writing_source() {
    use hyperreactor_kernel::{managed::*, native::Language};
    let r = prepare_trusted(
        Submission {
            source: String::new(),
            language: Language::Rust,
            requested: limits(3),
        },
        limits(1),
        Runtime::AppContainer,
        std::path::Path::new("unused"),
    );
    assert!(matches!(r,Err(e) if e.kind()==std::io::ErrorKind::PermissionDenied));
}
#[test]
fn exclusive_lane_needs_the_whole_program_and_blocks_every_other_lane() {
    let mut k = Kernel::new(3);
    assert!(k.install_program(9, limits(3)));
    let exclusive = k
        .register_trigger(0, limits(1).rights, cfg(Some(Policy::Exclusive)))
        .unwrap();
    let parallel = k
        .register_trigger(1, limits(1).rights, cfg(Some(Policy::Parallel)))
        .unwrap();
    let ordered = k.register_trigger(2, limits(1).rights, cfg(Some(Policy::Ordered))).unwrap();

    // A parallel call is already in flight when the exclusive lane arrives.
    add(&mut k, parallel, 1).unwrap();
    let first = pop(&mut k).unwrap();
    add(&mut k, exclusive, 2).unwrap();
    add(&mut k, parallel, 3).unwrap();
    add(&mut k, ordered, 4).unwrap();
    // The exclusive lane waits for the running call and blocks every later
    // lane, even a parallel one with a free concurrency slot.
    assert!(pop(&mut k).is_none());
    k.finish(first.turn, Renew);
    let ex = pop(&mut k).expect("the waiting exclusive lane runs when the program is idle");
    assert_eq!(ex.event, 2);
    // While the exclusive lane runs, nothing else may dequeue.
    assert!(pop(&mut k).is_none());
    k.finish(ex.turn, Renew);
    // The lanes that queued behind it are still there, in arrival order.
    assert_eq!(pop(&mut k).unwrap().event, 3);
}
#[test]
fn an_exclusive_lane_waits_behind_the_program_and_keeps_its_fifo_position() {
    let mut k = Kernel::new(2);
    assert!(k.install_program(9, limits(3)));
    let exclusive = k
        .register_trigger(0, limits(1).rights, cfg(Some(Policy::Exclusive)))
        .unwrap();
    let parallel = k
        .register_trigger(1, limits(1).rights, cfg(Some(Policy::Parallel)))
        .unwrap();
    add(&mut k, parallel, 1).unwrap();
    let first = pop(&mut k).unwrap();
    // The exclusive lane queues behind the running call. A later parallel
    // call must not overtake it: the exclusive lane is the barrier.
    add(&mut k, exclusive, 2).unwrap();
    add(&mut k, parallel, 3).unwrap();
    assert!(pop(&mut k).is_none());
    k.finish(first.turn, Renew);
    let ex = pop(&mut k).unwrap();
    assert_eq!(ex.event, 2);
    assert!(pop(&mut k).is_none());
    k.finish(ex.turn, Renew);
    let rest = pop(&mut k).unwrap();
    assert_eq!(rest.event, 3);
    k.finish(rest.turn, Renew);
}
#[cfg(windows)]
#[test]
#[ignore = "compiles and launches two trusted fixtures"]
fn deploy_trusted_sources() {
    use hyperreactor_kernel::{managed::*, native::Language};
    use std::{
        io::{BufRead, BufReader, Write},
        time::{SystemTime, UNIX_EPOCH},
    };
    for (language, source) in [
        (
            Language::Rust,
            concat!(
                "const _: () = assert!(option_env!(\"CARGO_MANIFEST_DIR\").is_none());\n",
                include_str!("../examples/workers/threshold.rs")
            ),
        ),
        (
            Language::Cpp,
            include_str!("../examples/workers/threshold.cpp"),
        ),
    ] {
        let dir = std::path::Path::new("target").join(format!(
            "deployment-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let prepared = prepare_trusted(
            Submission {
                source: source.to_owned(),
                language,
                requested: limits(1),
            },
            limits(1),
            Runtime::TrustedLowIntegrity,
            &dir,
        )
        .unwrap()
        .join()
        .unwrap()
        .unwrap();
        let mut k = Kernel::new(1);
        let mut worker = prepared.activate(&mut k, 9).unwrap();
        let h = k.register_trigger(0, limits(1).rights, cfg(None)).unwrap();
        add(&mut k, h, 200).unwrap();
        let req = k.next_program(9, 200, |_| panic!()).unwrap();
        writeln!(worker.input, "{}", req.event).unwrap();
        worker.input.flush().unwrap();
        let mut result = String::new();
        BufReader::new(&mut worker.output)
            .read_line(&mut result)
            .unwrap();
        assert_eq!(result.trim(), "hit");
        k.finish(req.turn, Renew);
    }
}
