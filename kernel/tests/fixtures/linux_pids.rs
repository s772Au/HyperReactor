//! Read only matching PIDs. A failed lookup cannot prove successful shutdown.
use std::process::Command;

pub fn pgrep(args: &[&str]) -> Vec<u32> {
    let output = Command::new("pgrep")
        .args(args)
        .output()
        .expect("Linux process checks require pgrep (procps)");
    if output.status.code() == Some(1) && output.stderr.is_empty() && output.stdout.is_empty() {
        return Vec::new(); // pgrep found no members
    }
    assert!(
        output.status.success(),
        "pgrep failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout)
        .expect("pgrep output")
        .lines()
        .map(|line| line.parse().expect("numeric process id"))
        .collect()
}
