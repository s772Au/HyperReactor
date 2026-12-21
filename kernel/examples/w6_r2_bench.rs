#![cfg(feature = "sqlite")]
//! W6-r2 small same-load archive microbenchmark (evidence tooling).
//!
//! Measures, for the same payload and sample count on this machine, the two
//! supported archive backings of ArchiveHost: the default `ephemeral` private
//! temp file and a `durable` archive.path file. Reported:
//!   * enqueue latency of ArchiveHost::commit (host-thread call, returns once queued),
//!   * visibility latency from commit() to a successful bounded await_writes,
//!   * bounded sql_query latency (Rows/Empty answers; includes the watermark ledger),
//!   * on-disk bytes of db + -wal + -shm while the host is open after the batch.
//! This is a single non-interleaved run: use it as an order-of-magnitude check,
//! not as a controlled before/after comparison. Run:
//!   cargo run --offline --all-features --example w6_r2_bench -- [samples]
use hyperreactor_kernel::{
    archive_host::{ArchiveHost, RoundRef},
    inference::Protocol,
    prompt::CachePoint,
    sql_source::SqlText,
};
use serde_json::json;
use std::{sync::Arc, time::{Duration, Instant}};

fn point(index: usize) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![
            json!({"role": "user", "content": format!("bench-{index} {}", "x".repeat(512))}),
            json!({"role": "assistant", "content": format!("reply-{index}")}),
        ],
        vec![],
        Protocol::Functions,
    )
    .unwrap()
}

fn micros(d: Duration) -> f64 { d.as_secs_f64() * 1_000_000.0 }

fn percentile(sorted: &[f64], p: usize) -> f64 {
    let index = ((sorted.len() * p) / 100).min(sorted.len().saturating_sub(1));
    sorted[index]
}

fn bench(label: &str, mut host: ArchiveHost, samples: usize) {
    let location = host.location().expect("wired").to_owned();
    // Warm-up: the first commit also creates the payload/checkpoint for the root.
    host.commit(None, point(usize::MAX)).expect("warm-up commit");
    assert!(host.await_writes(Duration::from_secs(10)), "warm-up commit becomes visible");
    let mut enqueue = Vec::with_capacity(samples);
    let mut visible = Vec::with_capacity(samples);
    for index in 0..samples {
        let cp = point(index);
        let started = Instant::now();
        host.commit(None, cp).expect("commit");
        enqueue.push(micros(started.elapsed()));
        let started = Instant::now();
        assert!(host.await_writes(Duration::from_secs(10)), "commit {index} becomes visible");
        visible.push(micros(started.elapsed()));
    }
    let mut query = Vec::with_capacity(200);
    for _ in 0..200 {
        let started = Instant::now();
        let answer = host
            .sql_query(&RoundRef::host_mapped(), "SELECT count(*) AS n FROM checkpoints", &[])
            .expect("query succeeds");
        assert!(matches!(answer, SqlText::Rows { .. }), "rows expected, got {answer:?}");
        query.push(micros(started.elapsed()));
    }
    let watermarks = host.query_watermarks().len();
    let last = host.query_watermarks().into_iter().last().expect("a watermark was recorded");
    assert!(last.succeeded() && last.reached(), "the last successful query reached its watermark: {last:?}");
    let size = |suffix: &str| -> u64 {
        let mut path = std::path::PathBuf::from(&location).into_os_string();
        path.push(suffix);
        std::fs::metadata(std::path::PathBuf::from(path)).map(|meta| meta.len()).unwrap_or(0)
    };
    let (db, wal, shm) = (size(""), size("-wal"), size("-shm"));
    enqueue.sort_by(|a, b| a.partial_cmp(b).unwrap());
    visible.sort_by(|a, b| a.partial_cmp(b).unwrap());
    query.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "W6_R2_ARCHIVE_BENCH mode={label} samples={samples} enqueue_p50_us={:.1} enqueue_p99_us={:.1} visible_p50_us={:.1} visible_p99_us={:.1} visible_max_us={:.1} query_p50_us={:.1} query_p99_us={:.1} query_max_us={:.1} recorded_watermarks={watermarks} last_required={} last_visible_tickets={} db_bytes={db} wal_bytes={wal} shm_bytes={shm} total_bytes={} location_prefix={}",
        percentile(&enqueue, 50), percentile(&enqueue, 99),
        percentile(&visible, 50), percentile(&visible, 99), *visible.last().unwrap(),
        percentile(&query, 50), percentile(&query, 99), *query.last().unwrap(),
        last.required, last.visible_tickets, db + wal + shm,
        std::path::Path::new(&location).file_name().map(|n| n.to_string_lossy().chars().take(26).collect::<String>()).unwrap_or_default(),
    );
    let close = host.close();
    assert!(close.is_ok(), "close: {close:?}");
    if label == "ephemeral" {
        let still: Vec<String> = ["", "-wal", "-shm", "-journal"]
            .iter()
            .filter(|suffix| {
                let mut path = std::path::PathBuf::from(&location).into_os_string();
                path.push(suffix);
                std::path::PathBuf::from(path).exists()
            })
            .map(|suffix| suffix.to_string())
            .collect();
        assert!(still.is_empty(), "ephemeral files removed on clean close: {still:?}");
    }
}

fn main() {
    let samples: usize = std::env::args().nth(1).and_then(|value| value.parse().ok()).unwrap_or(60);
    let ephemeral = ArchiveHost::ephemeral().expect("ephemeral archive");
    bench("ephemeral", ephemeral, samples);
    let durable = std::env::temp_dir().join(format!("hyperreact-w6-r2-bench-{}.sqlite", std::process::id()));
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", durable.display()));
    }
    let host = ArchiveHost::open(&durable).expect("durable archive");
    bench("durable", host, samples);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", durable.display()));
    }
}
