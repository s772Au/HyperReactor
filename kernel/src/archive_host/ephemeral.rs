use crate::checkpoint::process_alive;
use std::{
    collections::HashMap,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

/// Owns the private SQLite temporary database used to emulate an in-memory
/// archive with real WAL. It is cloned into every `Archive` connection (host
/// reader, writer thread, Harness) and into the host, so Drop removes the
/// database and its `-wal`/`-shm` sidecars only after the last connection is
/// closed. Shared-cache `:memory:` cannot use WAL and returns SQLITE_LOCKED
/// from the writer when another connection reads; a private WAL file gives
/// ordinary busy handling with no shared-cache table locks.
pub(super) struct TempArchiveFiles {
    pub(super) path: std::path::PathBuf,
}

impl Drop for TempArchiveFiles {
    fn drop(&mut self) {
        for suffix in ["-wal", "-shm", "-journal", "", ".revocations"] {
            let mut path = self.path.clone().into_os_string();
            path.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(path));
        }
    }
}

static NEXT_TEMP_ARCHIVE: AtomicU64 = AtomicU64::new(0);

/// Name prefix of every host-private temporary archive. The process id is part
/// of the name (`hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite`) so a later
/// start can tell a leftover of a dead process from a live host's file.
pub const TEMP_ARCHIVE_PREFIX: &str = "hyperreact-archive-host-";
const TEMP_ARCHIVE_SUFFIXES: [&str; 5] = ["", "-wal", "-shm", "-journal", ".revocations"];

/// The `.sqlite` file name (no directory) a temp entry belongs to, or `None`
/// when the name is not one of our temp archive files or sidecars.
fn temp_archive_base(name: &str) -> Option<&str> {
    let index = name.find(".sqlite")?;
    let base = &name[..index + ".sqlite".len()];
    let tail = &name[index + ".sqlite".len()..];
    if !base.starts_with(TEMP_ARCHIVE_PREFIX)
        || !matches!(tail, "" | "-wal" | "-shm" | "-journal" | ".revocations")
    {
        return None;
    }
    let mut parts = base[TEMP_ARCHIVE_PREFIX.len()..]
        .strip_suffix(".sqlite")?
        .split('-');
    let pid: u32 = parts.next()?.parse().ok()?;
    let _id: u64 = parts.next()?.parse().ok()?;
    let nonce = parts.next()?;
    if pid == 0
        || parts.next().is_some()
        || nonce.is_empty()
        || !nonce.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(base)
}

fn temp_archive_pid(base: &str) -> Option<u32> {
    base.strip_prefix(TEMP_ARCHIVE_PREFIX)?
        .strip_suffix(".sqlite")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// Sweep host-private temporary archives in the process temp directory that
/// belong to processes that no longer exist. Called before every new
/// `ephemeral` host opens its file: a hard-killed process cannot run its
/// cleanup guard, so its database and sidecars would otherwise stay in
/// `%TEMP%` for ever. Only files named
/// `hyperreact-archive-host-<pid>-<n>-<nonce>.sqlite` with a dead pid are
/// removed; files of live processes (including this one) and unrelated files
/// are untouched. Returns the number of database files removed.
pub fn sweep_stale_ephemeral_archives() -> usize {
    sweep_stale_ephemeral_in(&std::env::temp_dir())
}

fn sweep_stale_ephemeral_in(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut bases: HashMap<std::path::PathBuf, u32> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(base) = temp_archive_base(name) else {
            continue;
        };
        let Some(pid) = temp_archive_pid(base) else {
            continue;
        };
        bases.insert(dir.join(base), pid);
    }
    let mut swept = 0;
    for (base, pid) in bases {
        if pid == std::process::id() || process_alive(pid) != Some(false) {
            continue;
        }
        let mut removed = false;
        for suffix in TEMP_ARCHIVE_SUFFIXES {
            let mut path = base.clone().into_os_string();
            path.push(suffix);
            if std::fs::remove_file(std::path::PathBuf::from(path)).is_ok() {
                removed = true;
            }
        }
        if removed {
            swept += 1;
        }
    }
    swept
}

pub(super) fn private_temp_archive_path() -> Result<std::path::PathBuf, super::Error> {
    let dir = std::env::temp_dir();
    // Sweep dead processes' leftovers before allocating a new file; a live
    // host's file is never touched (its pid answers as alive, and this process
    // never removes its own pid's files). Failure to read the directory is not
    // fatal here: the create_new below reports the real error.
    let _ = sweep_stale_ephemeral_in(&dir);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    for _ in 0..128 {
        let id = NEXT_TEMP_ARCHIVE.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "hyperreact-archive-host-{}-{id}-{nonce}.sqlite",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(super::Error::QueryFailed(format!(
                    "cannot create temporary archive file {}: {error}",
                    path.display()
                )));
            }
        }
    }
    Err(super::Error::QueryFailed(
        "cannot allocate a unique temporary archive file".into(),
    ))
}
