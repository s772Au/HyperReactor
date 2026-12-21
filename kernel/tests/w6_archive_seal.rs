#![cfg(feature = "sqlite")]
//! W6 seal: memory bounds and explicit failure edges around the shared
//! archive host (W6.5/W6.7).
use hyperreactor_kernel::{
    archive_host::{ArchiveHost, EditOp, EVENT_LOG_CAPACITY, RoundRef, WRITE_QUEUE},
    inference::Protocol,
    prompt::CachePoint,
};
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::{Duration, SystemTime, UNIX_EPOCH}};

fn temp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "hyperreactor-seal-{tag}-{}-{}.sqlite",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
    ))
}

fn cleanup(path: &PathBuf) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

fn root_point() -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role":"system","content":"steady"}), json!({"role":"user","content":"alpha"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap()
}

#[test]
fn undrained_archive_events_are_bounded_and_loss_is_reported() {
    let mut host = ArchiveHost::ephemeral().unwrap();
    let root = root_point();
    let root_id = host.save(None, &root).unwrap();
    assert_eq!(host.drain_events().len(), 0, "saving is not an edit event");
    let mut nodes = Vec::new();
    for index in 0..(EVENT_LOG_CAPACITY + 14) {
        let outcome = host
            .edit(&RoundRef::host(root_id), &[EditOp::Keep(1), EditOp::Edit(1, format!("v{index}"))])
            .unwrap_or_else(|e| panic!("edit {index} failed: {e}"));
        nodes.push(outcome.node);
        let _ = outcome;
    }
    // The event log never grows past its capacity; the loss is counted.
    assert_eq!(host.dropped_events(), 14, "exactly the displaced events are counted");
    let retained = host.drain_events();
    assert_eq!(retained.len(), EVENT_LOG_CAPACITY, "the undrained log is capped");
    assert_eq!(host.dropped_events(), 14, "draining does not hide the cumulative loss");
    assert!(matches!(&retained[0], hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node, .. } if *node == nodes[14]));
    assert!(matches!(retained.last().unwrap(), hyperreactor_kernel::archive_host::ArchiveEvent::Edited { node, .. } if *node == *nodes.last().unwrap()));
    assert!(host.drain_events().is_empty(), "a drained log starts empty");
    // Every edit is still an immutable, loadable node; only the notice log is bounded.
    for &node in &nodes {
        assert!(host.prefix(node).is_ok(), "edit node {node} is loadable");
    }
    host.close().unwrap();
}

#[test]
fn pending_recovery_list_stays_bounded_for_undrained_commits_and_is_pruned_by_await() {
    let host = ArchiveHost::ephemeral().unwrap();
    let mut last_queued = 0u64;
    let mut accepted = 0usize;
    let mut refused_full = false;
    for index in 0..(WRITE_QUEUE * 2) {
        let point = CachePoint::committed(
            vec![json!({"role":"assistant","content": format!("uncoupled-{index}")})],
            vec![],
            Protocol::Functions,
        )
        .unwrap();
        match host.commit(None, point) {
            Ok(()) => {
                accepted += 1;
                last_queued = host.writer_watermark().0;
            }
            Err(error) => {
                assert!(error.to_string().contains("queue is full"), "only a full bounded queue may refuse: {error}");
                refused_full = true;
                break;
            }
        }
        // Never await or call writes_ready: only commit pruning can bound the list.
        let pending = host.pending_points();
        assert!(
            pending <= WRITE_QUEUE + 32,
            "pending recovery list is bounded by the writer queue plus one batch: {pending}"
        );
    }
    assert!(refused_full, "the bounded writer queue must fill and refuse explicitly");
    assert!(accepted >= WRITE_QUEUE, "the firehose filled the bounded queue: accepted={accepted}");
    // Wait for the writer to stamp everything without using ArchiveHost::await_writes.
    for _ in 0..10_000 {
        if host.writer_watermark().1 >= last_queued {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(host.writer_watermark().1 >= last_queued, "writer stamped every accepted point");
    // One more commit prunes every stamped point; only the new point is retained.
    let extra = CachePoint::committed(
        vec![json!({"role":"assistant","content":"extra"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    host.commit(None, extra).unwrap();
    assert_eq!(host.pending_points(), 1, "stamped points are pruned at the next commit");
    assert!(host.await_writes(Duration::from_secs(10)), "the last commit is visible");
    assert_eq!(host.pending_points(), 0, "a successful await_writes prunes stamped pending points");
    assert!(host.caught_up());
    host.close().unwrap();
}

#[test]
fn a_read_only_archive_file_is_refused_explicitly_instead_of_running_degraded() {
    let path = temp("readonly");
    {
        let mut host = ArchiveHost::open(&path).unwrap();
        let root = root_point();
        host.save(None, &root).unwrap();
        host.close().unwrap();
    }
    assert!(path.is_file());
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    match ArchiveHost::open(&path) {
        Ok(host) => {
            let _ = host.close();
            panic!("a read-only archive file must be refused, not opened as a degraded host");
        }
        Err(error) => {
            let message = error.to_string();
            assert!(
                message.contains("readonly") || message.contains("read-only") || message.contains("query failed"),
                "the refusal names a read-only/query failure: {message}"
            );
        }
    }
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(&path, permissions).unwrap();
    cleanup(&path);
}
