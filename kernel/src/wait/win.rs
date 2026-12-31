use super::Backend;
use std::{ffi::c_void, ptr, time::Duration};

type Handle = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateWaitableTimerExW(
        attributes: *mut c_void,
        name: *const u16,
        flags: u32,
        desired_access: u32,
    ) -> Handle;
    fn SetWaitableTimer(
        timer: Handle,
        due_time: *const i64,
        period: i32,
        completion_routine: *mut c_void,
        arg_to_completion_routine: *mut c_void,
        resume: i32,
    ) -> i32;
    fn CancelWaitableTimer(timer: Handle) -> i32;
    fn CreateSemaphoreW(
        attributes: *mut c_void,
        initial_count: i32,
        maximum_count: i32,
        name: *const u16,
    ) -> Handle;
    fn ReleaseSemaphore(semaphore: Handle, release_count: i32, previous_count: *mut i32) -> i32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const Handle,
        wait_all: i32,
        timeout_ms: u32,
    ) -> u32;
    fn CloseHandle(handle: Handle) -> i32;
}

/// `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`, Windows 10 1803 and later.
const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
const TIMER_MODIFY_STATE: u32 = 0x0000_0002;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_FAILED: u32 = 0xFFFF_FFFF;
/// Longest due time this module arms, in 100 nanosecond units: one hour.
const MAX_UNITS: u64 = 3_600 * 10_000_000;

/// The persistent kernel objects of one handle: a waitable timer for the
/// deadline and a counting semaphore for the notifications.
///
/// A semaphore, not an event: every waiter registers under the lock and a
/// notifier releases one unit per registered waiter, so each waiter
/// consumes exactly one notification. A manual-reset event would let one
/// waiter reset a signal another waiter has not consumed yet.
pub(super) struct Native {
    // Raw handles are kept as integers, so the type stays `Send + Sync`.
    timer: usize,
    semaphore: usize,
    pub(super) backend: Backend,
}

impl Native {
    pub(super) fn create(high_resolution: bool) -> Option<Self> {
        let access = TIMER_MODIFY_STATE | SYNCHRONIZE;
        let mut backend = Backend::WaitableTimer;
        // SAFETY: no security attributes and no name are passed. The
        // semaphore starts empty and is only ever released by `release`.
        let (timer, semaphore) = unsafe {
            let semaphore = CreateSemaphoreW(ptr::null_mut(), 0, i32::MAX, ptr::null());
            if semaphore.is_null() {
                return None;
            }
            let high = if high_resolution {
                let timer = CreateWaitableTimerExW(
                    ptr::null_mut(),
                    ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    access,
                );
                if !timer.is_null() {
                    backend = Backend::HighResolutionTimer;
                }
                timer
            } else {
                ptr::null_mut()
            };
            let timer = if high.is_null() {
                // The system does not know the flag, or the caller did not
                // ask for it: an ordinary waitable timer.
                CreateWaitableTimerExW(ptr::null_mut(), ptr::null(), 0, access)
            } else {
                high
            };
            if timer.is_null() {
                CloseHandle(semaphore);
                return None;
            }
            (timer, semaphore)
        };
        Some(Self {
            timer: timer as usize,
            semaphore: semaphore as usize,
            backend,
        })
    }

    /// Arm the timer for a relative due time of at most `remaining`, and
    /// return the backstop of the kernel wait in milliseconds. `None` when
    /// the timer cannot be armed; the caller then blocks on the condition
    /// variable.
    pub(super) fn arm(&self, remaining: Duration) -> Option<u32> {
        let units = u64::try_from(remaining.as_nanos() / 100)
            .unwrap_or(MAX_UNITS)
            .clamp(1, MAX_UNITS);
        // A negative due time is relative, so no wall clock is involved.
        let due = -(units as i64);
        // SAFETY: the timer is owned by `self` and outlives the call. The
        // cancel clears a signal left by an earlier pass, so a re-armed
        // timer can never return before its new due time.
        unsafe {
            if CancelWaitableTimer(self.timer as Handle) == 0 {
                return None;
            }
            if SetWaitableTimer(
                self.timer as Handle,
                &due,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                0,
            ) == 0
            {
                return None;
            }
        }
        let backstop = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(2);
        Some(u32::try_from(backstop).unwrap_or(u32::MAX))
    }

    /// Block until a notification, the timer or the backstop. `false` when
    /// the kernel refused the wait.
    pub(super) fn wait(&self, backstop_ms: u32) -> bool {
        let handles = [self.semaphore as Handle, self.timer as Handle];
        // SAFETY: both handles are owned by `self` and the array outlives
        // the call.
        let waited = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, backstop_ms) };
        waited != WAIT_FAILED
    }

    /// Release one unit per registered waiter.
    pub(super) fn release(&self, waiters: u32) {
        let count = i32::try_from(waiters).unwrap_or(i32::MAX);
        // SAFETY: the semaphore is owned by `self`; the previous count is
        // not needed.
        unsafe { ReleaseSemaphore(self.semaphore as Handle, count, ptr::null_mut()) };
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: each handle is closed exactly once, by its owner.
        unsafe {
            CloseHandle(self.timer as Handle);
            CloseHandle(self.semaphore as Handle);
        }
    }
}
