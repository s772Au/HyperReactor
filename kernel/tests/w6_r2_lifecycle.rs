#![cfg(feature = "sqlite")]
//! W6-r2: process-level lifecycle of the host-private EPHEMERAL archive.
//!
//! The default archive mode is a real temporary SQLite file in the process
//! temp directory. A clean exit removes it through the cleanup guard; a hard
//! kill leaves it behind, and the next start sweeps leftovers of dead
//! processes before opening its own file. These tests run a child fixture (this
//! same test binary) with TEMP/TMP pointing at an isolated directory so no
//! other test or host is touched.
use hyperreactor_kernel::archive_host::ArchiveHost;
use std::{
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Child-process fixture for `ephemeral_temp_archive_lifecycle_across_processes`.
/// With no `W6_R2_CHILD_MODE` in the environment it is a no-op so the normal
/// suite stays green. The parent spawns this exact test in a child whose
/// TEMP/TMP/TMPDIR point at an isolated directory:
/// * `hold`   — create an ephemeral host, report its location, sleep until killed;
/// * `normal` — create, report, drop and exit normally;
/// * `sweep`  — run the startup sweep, report (location, removed count), then
///               create a host normally (so its own start sweeps again).
#[test]
fn w6_r2_child_fixture() {
    let Ok(mode) = std::env::var("W6_R2_CHILD_MODE") else {
        return;
    };
    let out = PathBuf::from(std::env::var("W6_R2_CHILD_OUT").expect("child out path"));
    let swept = (mode == "sweep").then(hyperreactor_kernel::archive_host::sweep_stale_ephemeral_archives);
    let host = ArchiveHost::ephemeral().expect("the child opens an ephemeral archive");
    let location = host.location().expect("wired").to_owned();
    let mut report = location.clone();
    if let Some(count) = swept {
        report.push('\n');
        report.push_str(&count.to_string());
    }
    std::fs::write(&out, report).expect("write the child report");
    if mode == "hold" {
        loop {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    drop(host);
}

fn wait_for_child_report(path: &PathBuf, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && !text.trim().is_empty()
        {
            return text;
        }
        assert!(Instant::now() < deadline, "child report {} did not appear", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn prefixed_files(dir: &PathBuf, pid: u32) -> Vec<String> {
    let prefix = format!("hyperreact-archive-host-{pid}-");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.starts_with(&prefix))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn ephemeral_temp_archive_lifecycle_across_processes() {
    let exe = std::env::current_exe().expect("the integration test binary");
    let base = std::env::temp_dir().join(format!(
        "hyperreact-w6-r2-lifecycle-{}-{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    // Files in the same directory that are not our temp archive names, plus a
    // name with our prefix but no numeric pid: the sweep must leave them alone.
    let decoy = base.join("hyperreact-archive-host-not-ours.sqlite");
    let unrelated = base.join("unrelated.sqlite");
    std::fs::write(&decoy, b"decoy").unwrap();
    std::fs::write(&unrelated, b"unrelated").unwrap();

    let spawn = |mode: &str, tag: &str| -> (std::process::Child, PathBuf) {
        let out = base.join(format!("{tag}.out"));
        let child = Command::new(&exe)
            .args(["--exact", "w6_r2_child_fixture", "--nocapture"])
            .env("W6_R2_CHILD_MODE", mode)
            .env("W6_R2_CHILD_OUT", &out)
            .env("TMP", &base)
            .env("TEMP", &base)
            .env("TMPDIR", &base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the child fixture");
        (child, out)
    };

    // A and B are live hosts in this isolated temp directory.
    let (mut a, a_out) = spawn("hold", "a");
    let a_pid = a.id();
    let a_text = wait_for_child_report(&a_out, Duration::from_secs(20));
    let a_loc = PathBuf::from(a_text.lines().next().unwrap());
    assert_eq!(a_loc.parent().unwrap(), base.as_path(), "the temp archive lives in TEMP, not the project tree");
    assert!(a_loc.is_file(), "a live ephemeral host keeps a real file at {a_loc:?}");
    let a_name = a_loc.file_name().unwrap().to_string_lossy().into_owned();
    assert!(a_name.starts_with(&format!("hyperreact-archive-host-{a_pid}-")), "pid in the name: {a_name}");
    let (mut b, b_out) = spawn("hold", "b");
    let b_pid = b.id();
    let b_text = wait_for_child_report(&b_out, Duration::from_secs(20));
    let b_loc = PathBuf::from(b_text.lines().next().unwrap());
    assert_eq!(b_loc.parent().unwrap(), base.as_path());
    assert!(b_loc.is_file());

    // C sweeps while A and B are alive: nothing is removed and C's own file is
    // gone after its normal exit.
    let (mut c, c_out) = spawn("sweep", "c");
    let c_status = c.wait().expect("wait for sweep child C");
    let c_pid = c.id();
    assert!(c_status.success(), "sweep child exits normally: {c_status:?}");
    let c_text = wait_for_child_report(&c_out, Duration::from_secs(5));
    let mut c_lines = c_text.lines();
    let c_loc = PathBuf::from(c_lines.next().unwrap());
    let swept_alive: usize = c_lines.next().unwrap().parse().unwrap();
    assert_eq!(swept_alive, 0, "no dead leftover exists while both holders are alive");
    assert!(!c_loc.exists(), "a normal child exit removes its own ephemeral archive and sidecars");
    assert!(a_loc.is_file() && b_loc.is_file(), "a live process's temp archive is never swept");
    assert!(prefixed_files(&base, c_pid).is_empty());

    // A hard kill leaves B's database (and sidecars) in TEMP: no Drop runs.
    b.kill().expect("kill child B");
    let _ = b.wait();
    assert!(b_loc.is_file(), "a killed process leaves its ephemeral archive behind");
    let b_left = prefixed_files(&base, b_pid);
    assert!(!b_left.is_empty(), "residue is observable: {b_left:?}");
    assert!(b_left.iter().any(|name| name.ends_with(".sqlite")), "{b_left:?}");

    // D starts in the same temp directory: its startup sweep removes the dead
    // process's files, keeps the live process's file, and cleans up after itself.
    let (mut d, d_out) = spawn("sweep", "d");
    let d_status = d.wait().expect("wait for sweep child D");
    let d_pid = d.id();
    assert!(d_status.success(), "sweep child exits normally: {d_status:?}");
    let d_text = wait_for_child_report(&d_out, Duration::from_secs(5));
    let mut d_lines = d_text.lines();
    let d_loc = PathBuf::from(d_lines.next().unwrap());
    let swept_dead: usize = d_lines.next().unwrap().parse().unwrap();
    assert!(swept_dead >= 1, "the next start sweeps the killed process's leftover: {swept_dead}");
    assert!(prefixed_files(&base, b_pid).is_empty(), "B's db and sidecars are gone after the sweep: {:?}", prefixed_files(&base, b_pid));
    assert!(!d_loc.exists(), "D's own archive is removed on its normal exit");
    assert!(a_loc.is_file(), "the still-live A is untouched by the sweep");
    assert!(prefixed_files(&base, a_pid).len() >= 1, "A still has its temp files");
    assert!(prefixed_files(&base, d_pid).is_empty());
    assert!(decoy.is_file() && unrelated.is_file(), "unrelated files in the same temp directory are untouched");

    // E exits normally: its file is cleaned by its own Drop.
    let (mut e, e_out) = spawn("normal", "e");
    let e_pid = e.id();
    let e_status = e.wait().expect("wait for normal child E");
    assert!(e_status.success(), "normal child exits: {e_status:?}");
    let e_loc = PathBuf::from(wait_for_child_report(&e_out, Duration::from_secs(5)).lines().next().unwrap());
    assert!(!e_loc.exists(), "normal exit cleanup removes the ephemeral archive");
    assert!(prefixed_files(&base, e_pid).is_empty());

    // Finally kill A and confirm it too leaves residue; the directory is then
    // removed explicitly by the test (the process-level proof is already above).
    a.kill().expect("kill child A");
    let _ = a.wait();
    assert!(a_loc.is_file(), "killing the last holder leaves its residue for the next start's sweep");
    let _ = std::fs::remove_dir_all(&base);
}
