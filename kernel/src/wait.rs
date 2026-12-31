//! An interruptible wait on an absolute deadline.
//!
//! The host loop reads a generation, computes a deadline and then waits
//! (`docs/HOST.md`, section 2). This module is that last step: it returns at
//! the deadline, at a notification or at a stop, whichever comes first, and it
//! never loses a notification.
//!
//! # Semantics
//!
//! * [`DeadlineWait::generation`] is read **before** the caller computes its
//!   deadline. [`DeadlineWait::wait_until`] compares the generation it is
//!   given before it blocks, so a wake that lands between the two steps
//!   returns [`WaitOutcome::Woken`] at once.
//! * Every pass of a wait recomputes what is left of the deadline from the
//!   monotonic clock. Relative timeouts are never accumulated: a deadline is
//!   an absolute point, and a spurious wake-up cannot extend a wait.
//! * [`DeadlineWait::wake`] and [`DeadlineWait::stop`] bump the generation and
//!   release every waiter. `stop` is sticky: a stopped handle answers
//!   [`WaitOutcome::Stopped`] from then on, whatever generation it is given.
//! * The generation, not the notification object, is what makes a
//!   notification durable. A wake that arrives while nobody waits is still
//!   visible to the next wait.
//! * The wait never spins. Every pass is a blocking kernel wait.
//! * No path sleeps through a notification. A pass that cannot block — the
//!   timer cannot be armed, the kernel refuses the wait — does not block
//!   anywhere: it returns to the loop, which compares the generation before
//!   it returns anything, and the next pass takes the condition variable
//!   from the top of that loop.
//!
//! # Backends
//!
//! * Windows, when a high-resolution waitable timer can be created: a
//!   high-resolution waitable timer and a counting semaphore, waited on
//!   together with `WaitForMultipleObjects` ([`Backend::HighResolutionTimer`]).
//! * Windows without high-resolution timer support: an ordinary waitable
//!   timer and the same semaphore ([`Backend::WaitableTimer`]).
//! * Everything else, and Windows when no handle can be created: a condition
//!   variable with `wait_timeout` ([`Backend::Condvar`]). The generation
//!   semantics are identical.
//!
//! The backend in use is reported by [`DeadlineWait::backend`]. It is chosen
//! when the handle is created, and it falls back to [`Backend::Condvar`] at
//! run time when a timer pass cannot block.
//!
//! # System sleep
//!
//! A resume from sleep cannot be forced in a test. The behaviour is defined by
//! the loop above and holds for every backend: each pass reads the monotonic
//! clock and compares it with the absolute deadline. After a resume the wait
//! recomputes what is left, so it returns [`WaitOutcome::Timeout`] at once
//! when the deadline has passed, and otherwise keeps waiting for the time
//! that is left. It never returns early and never hangs, because every block
//! is bounded — by the timer, by the millisecond backstop of the kernel wait,
//! or by the one-hour slice of the condition variable.

use std::{
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Longest single block of a wait, for every backend. A deadline further away
/// is served by several blocks; each pass recomputes what is left of it.
const SLICE: Duration = Duration::from_secs(3_600);

/// Why a wait returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The generation changed: [`DeadlineWait::wake`] or
    /// [`DeadlineWait::stop`] was called.
    Woken,
    /// The deadline passed and nothing was notified.
    Timeout,
    /// The handle was stopped. A stopped handle never waits again.
    Stopped,
}

/// The blocking primitive a handle actually uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Windows waitable timer created with the high-resolution flag.
    HighResolutionTimer,
    /// Windows waitable timer without the high-resolution flag.
    WaitableTimer,
    /// Portable condition variable with `wait_timeout`.
    Condvar,
}

/// What a handle may use. The default prefers the most precise backend the
/// system offers; see `docs/WAIT.md` for the power trade-off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitOptions {
    /// Ask for `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`. When the system does
    /// not support it, an ordinary waitable timer is used.
    pub high_resolution: bool,
    /// Use the Windows timer backend at all. `false` forces the portable
    /// condition variable, on every platform.
    pub native_timer: bool,
}

impl WaitOptions {
    /// The portable condition-variable backend on every platform.
    pub const fn portable() -> Self {
        Self {
            high_resolution: false,
            native_timer: false,
        }
    }
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            high_resolution: true,
            native_timer: true,
        }
    }
}

/// Test seam, not part of the host contract: what the next pass of a handle
/// does instead of its normal block. One-shot — the pass after that is normal
/// again.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The pass cannot block: the timer cannot be armed, or the kernel
    /// refuses the wait. This is the degraded path.
    Degraded,
    /// The pass ends after the given time although nothing was notified, as
    /// if the timer had fired early.
    EarlyWake(Duration),
}

/// Test seam: runs in the window of the pass that took the fault, where the
/// waiter holds no lock and has not blocked yet.
#[doc(hidden)]
pub type FaultHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct Seam {
    fault: Option<Fault>,
    hook: Option<FaultHook>,
}

#[derive(Default)]
struct State {
    /// Bumped by every `wake` and every `stop`.
    generation: u64,
    stop: bool,
    /// Waiters registered for the kernel wait of the current pass. A notifier
    /// releases one unit of the semaphore per registered waiter, so no waiter
    /// can consume the notification of another one.
    waiters: u32,
}

struct Inner {
    state: Mutex<State>,
    /// Used by the portable backend, and by the timer backend whenever the
    /// timer cannot be armed or the kernel refuses the wait.
    condvar: Condvar,
    backend: Backend,
    #[cfg(windows)]
    native: Option<win::Native>,
    /// Set once a native pass could not block. Every later pass takes the
    /// condition variable from the top of the loop, where the generation was
    /// compared under the same lock.
    degraded: AtomicBool,
    /// Test seam; empty in normal operation.
    seam: Mutex<Seam>,
    seam_set: AtomicBool,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the fault the next pass has to take, if one was injected.
    fn take_seam(&self) -> Seam {
        if !self.seam_set.load(Ordering::Acquire) {
            return Seam::default();
        }
        let mut seam = self.seam.lock().unwrap_or_else(PoisonError::into_inner);
        self.seam_set.store(false, Ordering::Release);
        std::mem::take(&mut *seam)
    }

    /// Release every waiter that registered for the kernel wait.
    fn signal(&self, waiters: u32) {
        #[cfg(windows)]
        if let Some(native) = &self.native
            && waiters > 0
        {
            native.release(waiters);
        }
        #[cfg(not(windows))]
        let _ = waiters;
    }

    fn wait(&self, deadline: Option<Instant>, seen: u64) -> WaitOutcome {
        let mut state = self.lock();
        loop {
            if state.stop {
                return WaitOutcome::Stopped;
            }
            if state.generation != seen {
                return WaitOutcome::Woken;
            }
            let remaining = match deadline {
                Some(at) => {
                    let now = Instant::now();
                    if now >= at {
                        return WaitOutcome::Timeout;
                    }
                    at - now
                }
                None => SLICE,
            };
            state = self.block(state, remaining.min(SLICE));
        }
    }

    fn block_condvar<'a>(
        &'a self,
        state: MutexGuard<'a, State>,
        remaining: Duration,
    ) -> MutexGuard<'a, State> {
        let seam = self.take_seam();
        let remaining = match seam.fault {
            Some(Fault::EarlyWake(after)) => after.min(remaining),
            Some(Fault::Degraded) => Duration::ZERO,
            None => remaining,
        };
        let (guard, _) = self
            .condvar
            .wait_timeout(state, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        guard
    }

    /// Block once with the Windows timer. The generation was checked and the
    /// handles are armed under the same lock the notifier takes, so a wake
    /// either is seen by the check above or releases this waiter.
    ///
    /// A pass that cannot block never blocks here. It goes back to the loop,
    /// which compares the generation before it returns anything, and the
    /// handle is marked degraded so that the next pass takes the condition
    /// variable from the top of the loop. Blocking on the condition variable
    /// from inside this function would sleep through a wake that landed in
    /// the window below, for as long as the remaining time.
    #[cfg(windows)]
    fn block<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        remaining: Duration,
    ) -> MutexGuard<'a, State> {
        if self.degraded.load(Ordering::Acquire) {
            return self.block_condvar(state, remaining);
        }
        let Some(native) = &self.native else {
            return self.block_condvar(state, remaining);
        };
        let seam = self.take_seam();
        state.waiters = state.waiters.saturating_add(1);
        let armed = match seam.fault {
            Some(Fault::Degraded) => None,
            Some(Fault::EarlyWake(after)) => native.arm(after.min(remaining)),
            None => native.arm(remaining),
        };
        drop(state);
        let waited = match seam.fault {
            Some(Fault::Degraded) => false,
            _ => armed.is_some_and(|backstop_ms| native.wait(backstop_ms)),
        };
        // The window: no lock is held and this pass is no longer registered
        // for a kernel wait. Nothing may block here — a wake that lands in it
        // is seen by the loop, which compares the generation before it
        // returns anything.
        if let Some(hook) = &seam.hook {
            hook();
        }
        let mut state = self.lock();
        state.waiters = state.waiters.saturating_sub(1);
        if waited {
            state
        } else {
            self.degraded.store(true, Ordering::Release);
            state
        }
    }

    #[cfg(not(windows))]
    fn block<'a>(
        &'a self,
        state: MutexGuard<'a, State>,
        remaining: Duration,
    ) -> MutexGuard<'a, State> {
        self.block_condvar(state, remaining)
    }
}

/// A handle that waits on an absolute deadline and can be woken or stopped.
///
/// Cloning is cheap and every clone shares one generation, one notification
/// object and one set of kernel handles. The handles are closed when the last
/// clone is dropped. The type is `Send + Sync`.
#[derive(Clone)]
pub struct DeadlineWait {
    inner: Arc<Inner>,
}

impl Default for DeadlineWait {
    fn default() -> Self {
        Self::new()
    }
}

impl DeadlineWait {
    /// The most precise backend the system offers.
    pub fn new() -> Self {
        Self::with_options(WaitOptions::default())
    }

    /// A handle with an explicit backend choice. Nothing fails: a backend that
    /// cannot be created falls back to the next one, and the choice in use is
    /// reported by [`DeadlineWait::backend`].
    pub fn with_options(options: WaitOptions) -> Self {
        #[cfg(windows)]
        let native = options
            .native_timer
            .then(|| win::Native::create(options.high_resolution))
            .flatten();
        #[cfg(windows)]
        let backend = native
            .as_ref()
            .map_or(Backend::Condvar, |native| native.backend);
        #[cfg(not(windows))]
        let backend = {
            let _ = options;
            Backend::Condvar
        };
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                condvar: Condvar::new(),
                backend,
                #[cfg(windows)]
                native,
                degraded: AtomicBool::new(false),
                seam: Mutex::new(Seam::default()),
                seam_set: AtomicBool::new(false),
            }),
        }
    }

    /// The blocking primitive in use. It falls back to [`Backend::Condvar`]
    /// at run time when a timer pass cannot block.
    pub fn backend(&self) -> Backend {
        if self.inner.degraded.load(Ordering::Acquire) {
            return Backend::Condvar;
        }
        self.inner.backend
    }

    /// Test seam, not part of the host contract: make the next pass of this
    /// handle take `fault` instead of its normal block, and run `hook` in the
    /// window of that pass — where the waiter holds no lock and has not
    /// blocked yet. Both are one-shot; `inject_fault(None, None)` clears a
    /// fault that was not consumed. The hook only runs for a native pass: the
    /// portable backend has no such window and drops it.
    #[doc(hidden)]
    pub fn inject_fault(&self, fault: Option<Fault>, hook: Option<FaultHook>) {
        let mut seam = self
            .inner
            .seam
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *seam = Seam { fault, hook };
        self.inner.seam_set.store(fault.is_some(), Ordering::Release);
    }

    /// The generation a waiter compares against. Read it *before* computing
    /// the deadline, so a wake between the two is never lost.
    pub fn generation(&self) -> u64 {
        self.inner.lock().generation
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.lock().stop
    }

    /// Wake every waiter without stopping the handle.
    pub fn wake(&self) {
        let mut state = self.inner.lock();
        state.generation = state.generation.wrapping_add(1);
        self.inner.signal(state.waiters);
        drop(state);
        self.inner.condvar.notify_all();
    }

    /// Stop the handle. Every waiter returns [`WaitOutcome::Stopped`], now and
    /// from now on.
    pub fn stop(&self) {
        let mut state = self.inner.lock();
        state.stop = true;
        state.generation = state.generation.wrapping_add(1);
        self.inner.signal(state.waiters);
        drop(state);
        self.inner.condvar.notify_all();
    }

    /// Wait until the generation differs from `seen` or the handle is
    /// stopped. There is no deadline: the wait ends only on a notification.
    pub fn wait(&self, seen: u64) -> WaitOutcome {
        self.inner.wait(None, seen)
    }

    /// Wait until the generation differs from `seen`, the handle is stopped,
    /// or the monotonic clock reaches `deadline`.
    ///
    /// The generation is compared first, so a notification that arrived
    /// before the call returns [`WaitOutcome::Woken`] even when the deadline
    /// has already passed. The deadline is absolute: it is not measured from
    /// the entry of this call.
    pub fn wait_until(&self, deadline: Instant, seen: u64) -> WaitOutcome {
        self.inner.wait(Some(deadline), seen)
    }
}

/// Hand-written Win32 declarations, so that this module adds no dependency.
#[cfg(windows)]
mod win;
