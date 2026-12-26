#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{archive_host::ArchiveHost, history::Archive, inference::Protocol, prompt::CachePoint};
use serde_json::{Value, json};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;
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

fn parse(text: &str) -> Value { serde_json::from_str(text).unwrap() }
fn cleanup(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] { let _ = std::fs::remove_file(format!("{}{suffix}", path.display())); }
}
fn db_segment_payloads(conn: &rusqlite::Connection, cp: i64) -> Vec<i64> {
    let mut stmt = conn.prepare("SELECT payload FROM segments WHERE cp=? ORDER BY pos").unwrap();
    let rows = stmt.query_map([cp], |r| r.get::<_, i64>(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}
fn segment_payloads(path: &std::path::Path, cp: i64) -> Vec<i64> {
    db_segment_payloads(&rusqlite::Connection::open(path).unwrap(), cp)
}
fn db_payload_count(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM payloads", [], |r| r.get::<_, i64>(0)).unwrap()
}
fn db_payload_body(conn: &rusqlite::Connection, id: i64) -> String {
    conn.query_row("SELECT body FROM payloads WHERE id=?", [id], |r| r.get(0)).unwrap()
}
fn raw_body(path: &std::path::Path, id: i64) -> String {
    db_payload_body(&rusqlite::Connection::open(path).unwrap(), id)
}
fn loaded_strings(archive: &Archive, id: i64) -> Vec<String> {
    archive.load(id).unwrap().items().map(|v| v.to_string()).collect()
}
fn all_payloads(conn: &rusqlite::Connection) -> Vec<(i64, i64, String)> {
    let mut stmt = conn.prepare("SELECT id,bucket,body FROM payloads ORDER BY id").unwrap();
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    rows.map(|r| r.unwrap()).collect()
}
fn all_segments(conn: &rusqlite::Connection) -> Vec<(i64, i64, i64)> {
    let mut stmt = conn.prepare("SELECT cp,pos,payload FROM segments ORDER BY cp,pos").unwrap();
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    rows.map(|r| r.unwrap()).collect()
}
fn all_checkpoint_links(conn: &rusqlite::Connection) -> Vec<(i64, Option<i64>, i64)> {
    let mut stmt = conn.prepare("SELECT id,parent,catalog FROM checkpoints ORDER BY id").unwrap();
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

fn alternating_fixture() -> (Value, Value) {
    let heavy_body = "H".repeat(128 * 1024);
    let heavy = json!({"role":"user","content":[{"type":"input_text","text":"heavy alternating marker"},{"type":"input_image","image_url":format!("data:image/jpeg;base64,{heavy_body}")}]});
    let light = json!({"role":"user","content":[{"type":"input_text","text":"light alternating marker"}]});
    (heavy, light)
}

#[test]
fn alternating_heavy_and_light_reuse_committed_rows_across_runs_and_reopen() {
    let path = fresh_path("alternate");
    cleanup(&path);
    let (heavy, light) = alternating_fixture();
    let mut archive = Archive::open(&path).unwrap();
    let mut heavy_payload = None;
    let mut light_payload = None;
    let mut heavy_checkpoints = Vec::new();
    let mut light_checkpoints = Vec::new();
    for round in 0..4 {
        let ih = archive.save(&point(vec![heavy.clone()])).unwrap();
        let hp = segment_payloads(&path, ih);
        assert_eq!(hp.len(), 1, "round {round}: heavy is one segment");
        let il = archive.save(&point(vec![light.clone()])).unwrap();
        let lp = segment_payloads(&path, il);
        assert_eq!(lp.len(), 1, "round {round}: light is one segment");
        match heavy_payload {
            None => heavy_payload = Some(hp[0]),
            Some(first) => assert_eq!(hp[0], first, "round {round}: every heavy reuse returns the first committed heavy row id"),
        }
        match light_payload {
            None => light_payload = Some(lp[0]),
            Some(first) => assert_eq!(lp[0], first, "round {round}: every light reuse returns the first committed light row id"),
        }
        heavy_checkpoints.push(ih);
        light_checkpoints.push(il);
    }
    assert_eq!(payload_count(&path), 3, "only the shared catalog, one heavy and one light payload exist after four H,L pairs");
    for (round, id) in heavy_checkpoints.iter().enumerate() {
        assert_eq!(loaded_strings(&archive, *id), vec![heavy.to_string()], "round {round}: heavy checkpoint loads exact bytes");
    }
    for (round, id) in light_checkpoints.iter().enumerate() {
        assert_eq!(loaded_strings(&archive, *id), vec![light.to_string()], "round {round}: light checkpoint loads exact bytes");
    }
    drop(archive);
    // The reopened connection has an empty memo and resolves the same old rows through SQL.
    let mut reopened = Archive::open(&path).unwrap();
    let ih = reopened.save(&point(vec![heavy.clone()])).unwrap();
    let il = reopened.save(&point(vec![light.clone()])).unwrap();
    assert_eq!(segment_payloads(&path, ih), vec![heavy_payload.unwrap()]);
    assert_eq!(segment_payloads(&path, il), vec![light_payload.unwrap()]);
    assert_eq!(payload_count(&path), 3, "reopen reuse adds no payload row");
    assert_eq!(loaded_strings(&reopened, ih), vec![heavy.to_string()]);
    assert_eq!(loaded_strings(&reopened, il), vec![light.to_string()]);
    drop(reopened);
    cleanup(&path);
}

#[test]
fn archive_host_alternating_commits_keep_rows_and_wal_visibility_intact() {
    let mut host = ArchiveHost::ephemeral().unwrap();
    let location = host.location().unwrap().to_owned();
    let inspect = rusqlite::Connection::open(&location).unwrap();
    let (heavy, light) = alternating_fixture();
    let mut heavy_payload = None;
    let mut light_payload = None;
    for round in 0..4 {
        let ph = point(vec![heavy.clone()]);
        let pl = point(vec![light.clone()]);
        host.commit(None, Arc::clone(&ph)).unwrap();
        host.commit(None, Arc::clone(&pl)).unwrap();
        assert!(host.await_writes(Duration::from_secs(10)), "round {round}: writer makes both points visible");
        let ih = host.node_of(&ph).expect("stamped heavy checkpoint");
        let il = host.node_of(&pl).expect("stamped light checkpoint");
        let hp = db_segment_payloads(&inspect, ih);
        let lp = db_segment_payloads(&inspect, il);
        assert_eq!(hp.len(), 1, "round {round}: host heavy is one segment");
        assert_eq!(lp.len(), 1, "round {round}: host light is one segment");
        match heavy_payload {
            None => heavy_payload = Some(hp[0]),
            Some(first) => assert_eq!(hp[0], first, "round {round}: host heavy keeps its exact committed row id"),
        }
        match light_payload {
            None => light_payload = Some(lp[0]),
            Some(first) => assert_eq!(lp[0], first, "round {round}: host light keeps its exact committed row id"),
        }
    }
    assert_eq!(db_payload_count(&inspect), 3, "the host path adds only catalog, heavy and light payload rows");

    // A WAL reader snapshot opened before the next alternating pair must stay on its old view,
    // even after await_writes confirms the new points are committed and visible to new readers.
    let reader = rusqlite::Connection::open(&location).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let snapshot_checkpoints: i64 = reader.query_row("SELECT count(*) FROM checkpoints", [], |r| r.get(0)).unwrap();
    let snapshot_payloads: i64 = reader.query_row("SELECT count(*) FROM payloads", [], |r| r.get(0)).unwrap();
    let ph = point(vec![heavy.clone()]);
    let pl = point(vec![light.clone()]);
    host.commit(None, Arc::clone(&ph)).unwrap();
    host.commit(None, Arc::clone(&pl)).unwrap();
    assert!(host.await_writes(Duration::from_secs(10)), "fifth pair becomes visible beside the open WAL snapshot");
    let ih = host.node_of(&ph).expect("stamped fifth heavy checkpoint");
    let il = host.node_of(&pl).expect("stamped fifth light checkpoint");
    assert_eq!(db_payload_count(&inspect), 3, "memo-hit pair adds no payload rows");
    assert_eq!(db_segment_payloads(&inspect, ih), vec![heavy_payload.unwrap()]);
    assert_eq!(db_segment_payloads(&inspect, il), vec![light_payload.unwrap()]);
    let snapshot_checkpoints_after: i64 = reader.query_row("SELECT count(*) FROM checkpoints", [], |r| r.get(0)).unwrap();
    let snapshot_payloads_after: i64 = reader.query_row("SELECT count(*) FROM payloads", [], |r| r.get(0)).unwrap();
    assert_eq!(snapshot_checkpoints_after, snapshot_checkpoints, "the old WAL snapshot did not observe the later commits");
    assert_eq!(snapshot_payloads_after, snapshot_payloads, "the old WAL snapshot did not observe later payload visibility");
    let fresh_reader = rusqlite::Connection::open(&location).unwrap();
    let fresh_checkpoints: i64 = fresh_reader.query_row("SELECT count(*) FROM checkpoints", [], |r| r.get(0)).unwrap();
    assert_eq!(fresh_checkpoints, snapshot_checkpoints + 2, "a new reader sees both committed checkpoints after await_writes");
    reader.execute_batch("COMMIT").unwrap();
    let checkpoint_count_after: i64 = reader.query_row("SELECT count(*) FROM checkpoints", [], |r| r.get(0)).unwrap();
    assert_eq!(checkpoint_count_after, snapshot_checkpoints + 2, "after the snapshot ends, the reader sees the committed pair");
    let reader_archive = host.open_connection().unwrap();
    assert_eq!(loaded_strings(&reader_archive, ih), vec![heavy.to_string()]);
    assert_eq!(loaded_strings(&reader_archive, il), vec![light.to_string()]);
    drop(reader_archive);
    drop(fresh_reader);
    drop(reader);
    drop(inspect);
    let close = host.close();
    assert!(close.is_ok(), "host close: {close:?}");
}

#[test]
fn bounded_memo_matches_fresh_connection_semantics_byte_for_byte() {
    let path_memo = fresh_path("equiv-memo");
    let path_cold = fresh_path("equiv-cold");
    cleanup(&path_memo);
    cleanup(&path_cold);
    let (heavy, light) = alternating_fixture();
    let values = vec![
        heavy.clone(), light.clone(), heavy.clone(), light.clone(),
        parse("0.0"), parse("-0.0"), parse("1"), parse("1.0"), parse("0.0"), parse("1"),
        parse("\"1\""), json!({"a":1,"b":[true,null]}), json!({"b":[true,null],"a":1}), light.clone(),
    ];
    let mut memo = Archive::open(&path_memo).unwrap();
    let mut memo_ids = Vec::new();
    for value in &values { memo_ids.push(memo.save(&point(vec![value.clone()])).unwrap()); }
    // Each save uses a newly opened Archive, so its memo is empty: this is the
    // existing to_string -> hash -> SQLite bucket+body lookup/INSERT path.
    let mut cold_ids = Vec::new();
    for value in &values {
        let mut cold = Archive::open(&path_cold).unwrap();
        cold_ids.push(cold.save(&point(vec![value.clone()])).unwrap());
    }
    assert_eq!(memo_ids, cold_ids, "memo and no-memo saves allocate the same checkpoint ids on fresh databases");
    let memo_db = rusqlite::Connection::open(&path_memo).unwrap();
    let cold_db = rusqlite::Connection::open(&path_cold).unwrap();
    assert_eq!(all_payloads(&memo_db), all_payloads(&cold_db), "payload ids, bucket hashes and raw body text match a connection with no memo byte-for-byte");
    assert_eq!(all_segments(&memo_db), all_segments(&cold_db), "segment positions and payload ids match a connection with no memo");
    assert_eq!(all_checkpoint_links(&memo_db), all_checkpoint_links(&cold_db), "checkpoint ids, parents and catalog payload ids match");
    for (index, value) in values.iter().enumerate() {
        let cp = memo_ids[index];
        let ids = db_segment_payloads(&memo_db, cp);
        assert_eq!(ids.len(), 1);
        let body = db_payload_body(&memo_db, ids[0]);
        assert_eq!(body, value.to_string(), "case {index}: raw payload body keeps exact serialization");
        let bucket: i64 = memo_db.query_row("SELECT bucket FROM payloads WHERE id=?", [ids[0]], |r| r.get(0)).unwrap();
        let mut hasher = DefaultHasher::new();
        body.hash(&mut hasher);
        assert_eq!(bucket, hasher.finish() as i64, "case {index}: bucket hash is unchanged");
        assert_eq!(loaded_strings(&memo, cp), vec![value.to_string()], "case {index}: load reconstructs exact bytes");
    }
    let before_payloads = all_payloads(&memo_db);
    let before_segments = all_segments(&memo_db);
    let before_links = all_checkpoint_links(&memo_db);
    drop(memo_db);
    drop(cold_db);
    drop(memo);
    // Reopen: the new empty memo must reuse all old payload rows via SQL and
    // append only new checkpoints/segment rows, with the same payload ids.
    let mut reopened = Archive::open(&path_memo).unwrap();
    let mut reopened_ids = Vec::new();
    for value in &values { reopened_ids.push(reopened.save(&point(vec![value.clone()])).unwrap()); }
    let after_db = rusqlite::Connection::open(&path_memo).unwrap();
    assert_eq!(all_payloads(&after_db), before_payloads, "reopen reuse changes no payload row, bucket or body");
    let after_segments = all_segments(&after_db);
    assert_eq!(&after_segments[..before_segments.len()], &before_segments[..], "old segment rows are untouched");
    assert_eq!(after_segments.len(), before_segments.len() * 2, "the second run appends one segment row per checkpoint");
    for (index, new_cp) in reopened_ids.iter().enumerate() {
        assert_eq!(db_segment_payloads(&after_db, *new_cp), db_segment_payloads(&after_db, memo_ids[index]), "case {index}: reopened memo reuses the same payload id");
        assert_eq!(loaded_strings(&reopened, *new_cp), vec![values[index].to_string()]);
    }
    for (index, old_cp) in memo_ids.iter().enumerate() {
        assert_eq!(loaded_strings(&reopened, *old_cp), vec![values[index].to_string()], "case {index}: old checkpoint still loads exact bytes");
    }
    let links = all_checkpoint_links(&after_db);
    assert_eq!(&links[..before_links.len()], &before_links[..], "old checkpoint links are untouched");
    drop(reopened);
    drop(after_db);
    cleanup(&path_memo);
    cleanup(&path_cold);
}

#[test]
fn failed_transaction_does_not_publish_rolled_back_payload_ids() {
    let path = fresh_path("memo-rollback");
    cleanup(&path);
    let (heavy, light) = alternating_fixture();
    let mut archive = Archive::open(&path).unwrap();
    let ih = archive.save(&point(vec![heavy.clone()])).unwrap();
    let il = archive.save(&point(vec![light.clone()])).unwrap();
    let heavy_row = segment_payloads(&path, ih);
    let light_row = segment_payloads(&path, il);
    // Both payloads are now in the committed memo (capacity two), in L,H order.
    let before_rows = payload_count(&path);
    let pages: i64 = rusqlite::Connection::open(&path).unwrap().query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
    archive.limit_pages((pages + 32) as u32).unwrap();
    let c = json!({"role":"user","content":"C_ROLLBACK_MEMO_MARK".repeat(2_800)});
    let d = json!({"role":"user","content":"D_ROLLBACK_MEMO_MARK".repeat(65_536)});
    let pc = point(vec![c.clone(), d.clone()]);
    assert!(archive.save(&pc).is_err(), "the second item exceeds the capped page budget and rolls back the first item's payload row too");
    assert_eq!(payload_count(&path), before_rows, "a failed transaction leaves no rolled-back payload rows");
    let leaked: i64 = rusqlite::Connection::open(&path).unwrap().query_row("SELECT count(*) FROM payloads WHERE body LIKE '%ROLLBACK_MEMO_MARK%'", [], |r| r.get(0)).unwrap();
    assert_eq!(leaked, 0, "neither the fitting C nor the oversized D row survived rollback");
    archive.limit_pages(1_000_000).unwrap();
    // The previously committed memo entries stay usable and unchanged after the rollback.
    let ih2 = archive.save(&point(vec![heavy.clone()])).unwrap();
    let il2 = archive.save(&point(vec![light.clone()])).unwrap();
    assert_eq!(segment_payloads(&path, ih2), heavy_row, "rollback did not evict or corrupt the committed heavy entry");
    assert_eq!(segment_payloads(&path, il2), light_row, "rollback did not evict or corrupt the committed light entry");
    assert_eq!(payload_count(&path), before_rows, "rollback published no bad payload entry and added no row");
    // C entered only the transaction-local memo before D failed. Saving C now
    // must miss, insert its own row and succeed; a leaked rolled-back id would
    // fail the segments -> payloads foreign key instead.
    let ic = archive.save(&point(vec![c.clone()])).unwrap();
    assert_eq!(payload_count(&path), before_rows + 1, "C was not falsely present in the committed memo");
    let c_row = segment_payloads(&path, ic);
    assert_eq!(c_row.len(), 1);
    assert_eq!(raw_body(&path, c_row[0]), c.to_string(), "the later C payload serializes exactly");
    assert!(raw_body(&path, c_row[0]).contains("ROLLBACK_MEMO_MARK"));
    assert_eq!(loaded_strings(&archive, ic), vec![c.to_string()]);
    drop(archive);
    cleanup(&path);
}

#[test]
fn recovered_writer_starts_with_fresh_memo_and_reuses_exact_payloads() {
    let mut host = ArchiveHost::ephemeral_limited(200).unwrap();
    let location = host.location().unwrap().to_owned();
    let small = point(vec![json!({"role":"user","content":"fits e1 recovery"})]);
    host.commit(None, Arc::clone(&small)).unwrap();
    assert!(host.await_writes(Duration::from_secs(5)), "the capped writer commits the small point");
    let small_id = host.node_of(&small).expect("small checkpoint stamped");
    let small_payload = db_segment_payloads(&rusqlite::Connection::open(&location).unwrap(), small_id);

    let big_value = json!({"role":"user","content":"R".repeat(1_600_000)});
    let big = point(vec![big_value.clone()]);
    host.commit(None, Arc::clone(&big)).unwrap();
    let mut failed = false;
    for _ in 0..2_000 {
        if host.writer_failed() { failed = true; break; }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(failed, "the page-capped writer stops and reports failure");
    assert!(!host.await_writes(Duration::from_millis(30)), "the failed batch is not visible");

    // recover_writer opens a fresh Archive connection (therefore an empty encode memo)
    // and re-enqueues only the unstamped big point.
    assert!(host.recover_writer(), "the failed writer restarts on a fresh connection");
    assert!(host.await_writes(Duration::from_secs(10)), "the recovered writer commits the pending big point");
    assert!(!host.writer_failed(), "the recovered writer is healthy");
    assert!(host.writer_restarts() >= 1);
    let big_id = host.node_of(&big).expect("the recovered writer stamped the pending point");
    let inspect = rusqlite::Connection::open(&location).unwrap();
    let rows_after_recovery = db_payload_count(&inspect);
    let big_rows = db_segment_payloads(&inspect, big_id);
    assert_eq!(big_rows.len(), 1);
    assert_eq!(db_payload_body(&inspect, big_rows[0]), big_value.to_string(), "recovered pending payload commits exact bytes");

    // After recovery the small point is not in the fresh memo: it misses and
    // resolves its old row through SQL without adding a payload row.
    let small2 = point(vec![json!({"role":"user","content":"fits e1 recovery"})]);
    host.commit(None, Arc::clone(&small2)).unwrap();
    assert!(host.await_writes(Duration::from_secs(10)));
    let small2_id = host.node_of(&small2).expect("second small checkpoint stamped");
    assert_eq!(db_segment_payloads(&inspect, small2_id), small_payload, "small reuses its old committed row via SQL after recovery");
    assert_eq!(db_payload_count(&inspect), rows_after_recovery, "the small SQL-lookup hit adds no row");

    // The recovered big point is the fresh memo's only heavy payload; saving it
    // again reuses that exact id without growing payloads rows.
    let big2 = point(vec![big_value.clone()]);
    host.commit(None, Arc::clone(&big2)).unwrap();
    assert!(host.await_writes(Duration::from_secs(10)));
    let big2_id = host.node_of(&big2).expect("second big checkpoint stamped");
    assert_eq!(db_segment_payloads(&inspect, big2_id), big_rows, "the recovered writer reuses the exact big payload row id");
    assert_eq!(db_payload_count(&inspect), rows_after_recovery, "reusing the recovered big payload adds no payload row");
    let reader_archive = host.open_connection().unwrap();
    assert_eq!(loaded_strings(&reader_archive, big2_id), vec![big_value.to_string()]);
    assert_eq!(loaded_strings(&reader_archive, small2_id), vec![json!({"role":"user","content":"fits e1 recovery"}).to_string()]);
    drop(reader_archive);
    drop(inspect);
    let close = host.close();
    assert!(close.is_ok(), "host close: {close:?}");
}
