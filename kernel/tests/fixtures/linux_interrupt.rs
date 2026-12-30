//! Exercise the real host and a recording adapter without a browser or a model.
use super::{
    EXIT_OK, PATIENCE, Running, TempDir, assert_full_release, config_path, host_bin, jsonl,
};
use rustix::process::{self, Pid, Signal};
use rustix::pty::{self, OpenptFlags};
use serde_json::json;
use std::{
    fs::File,
    io::Write,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

/// Only the child acquires the new terminal. Sending its interrupt character
/// must never target the process group that runs cargo test.
fn private_terminal(command: &mut Command) -> File {
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = pty::openpt(flags).unwrap();
    pty::grantpt(&master).unwrap();
    pty::unlockpt(&master).unwrap();
    let terminal = pty::ioctl_tiocgptpeer(&master, flags).unwrap();
    command.stdin(terminal.try_clone().unwrap());
    // SAFETY: Only issue setsid and TIOCSCTTY in the forked child. The
    // captured descriptor remains open until exec and no locks are taken.
    unsafe {
        command.pre_exec(move || {
            process::setsid()?;
            process::ioctl_tiocsctty(&terminal)?;
            Ok(())
        });
    }
    File::from(master)
}

enum Interrupt {
    Direct,
    Terminal,
    TerminalWithRefusedRelease,
}

fn interrupt(mode: Interrupt) {
    let refusal = matches!(mode, Interrupt::TerminalWithRefusedRelease);
    let dir = TempDir::new("interrupt");
    let wire = dir.path().join("wire.jsonl");
    let adapter = dir.write("recording.mjs", include_str!("w0/recording_adapter.mjs"));
    let config = config_path(
        &dir,
        &json!({
            "device": {"adapter": adapter, "url": "https://w0.test/", "headless": true},
            "obs": {"dir": dir.path().join("obs")},
            "panel": {"port": 0},
            "triggers": []
        }),
    );
    let mut command = Command::new(host_bin());
    command
        .arg("--config")
        .arg(config)
        .env("W0_DEVICE_RECORD", &wire)
        .env("W0_DEVICE_REFUSE_RELEASE", if refusal { "1" } else { "0" })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut terminal = if !matches!(mode, Interrupt::Direct) {
        Some(private_terminal(&mut command))
    } else {
        command.process_group(0);
        None
    };
    let host = Running::launch(&mut command);
    drop(command);
    let line = host
        .stdout
        .recv_timeout(PATIENCE)
        .expect("host announces its run");
    let run_id = line.strip_prefix("hr-host: run ").expect("run id");
    if let Some(master) = &mut terminal {
        master.write_all(b"\x03").unwrap();
    } else {
        let pid = Pid::from_child(&host.child.lock().unwrap());
        process::kill_process(pid, Signal::INT).unwrap();
    }

    let finished = host.wait();
    assert_eq!(finished.code, EXIT_OK, "{}", finished.stderr);
    let summary = finished.summary();
    assert_eq!(summary["run_id"], run_id);
    assert_eq!(summary["outcome"], "stopped");
    assert_eq!(summary["drained"], !refusal);
    assert_eq!(summary["effects"]["release_failed"], u64::from(refusal));
    assert_eq!(summary["effects"]["device_applied"], 0);
    assert_eq!(summary["effects"]["pending"], 0);
    let events = jsonl(&dir.path().join("obs/events.jsonl"));
    if refusal {
        let failed: Vec<_> = events
            .iter()
            .filter(|e| e["kind"] == "input.release_failed")
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["data"]["purpose"], "shutdown");
        assert_eq!(failed[0]["data"]["code"], "release_refused");
        assert_eq!(failed[0]["data"]["requested"]["all"], true);
        assert!(!events.iter().any(|e| e["kind"] == "input.released"));
    } else {
        assert_full_release(&events, "shutdown");
    }
    assert_eq!(events.last().unwrap()["kind"], "host.stopped");
    let stopped = &events.last().unwrap()["data"];
    assert_eq!(stopped["run_id"], run_id);
    assert_eq!(stopped["exit_code"], EXIT_OK);
    let messages = jsonl(&wire);
    let shutdown: Vec<_> = messages
        .iter()
        .filter_map(|row| {
            let kind = row["msg"]["type"].as_str()?;
            matches!(kind, "release" | "bye").then(|| (row["dir"].as_str().unwrap(), kind))
        })
        .collect();
    assert_eq!(
        shutdown,
        [
            ("in", "release"),
            ("out", "release"),
            ("in", "bye"),
            ("out", "bye")
        ]
    );
}

#[test]
fn sigint_wakes_the_host_and_flushes_shutdown_receipts() {
    interrupt(Interrupt::Direct);
}

#[test]
fn terminal_ctrl_c_keeps_the_device_alive_until_shutdown() {
    interrupt(Interrupt::Terminal);
}

#[test]
fn terminal_ctrl_c_does_not_report_a_refused_release_as_drained() {
    interrupt(Interrupt::TerminalWithRefusedRelease);
}
