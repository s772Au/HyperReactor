#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{history::Archive, inference::Protocol, prompt::CachePoint};
use serde_json::{Value, json};
use std::sync::Arc;
fn point(delta: Vec<Value>) -> Arc<CachePoint> {
    CachePoint::committed(delta, vec![json!({"type":"function","name":"demo"})], Protocol::Functions).unwrap()
}
fn payload_count(path: &std::path::Path) -> i64 {
    rusqlite::Connection::open(path).unwrap().query_row("SELECT count(*) FROM payloads", [], |r| r.get(0)).unwrap()
}
fn segment_payload(path: &std::path::Path, cp: i64) -> i64 {
    rusqlite::Connection::open(path).unwrap().query_row("SELECT payload FROM segments WHERE cp=? ORDER BY pos LIMIT 1", [cp], |r| r.get(0)).unwrap()
}
fn fresh_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("phase9-{}-{}-{}.sqlite", tag, std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
}
#[test]
fn repeated_identical_payload_reuses_committed_row_and_changes_still_insert() {
    let path = fresh_path("memo");
    let mut archive = Archive::open(&path).unwrap();
    let a = "A".repeat(65_536);
    let b = "B".repeat(65_536);
    let delta = |body: &str| vec![json!({"role":"user","content":[{"type":"input_text","text":"bench"},{"type":"input_image","image_url":format!("data:image/jpeg;base64,{body}")}]})];
    let p1 = point(delta(&a)); let id1 = archive.save(&p1).unwrap();
    let n1 = payload_count(&path); let pay1 = segment_payload(&path, id1);
    let p2 = point(delta(&a)); let id2 = archive.save(&p2).unwrap();
    assert_ne!(id1, id2);
    assert_eq!(payload_count(&path), n1, "identical body must not add a payload row");
    assert_eq!(segment_payload(&path, id2), pay1, "hit returns the same committed payload row id");
    assert_eq!(archive.load(id1).unwrap().items().collect::<Vec<_>>(), archive.load(id2).unwrap().items().collect::<Vec<_>>());
    let p3 = point(delta(&b)); let id3 = archive.save(&p3).unwrap();
    let n3 = payload_count(&path); let pay3 = segment_payload(&path, id3);
    assert_eq!(n3, n1 + 1, "different body must use existing encode/bucket/insert miss path");
    assert_ne!(pay3, pay1);
    let p4 = point(delta(&b)); let id4 = archive.save(&p4).unwrap();
    assert_eq!(payload_count(&path), n3);
    assert_eq!(segment_payload(&path, id4), pay3);
    drop(archive);
    let reopened = Archive::open(&path).unwrap();
    assert_eq!(reopened.load(id1).unwrap().items().collect::<Vec<_>>(), p1.items().collect::<Vec<_>>());
    assert_eq!(reopened.load(id3).unwrap().items().collect::<Vec<_>>(), p3.items().collect::<Vec<_>>());
    drop(reopened);
    for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", path.display())); }
}
