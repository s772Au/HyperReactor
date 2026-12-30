//! Synthetic, reproducible fixed-prefix branch storage comparison.
use hyperreactor_kernel::{
    Decision, Kernel, Rights, history::Archive, inference::Protocol, prompt::CachePoint,
    timing::Window,
};
use serde_json::json;
use std::{
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
fn main() {
    let dir = Path::new("target").join(format!(
        "history-probe-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.db");
    let mut db = Archive::open(&path).unwrap();
    let root = CachePoint::committed(
        vec![json!({"role":"system","content":"a".repeat(16384)})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    assert!(k.bind_prompt(h, root, vec![]));
    let mut full = 0;
    let mut writes = vec![];
    let mut w = Window::new(16);
    let mut ids = vec![];
    let mut points = vec![];
    for i in 0..600 {
        let t = k.dispatch(h).unwrap();
        let s = k.open_stream(t, i).unwrap();
        k.close_stream(s, i).unwrap();
        let mut t = k.collect_stream(s, &mut w).unwrap().unwrap();
        let p = k
            .commit_branch(
                &mut t,
                vec![json!({"role":"assistant","content":format!("observation {i}")})],
            )
            .unwrap();
        k.finish(t, Decision::Renew);
        full += serde_json::to_vec(&p.items().collect::<Vec<_>>())
            .unwrap()
            .len();
        let at = Instant::now();
        ids.push(db.save(&p).unwrap());
        writes.push(at.elapsed().as_nanos());
        points.push(p);
    }
    writes.sort_unstable();
    let at = Instant::now();
    let hits = db
        .select(
            &ids,
            "SELECT cp FROM items WHERE body GLOB ?1",
            &["*observation 599*"],
        )
        .unwrap();
    let us = at.elapsed().as_micros();
    assert_eq!(hits, vec![vec![json!(ids[599])]]);
    drop(db);
    let bytes = std::fs::metadata(&path).unwrap().len();
    println!(
        "600 full JSON histories: {full} bytes. SQLite after close: {bytes} bytes. Save median {} ns, p95 {} ns. Scoped lookup including projection {us} us.",
        writes[299], writes[569]
    );
    std::fs::remove_file(path).unwrap();
    let path = dir.join("async.db");
    let writer = hyperreactor_kernel::history::Writer::start(Archive::open(&path).unwrap(), 600);
    let mut send = Vec::with_capacity(600);
    let start = Instant::now();
    for p in points {
        let at = Instant::now();
        writer.enqueue(p).unwrap();
        send.push(at.elapsed().as_nanos());
    }
    assert_eq!(writer.finish().unwrap(), 600);
    let duration = start.elapsed();
    send.sort_unstable();
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM checkpoints", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        601
    );
    drop(db);
    println!(
        "Enqueue median {} ns, p95 {} ns. Background batch of 600 through flush {duration:?}",
        send[299], send[569]
    );
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
