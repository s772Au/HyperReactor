//! Keep fixture checks scoped to the host launched by this test. The group
//! survives a leader's exit as long as any other member is still running.
use std::os::unix::process::CommandExt;
use std::process::Command;

#[path = "linux_pids.rs"]
mod linux_pids;

pub fn isolate(command: &mut Command) {
    command.process_group(0);
}

pub fn members(host_pid: u32) -> Vec<u32> {
    // Zero selects the caller's group. Only query the private fixture group.
    assert_ne!(host_pid, 0);
    linux_pids::pgrep(&["--pgroup", &host_pid.to_string()])
}
