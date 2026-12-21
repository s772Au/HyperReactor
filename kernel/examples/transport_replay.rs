//! Offline replay of the synthetic SSE fixtures and the archived benchmark
//! records through the transport core. Opens no socket and needs no feature.
//!
//! Run from `kernel/`: `cargo run --offline --example transport_replay`.

use hyperreactor_kernel::transport::{
    CancelToken, PumpOptions, TransportEvent, pump, testing::archive_record_to_sse,
};
use serde_json::Value;
use std::{collections::BTreeMap, io::Read, path::PathBuf, sync::mpsc};

fn replay(bytes: &[u8]) -> (Vec<TransportEvent>, BTreeMap<String, u64>, String) {
    let (tx, rx) = mpsc::channel();
    let report = pump(
        &mut &bytes[..],
        &CancelToken::new(),
        &PumpOptions::default(),
        |event| tx.send(event).is_ok(),
    );
    drop(tx);
    let end = match &report.end {
        hyperreactor_kernel::transport::StreamEnd::Completed => "completed".to_owned(),
        hyperreactor_kernel::transport::StreamEnd::Failed(reason) => format!("failed: {reason}"),
        hyperreactor_kernel::transport::StreamEnd::Cancelled => "cancelled".to_owned(),
        hyperreactor_kernel::transport::StreamEnd::Closed => "receiver closed".to_owned(),
    };
    (rx.into_iter().collect(), report.counts, end)
}

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    println!("fixtures (kernel/tests/fixtures/sse)");
    let mut fixtures: Vec<PathBuf> = std::fs::read_dir(root.join("tests/fixtures/sse"))
        .expect("fixtures directory")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "sse"))
        .collect();
    fixtures.sort();
    for path in &fixtures {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .expect("fixture opens")
            .read_to_end(&mut bytes)
            .expect("fixture reads");
        let (events, counts, end) = replay(&bytes);
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                TransportEvent::TextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        println!(
            "  {name:<20} events={:<3} frames={} end={end} text={text:?}",
            events.len(),
            counts.values().sum::<u64>()
        );
    }

    println!("archive (kernel/benchmarks)");
    for file in ["deepseek-symbols.jsonl", "deepseek-symbols-pilot.jsonl"] {
        let text =
            std::fs::read_to_string(root.join("benchmarks").join(file)).expect("archive reads");
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        let (mut records, mut unparsed) = (0, Vec::new());
        for (number, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            records += 1;
            let rebuilt = serde_json::from_str::<Value>(line)
                .map_err(|e| format!("not JSON ({e})"))
                .and_then(|record| archive_record_to_sse(&record));
            match rebuilt {
                Ok(stream) => {
                    let (_, record_counts, _) = replay(stream.as_bytes());
                    for (name, count) in record_counts {
                        *counts.entry(name).or_default() += count;
                    }
                }
                Err(reason) => unparsed.push(format!("record {}: {reason}", number + 1)),
            }
        }
        println!("  {file}: records={records} unparsed={unparsed:?} events={counts:?}");
    }
}
