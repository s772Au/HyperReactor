//! Semantics of the absolute-deadline wait: what it returns, and when.
//!
//! Every expectation below is analytic — a return value, and a bound on how
//! long the call took. Timing bounds are loose on purpose: the machine runs
//! other builds, so "late" means a hang or a regression, not a millisecond.
//!
//! A resume from system sleep cannot be forced from a test. What the wait
//! promises after any gap — a resume, a suspended thread, a debugger stop — is
//! that the next pass compares the monotonic clock with the absolute deadline:
//! an expired deadline returns `Timeout` at once, an unexpired one keeps
//! waiting for the time that is left. It never returns early and never hangs.
use hyperreactor_kernel::wait::{Backend, DeadlineWait, Fault, WaitOptions, WaitOutcome};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How late a wait may be on a busy machine. A wait may never be early.
const SLACK: Duration = Duration::from_millis(250);

/// How late a wait may be when an early pass has to be absorbed. Tighter than
/// [`SLACK`], and below the 200 ms an un-recomputed remaining would add.
const EARLY_SLACK: Duration = Duration::from_millis(120);

/// Every backend that has to keep the same semantics.
fn handles() -> Vec<(&'static str, DeadlineWait)> {
    let mut handles = vec![
        ("default", DeadlineWait::new()),
        ("portable", DeadlineWait::with_options(WaitOptions::portable())),
    ];
    #[cfg(windows)]
    handles.push((
        "ordinary timer",
        DeadlineWait::with_options(WaitOptions {
            high_resolution: false,
            native_timer: true,
        }),
    ));
    handles
}

#[test]
fn a_deadline_without_notification_returns_at_the_deadline() {
    for (name, w) in handles() {
        for ms in [1u64, 20, 100] {
            let seen = w.generation();
            let start = Instant::now();
            let outcome = w.wait_until(start + Duration::from_millis(ms), seen);
            let elapsed = start.elapsed();
            assert_eq!(outcome, WaitOutcome::Timeout, "{name}, {ms} ms");
            assert!(
                elapsed >= Duration::from_millis(ms),
                "{name}, {ms} ms: returned early after {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_millis(ms) + SLACK,
                "{name}, {ms} ms: returned late after {elapsed:?}"
            );
            assert_eq!(
                w.generation(),
                seen,
                "{name}, {ms} ms: a timeout changed the generation"
            );
        }
    }
}

#[test]
fn the_deadline_is_absolute_not_measured_from_entry() {
    for (name, w) in handles() {
        let seen = w.generation();
        let base = Instant::now();
        let deadline = base + Duration::from_millis(80);
        thread::sleep(Duration::from_millis(40));
        let outcome = w.wait_until(deadline, seen);
        assert_eq!(outcome, WaitOutcome::Timeout, "{name}");
        assert!(
            base.elapsed() >= Duration::from_millis(80),
            "{name}: returned early after {:?}",
            base.elapsed()
        );
        assert!(
            base.elapsed() < Duration::from_millis(80) + SLACK,
            "{name}: returned late after {:?}",
            base.elapsed()
        );
    }
}

/// The wait reports `Timeout` only when no notification had completed by the
/// time it gave up: a notification that completed before the deadline can
/// never be reported as a timeout. A notification that completes after the
/// deadline may still be seen, because every pass compares the generation
/// before the deadline, so both outcomes are correct in that case — and the
/// notification is never dropped either way.
#[test]
fn a_notification_racing_the_deadline_is_never_lost() {
    for (name, w) in handles() {
        for ms in [1u64, 20, 100] {
            let w = Arc::new(w.clone());
            let seen = w.generation();
            let start = Instant::now();
            let deadline = start + Duration::from_millis(ms);
            let notifier = {
                let w = Arc::clone(&w);
                thread::spawn(move || {
                    thread::sleep(Duration::from_micros(ms * 500));
                    w.wake();
                    Instant::now()
                })
            };
            let outcome = w.wait_until(deadline, seen);
            let elapsed = start.elapsed();
            let woken_at = notifier.join().unwrap();
            assert!(
                elapsed < Duration::from_millis(ms) + SLACK,
                "{name}, {ms} ms: returned late after {elapsed:?}"
            );
            if woken_at < deadline {
                assert_eq!(
                    outcome,
                    WaitOutcome::Woken,
                    "{name}, {ms} ms: a notification that completed before the deadline was lost"
                );
            }
            if outcome == WaitOutcome::Timeout {
                assert!(
                    woken_at >= deadline,
                    "{name}, {ms} ms: a timeout was reported for a notification that completed before the deadline"
                );
            }
            // Whatever the order was, a waiter that has not seen the
            // notification still sees it.
            let late = Instant::now();
            assert_eq!(
                w.wait_until(late + Duration::from_secs(30), seen),
                WaitOutcome::Woken,
                "{name}, {ms} ms: the notification is gone"
            );
            assert!(
                late.elapsed() < SLACK,
                "{name}, {ms} ms: the notification was not delivered at once"
            );
        }
    }
}

#[test]
fn a_wake_before_the_deadline_returns_at_once() {
    for (name, w) in handles() {
        let w = Arc::new(w);
        let seen = w.generation();
        let start = Instant::now();
        let waiter = {
            let w = Arc::clone(&w);
            thread::spawn(move || {
                (
                    w.wait_until(start + Duration::from_secs(30), seen),
                    start.elapsed(),
                )
            })
        };
        thread::sleep(Duration::from_millis(30));
        w.wake();
        let (outcome, elapsed) = waiter.join().unwrap();
        assert_eq!(outcome, WaitOutcome::Woken, "{name}");
        assert!(
            elapsed < Duration::from_secs(5),
            "{name}: a wake did not end the wait, {elapsed:?}"
        );
        assert_ne!(w.generation(), seen, "{name}");
    }
}

#[test]
fn two_wakes_before_a_wait_are_both_visible() {
    for (name, w) in handles() {
        let seen = w.generation();
        w.wake();
        w.wake();
        assert_eq!(w.generation(), seen.wrapping_add(2), "{name}");
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_secs(30), seen),
            WaitOutcome::Woken,
            "{name}"
        );
        assert!(t.elapsed() < SLACK, "{name}: {t:?}");
        // A waiter that starts from the current generation is not disturbed by
        // the two wakes it has already accounted for.
        let current = w.generation();
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_millis(20), current),
            WaitOutcome::Timeout,
            "{name}"
        );
        assert!(
            t.elapsed() >= Duration::from_millis(20)
                && t.elapsed() < Duration::from_millis(20) + SLACK,
            "{name}: {:?}",
            t.elapsed()
        );
    }
}

#[test]
fn a_second_wake_while_blocked_is_not_swallowed() {
    for (name, w) in handles() {
        let w = Arc::new(w);
        let seen = w.generation();
        let start = Instant::now();
        let waiter = {
            let w = Arc::clone(&w);
            thread::spawn(move || w.wait_until(start + Duration::from_secs(30), seen))
        };
        thread::sleep(Duration::from_millis(30));
        w.wake();
        let between = w.generation();
        w.wake();
        assert_eq!(waiter.join().unwrap(), WaitOutcome::Woken, "{name}");
        assert_eq!(w.generation(), seen.wrapping_add(2), "{name}");
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_secs(30), between),
            WaitOutcome::Woken,
            "{name}: the second wake was swallowed"
        );
        assert!(t.elapsed() < SLACK, "{name}");
    }
}

#[test]
fn a_notification_before_the_wait_is_not_lost() {
    for (name, w) in handles() {
        let seen = w.generation();
        w.wake();
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_secs(30), seen),
            WaitOutcome::Woken,
            "{name}"
        );
        assert!(t.elapsed() < SLACK, "{name}");
        // The generation is compared before the deadline, so a notification
        // wins over a deadline that has already passed.
        let seen = w.generation();
        w.wake();
        let deadline = Instant::now();
        thread::sleep(Duration::from_millis(5));
        let t = Instant::now();
        assert_eq!(w.wait_until(deadline, seen), WaitOutcome::Woken, "{name}");
        assert!(t.elapsed() < SLACK, "{name}");
    }
}

#[test]
fn a_new_deadline_replaces_the_old_one() {
    for (name, w) in handles() {
        let w = Arc::new(w);
        let seen = w.generation();
        let start = Instant::now();
        let waiter = {
            let w = Arc::clone(&w);
            thread::spawn(move || w.wait_until(start + Duration::from_secs(30), seen))
        };
        thread::sleep(Duration::from_millis(20));
        w.wake();
        assert_eq!(waiter.join().unwrap(), WaitOutcome::Woken, "{name}");

        // A shorter deadline on the same handle.
        let seen = w.generation();
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_millis(30), seen),
            WaitOutcome::Timeout,
            "{name}"
        );
        assert!(
            t.elapsed() >= Duration::from_millis(30)
                && t.elapsed() < Duration::from_millis(30) + SLACK,
            "{name}: {:?}",
            t.elapsed()
        );

        // A longer one.
        let seen = w.generation();
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_millis(80), seen),
            WaitOutcome::Timeout,
            "{name}"
        );
        assert!(
            t.elapsed() >= Duration::from_millis(80)
                && t.elapsed() < Duration::from_millis(80) + SLACK,
            "{name}: {:?}",
            t.elapsed()
        );
    }
}

#[test]
fn stop_is_sticky() {
    for (name, w) in handles() {
        let w = Arc::new(w);
        assert!(!w.is_stopped(), "{name}");
        let seen = w.generation();
        let start = Instant::now();
        let waiter = {
            let w = Arc::clone(&w);
            thread::spawn(move || w.wait_until(start + Duration::from_secs(30), seen))
        };
        thread::sleep(Duration::from_millis(20));
        w.stop();
        assert_eq!(waiter.join().unwrap(), WaitOutcome::Stopped, "{name}");
        assert!(w.is_stopped(), "{name}");
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_secs(30), w.generation()),
            WaitOutcome::Stopped,
            "{name}"
        );
        assert!(t.elapsed() < SLACK, "{name}");
        assert_eq!(w.wait(w.generation()), WaitOutcome::Stopped, "{name}");
        // A stop also answers a waiter whose generation is stale.
        assert_eq!(
            w.wait_until(t + Duration::from_secs(30), seen),
            WaitOutcome::Stopped,
            "{name}"
        );
    }
}

#[test]
fn a_zero_length_deadline_returns_at_once() {
    for (name, w) in handles() {
        let seen = w.generation();
        let t = Instant::now();
        assert_eq!(w.wait_until(t, seen), WaitOutcome::Timeout, "{name}");
        assert!(t.elapsed() < SLACK, "{name}");
        assert_eq!(w.generation(), seen, "{name}");
    }
}

#[test]
fn a_deadline_that_has_passed_returns_at_once() {
    for (name, w) in handles() {
        let seen = w.generation();
        let deadline = Instant::now();
        thread::sleep(Duration::from_millis(5));
        let t = Instant::now();
        assert_eq!(w.wait_until(deadline, seen), WaitOutcome::Timeout, "{name}");
        assert!(t.elapsed() < SLACK, "{name}");
    }
}

/// The stand-in for a resume from sleep: the thread was not running for longer
/// than the deadline, and the wait still answers from the monotonic clock.
#[test]
fn a_gap_longer_than_the_deadline_returns_timeout() {
    for (name, w) in handles() {
        let seen = w.generation();
        let deadline = Instant::now() + Duration::from_millis(20);
        thread::sleep(Duration::from_millis(60));
        let t = Instant::now();
        assert_eq!(w.wait_until(deadline, seen), WaitOutcome::Timeout, "{name}");
        assert!(t.elapsed() < SLACK, "{name}");
    }
}

#[test]
fn a_wait_without_a_deadline_ends_on_a_notification() {
    for (name, w) in handles() {
        let w = Arc::new(w);
        let seen = w.generation();
        let waiter = {
            let w = Arc::clone(&w);
            thread::spawn(move || {
                let t = Instant::now();
                (w.wait(seen), t.elapsed())
            })
        };
        thread::sleep(Duration::from_millis(30));
        w.wake();
        let (outcome, elapsed) = waiter.join().unwrap();
        assert_eq!(outcome, WaitOutcome::Woken, "{name}");
        assert!(elapsed < Duration::from_secs(5), "{name}: {elapsed:?}");
        // A notification that arrived before an unbounded wait is not lost.
        let seen = w.generation();
        w.wake();
        let t = Instant::now();
        assert_eq!(w.wait(seen), WaitOutcome::Woken, "{name}");
        assert!(t.elapsed() < SLACK, "{name}");
    }
}

#[test]
fn concurrent_waiters_are_all_woken() {
    for (name, w) in handles() {
        for _ in 0..25 {
            let w = Arc::new(w.clone());
            let seen = w.generation();
            let start = Instant::now();
            let waiters: Vec<_> = (0..4)
                .map(|_| {
                    let w = Arc::clone(&w);
                    thread::spawn(move || w.wait_until(start + Duration::from_secs(5), seen))
                })
                .collect();
            // Every waiter is blocked in its kernel wait before the wake, so
            // one notification has to release all four of them: a notifier
            // that released a single unit would leave three of them asleep
            // until their deadline.
            thread::sleep(Duration::from_millis(20));
            w.wake();
            for waiter in waiters {
                assert_eq!(waiter.join().unwrap(), WaitOutcome::Woken, "{name}");
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "{name}: a waiter was not released by the wake, {:?}",
                start.elapsed()
            );
        }
    }
}

/// One waiter has already accounted for a wake, another has not. A later wake
/// has to reach both, and a waiter that reads the current generation must not
/// consume the notification of the one that is blocked.
#[test]
fn a_waiter_that_starts_from_the_current_generation_is_not_starved() {
    for (name, w) in handles() {
        for _ in 0..50 {
            let w = Arc::new(w.clone());
            let stale = w.generation();
            w.wake();
            let current = w.generation();
            let start = Instant::now();
            let a = {
                let w = Arc::clone(&w);
                thread::spawn(move || w.wait_until(start + Duration::from_secs(30), stale))
            };
            let b = {
                let w = Arc::clone(&w);
                thread::spawn(move || w.wait_until(start + Duration::from_secs(30), current))
            };
            thread::sleep(Duration::from_micros(500));
            w.wake();
            assert_eq!(a.join().unwrap(), WaitOutcome::Woken, "{name}");
            assert_eq!(b.join().unwrap(), WaitOutcome::Woken, "{name}");
        }
    }
}

#[test]
fn every_wake_is_observed() {
    for (name, w) in handles() {
        let w = Arc::new(w);
        let first = w.generation();
        let done = Arc::new(AtomicBool::new(false));
        let notifier = {
            let w = Arc::clone(&w);
            let done = Arc::clone(&done);
            thread::spawn(move || {
                for _ in 0..200 {
                    w.wake();
                    thread::yield_now();
                }
                done.store(true, Ordering::Release);
            })
        };
        let mut seen = w.generation();
        while !done.load(Ordering::Acquire) {
            match w.wait_until(Instant::now() + Duration::from_millis(20), seen) {
                WaitOutcome::Woken => seen = w.generation(),
                WaitOutcome::Timeout => {}
                WaitOutcome::Stopped => panic!("{name}: stopped"),
            }
        }
        notifier.join().unwrap();
        assert_eq!(w.generation(), first.wrapping_add(200), "{name}");
        // A waiter that has seen nothing still sees every notification.
        let t = Instant::now();
        assert_eq!(
            w.wait_until(t + Duration::from_secs(30), first),
            WaitOutcome::Woken,
            "{name}"
        );
        assert!(t.elapsed() < SLACK, "{name}");
    }
}

#[test]
fn the_handle_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DeadlineWait>();
    let w = DeadlineWait::new();
    let other = w.clone();
    let seen = w.generation();
    let generation = thread::spawn(move || {
        other.wake();
        other.generation()
    });
    assert_eq!(generation.join().unwrap(), seen.wrapping_add(1));
    assert_eq!(w.generation(), seen.wrapping_add(1));
}

#[test]
fn the_backend_is_reported() {
    assert_eq!(
        DeadlineWait::with_options(WaitOptions::portable()).backend(),
        Backend::Condvar
    );
    #[cfg(windows)]
    {
        assert_eq!(
            DeadlineWait::with_options(WaitOptions {
                high_resolution: false,
                native_timer: true
            })
            .backend(),
            Backend::WaitableTimer
        );
        assert!(
            matches!(
                DeadlineWait::new().backend(),
                Backend::HighResolutionTimer | Backend::WaitableTimer
            ),
            "Windows has to reach a waitable timer, got {:?}",
            DeadlineWait::new().backend()
        );
    }
#[cfg(not(windows))]
assert_eq!(DeadlineWait::new().backend(), Backend::Condvar);
}

/// A pass that ends early — a timer that fired early, a spurious wake-up —
/// must not extend the wait: the next pass arms what is left of the absolute
/// deadline, not the remaining time of the first pass.
#[test]
fn an_early_pass_does_not_extend_the_deadline() {
    for (name, w) in handles() {
        let seen = w.generation();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(300);
        w.inject_fault(Some(Fault::EarlyWake(Duration::from_millis(200))), None);
        let outcome = w.wait_until(deadline, seen);
        let elapsed = start.elapsed();
        assert_eq!(outcome, WaitOutcome::Timeout, "{name}");
        assert!(
            elapsed >= Duration::from_millis(300),
            "{name}: returned early after {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(300) + EARLY_SLACK,
            "{name}: the early pass extended the wait to {elapsed:?}"
        );
    }
}

/// A pass that cannot block must not sleep through a wake that landed while
/// the waiter held no lock and was no longer registered for a kernel wait.
/// The hook puts the wake exactly in that window.
#[cfg(windows)]
#[test]
fn a_wake_in_the_window_of_a_failed_pass_is_not_slept_through() {
    let w = Arc::new(DeadlineWait::new());
    let seen = w.generation();
    let notifier = Arc::clone(&w);
    w.inject_fault(
        Some(Fault::Degraded),
        Some(Arc::new(move || notifier.wake())),
    );
    let start = Instant::now();
    let outcome = w.wait_until(start + Duration::from_secs(30), seen);
    assert_eq!(outcome, WaitOutcome::Woken);
    assert!(
        start.elapsed() < SLACK,
        "the wake was slept through: {:?}",
        start.elapsed()
    );
    // The handle says which backend it degraded to.
    assert_eq!(w.backend(), Backend::Condvar);
}

/// A handle whose timer backend failed keeps every semantic: it still returns
/// at the deadline, still wakes at once — also without a deadline — and still
/// stops.
#[cfg(windows)]
#[test]
fn a_degraded_handle_keeps_the_semantics() {
    let w = Arc::new(DeadlineWait::new());
    w.inject_fault(Some(Fault::Degraded), None);
    let seen = w.generation();
    let start = Instant::now();
    assert_eq!(
        w.wait_until(start + Duration::from_millis(20), seen),
        WaitOutcome::Timeout
    );
    assert!(
        start.elapsed() >= Duration::from_millis(20)
            && start.elapsed() < Duration::from_millis(20) + SLACK,
        "{:?}",
        start.elapsed()
    );
    assert_eq!(w.backend(), Backend::Condvar);

    let waiter = {
        let w = Arc::clone(&w);
        let seen = w.generation();
        thread::spawn(move || {
            let t = Instant::now();
            (w.wait(seen), t.elapsed())
        })
    };
    thread::sleep(Duration::from_millis(30));
    w.wake();
    let (outcome, elapsed) = waiter.join().unwrap();
    assert_eq!(outcome, WaitOutcome::Woken);
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");

    let waiter = {
        let w = Arc::clone(&w);
        let seen = w.generation();
        thread::spawn(move || w.wait(seen))
    };
    thread::sleep(Duration::from_millis(30));
    w.stop();
    assert_eq!(waiter.join().unwrap(), WaitOutcome::Stopped);
}

#[cfg(windows)]
mod process {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn GetProcessHandleCount(process: *mut c_void, count: *mut u32) -> i32;
    }

    /// Open handles of this process, without closing anything.
    pub(super) fn handle_count() -> u32 {
        let mut count = 0u32;
        // SAFETY: the pseudo-handle of this process needs no closing and the
        // out parameter is valid for the duration of the call.
        let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        assert_ne!(ok, 0, "GetProcessHandleCount failed");
        count
    }
}

/// A handle that is dropped closes its timer and its semaphore. Two handles
/// per instance over 512 instances is far above the tolerance, so a leak of
/// either kernel object fails this test.
#[cfg(windows)]
#[test]
fn the_kernel_handles_are_closed_on_drop() {
    let before = process::handle_count();
    for _ in 0..512 {
        let w = DeadlineWait::new();
        assert!(!w.is_stopped());
        drop(w);
    }
    let after = process::handle_count();
    assert!(
        after <= before + 64,
        "handles leaked: {before} before, {after} after"
    );
}
