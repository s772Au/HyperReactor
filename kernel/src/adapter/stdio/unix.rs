//! On Unix the device and the helpers it starts share a process group.
//!
//! The device is started as the leader of its own group (`process_group(0)`),
//! so helpers it forks inherit that group and one SIGKILL to the group
//! reaches them as well. That matters for helpers that inherited stdout or
//! stderr: the host's reader would otherwise never see EOF and could not
//! learn that the device is gone.
//!
//! A process group id is the process id of its leader, and process ids are
//! reused once they are free. Sending SIGKILL to `-pgid` after the leader
//! was reaped could therefore hit an unrelated group. This module kills the
//! group exactly once and only while the device has not been reaped yet,
//! which keeps its pid, and with it the group id, reserved. `waitid(WNOWAIT)`
//! reports the device exit without reaping it, so the same rule holds when
//! the device exits on its own.
//!
//! This is lifecycle containment, not a sandbox: helpers that deliberately
//! call `setsid()` or leave the group with `setpgid()` are outside this
//! `SIGKILL`. It also assumes the embedding process leaves `SIGCHLD` at its
//! default disposition and no other code reaps this `Child`; an external
//! reaper or `SIG_IGN`/`SA_NOCLDWAIT` could release the pid before `finish`
//! runs. The crate's host adapter owns its child and meets those conditions.

use std::io;
use std::process::{Child, Command};
use std::sync::{Mutex, PoisonError};

/// SIGKILL is 9 on Linux and on the BSDs.
const SIGKILL: i32 = 9;

// `waitid(2)` arguments and options differ between the Linux and BSD
// families. These are the values of their C libraries. Targets outside the
// listed families do not call `waitid` (see `watch`).
#[cfg(any(target_os = "linux", target_os = "android"))]
const P_PID: i32 = 1;
#[cfg(any(target_os = "linux", target_os = "android"))]
const WEXITED: i32 = 0x04;
#[cfg(any(target_os = "linux", target_os = "android"))]
const WNOWAIT: i32 = 0x0100_0000;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
))]
const P_PID: i32 = 1;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
))]
const WEXITED: i32 = 0x04;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos"
))]
const WNOWAIT: i32 = 0x20;

#[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
const P_PID: i32 = 0;
#[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
const WEXITED: i32 = 0x10;
#[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
const WNOWAIT: i32 = 0x08;

#[cfg(target_os = "netbsd")]
const P_PID: i32 = 1;
#[cfg(target_os = "netbsd")]
const WEXITED: i32 = 0x20;
#[cfg(target_os = "netbsd")]
const WNOWAIT: i32 = 0x0001_0000;

#[cfg(target_os = "openbsd")]
const P_PID: i32 = 2;
#[cfg(target_os = "openbsd")]
const WEXITED: i32 = 0x04;
#[cfg(target_os = "openbsd")]
const WNOWAIT: i32 = 0x10;

/// Opaque storage for `siginfo_t`. 128 bytes is its Linux size and covers
/// Darwin's. Its contents are never interpreted: the exit status is taken
/// from `Child::wait`, so no field layout is assumed here.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
#[repr(C, align(8))]
struct SigInfo([u8; 128]);

unsafe extern "C" {
    /// `kill(2)`, declared directly so the crate needs no new dependency.
    fn kill(pid: i32, signal: i32) -> i32;
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "netbsd",
    target_os = "openbsd"
))]
unsafe extern "C" {
    /// `waitid(2)`. `idtype_t` and `id_t` are 32-bit integers on every
    /// listed family.
    fn waitid(idtype: i32, id: u32, infop: *mut SigInfo, options: i32) -> i32;
}

/// The device's process group and the one-way cleanup that ends it.
pub(super) struct DeviceTree {
    /// Positive process group id. The device leads a group of its own, so
    /// this is also its process id.
    pgid: i32,
    /// `None` until the group was killed and the device reaped; then how the
    /// device ended. Held across the kill and the reap so it happens once.
    ended: Mutex<Option<String>>,
}

impl DeviceTree {
    /// Starts `command` as the leader of a new process group and remembers
    /// the group. Helpers the device forks stay in that group.
    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        let mut child = command.spawn()?;
        let Ok(pgid) = i32::try_from(child.id()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(
                "device process id does not fit in a process group id",
            ));
        };
        Ok((
            child,
            Self {
                pgid,
                ended: Mutex::new(None),
            },
        ))
    }

    /// How the device ended, once its process group was killed and the
    /// device reaped. `None` while that cleanup has not run.
    pub(super) fn ended(&self) -> Option<String> {
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Blocks until the device exits, then cleans up. Runs on its own
    /// thread so the reaper can keep waiting for a close at the same time.
    pub(super) fn watch(&self, child: &Mutex<Child>) {
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        {
            loop {
                let mut info = SigInfo([0; 128]);
                // SAFETY: `info` is a writable buffer of 128 bytes, at least
                // the C library's siginfo_t, with matching alignment. The
                // device is this process's own child and `WNOWAIT` leaves
                // it unreaped for `finish` to collect.
                let result =
                    unsafe { waitid(P_PID, self.pgid as u32, &mut info, WEXITED | WNOWAIT) };
                if result == 0 {
                    break;
                }
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    // ECHILD, for instance: `finish` already reaped it.
                    break;
                }
            }
            self.finish(child);
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios",
            target_os = "tvos",
            target_os = "watchos",
            target_os = "visionos",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )))]
        {
            // Without `waitid`'s WNOWAIT this target cannot observe the exit
            // without reaping it; the session then closes through its streams
            // and the reaper removes the group when it does.
            let _ = child;
        }
    }

    /// Sends SIGKILL to the device's process group (helpers included) and
    /// reaps the device. Idempotent and safe to call from several threads:
    /// the first caller does the work, the others see the outcome.
    ///
    /// SIGKILL always goes out before the reaping. `ended` is `None` only
    /// while the device has not been reaped, and a live or zombie child
    /// keeps its pid, which is the group id, from being handed to another
    /// process. The group therefore cannot be somebody else's. This assumes
    /// nobody else reaps the `Child` and the process did not install SIGCHLD
    /// `SIG_IGN`/`SA_NOCLDWAIT`; with an external reaper, ECHILD would no
    /// longer imply that the pid (and group id) is still reserved.
    pub(super) fn finish(&self, child: &Mutex<Child>) {
        let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        if ended.is_some() {
            return;
        }
        // SAFETY: a negative pid addresses the process group `pgid`. The
        // device leads that group (`process_group(0)` at spawn) and has not
        // been reaped yet, so the id cannot have been reused.
        unsafe {
            kill(-self.pgid, SIGKILL);
        }
        let mut child = child.lock().unwrap_or_else(PoisonError::into_inner);
        *ended = Some(match child.wait() {
            Ok(status) => match status.code() {
                Some(code) => format!("the device exited with code {code}"),
                None => "the device exited".to_owned(),
            },
            Err(error) => format!("waiting for the device to exit failed: {error}"),
        });
    }
}
