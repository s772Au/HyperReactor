#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{
    Decision, Kernel, Rights,
    history::{Archive, Error, Op::*, Writer, edit_text},
    inference::Protocol,
    prompt::CachePoint,
    timing::Window,
};
use serde_json::{Value, json};
use std::sync::Arc;

fn branch(k: &mut Kernel, h: hyperreactor_kernel::Handle, delta: Vec<Value>) -> Arc<CachePoint> {
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.close_stream(s, 1).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let p = k.commit_branch(&mut t, delta).unwrap();
    k.finish(t, Decision::Renew);
    p
}
fn point() -> Arc<CachePoint> {
    CachePoint::committed(
        vec![
            json!({"role":"system","content":"stable"}),
            json!({"role":"user","content":[{"type":"input_text","text":"ABC"}]}),
            json!({"type":"function_call","call_id":"one","name":"demo"}),
            json!({"type":"function_call_output","call_id":"one","output":"ok"}),
            json!({"role":"assistant","content":"done"}),
        ],
        vec![json!({"type":"function","name":"demo"})],
        Protocol::Functions,
    )
    .unwrap()
}
#[test]
fn only_three_operations_keep_source_and_pairing() {
    let mut db = Archive::open(":memory:").unwrap();
    let root = point();
    let id = db.save(&root).unwrap();
    assert!(matches!(
        db.edit(id, &[Keep(2), Delete(1)]),
        Err(Error::Unpaired)
    ));
    assert!(matches!(db.edit(id, &[Delete(1)]), Err(Error::Protected)));
    assert!(matches!(db.edit(id, &[Keep(6)]), Err(Error::Invalid)));
    let v = db
        .edit(id, &[Keep(1), Delete(1), Edit(2, "summary".into())])
        .unwrap();
    assert_eq!(v, id + 1);
    let p = db.load(v).unwrap();
    assert_eq!(p.items().count(), 3);
    assert_eq!(p.items().nth(1).unwrap()["content"], "summary");
    assert_eq!(p.items().last().unwrap()["content"], "done");
    assert_eq!(p.tool_mentions().len(), 1);
    assert_eq!(db.load(id).unwrap().items().count(), 5);
    assert_eq!(
        db.select(
            &[id, v],
            "SELECT edited_from FROM checkpoints WHERE edited_from IS NOT NULL",
            &[]
        )
        .unwrap(),
        vec![vec![json!(id)]]
    );
    let field = db
        .edit_field(id, 1, Some(0), &[Keep(1), Edit(1, "X".into())])
        .unwrap();
    assert_eq!(
        db.load(field).unwrap().items().nth(1).unwrap()["content"][0]["text"],
        "AXC"
    );
    assert_eq!(
        edit_text("A🦀BCD", &[Keep(1), Delete(1), Edit(2, "x".into())]).unwrap(),
        "AxD"
    );
}
#[test]
fn scope_has_only_authorized_deltas_and_rejects_writes() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let root = point();
    assert!(k.bind_prompt(h, root.clone(), vec![]));
    let a = branch(&mut k, h, vec![json!({"role":"user","content":"alpha"})]);
    let b = branch(&mut k, h, vec![json!({"role":"user","content":"private"})]);
    let mut db = Archive::open(":memory:").unwrap();
    let aid = db.save(&a).unwrap();
    let bid = db.save(&b).unwrap();
    let rid = db.save(&root).unwrap();
    assert_ne!(aid, bid);
    assert_eq!(
        db.select(
            &[aid],
            "SELECT parent,trigger_id,ring FROM checkpoints",
            &[]
        )
        .unwrap(),
        vec![vec![Value::Null, json!("T1"), json!(2)]]
    );
    assert_eq!(
        db.select(
            &[rid, aid],
            "SELECT cp FROM items WHERE body GLOB ?1",
            &["*private*"]
        )
        .unwrap()
        .len(),
        0
    );
    assert_eq!(
        db.select(
            &[rid, aid],
            "SELECT cp FROM items WHERE json_extract(body,'$.content') GLOB ?1",
            &["a*"]
        )
        .unwrap(),
        vec![vec![json!(aid)]]
    );
    assert_eq!(
        db.select(&[rid, aid, bid], "SELECT count(*) FROM items", &[])
            .unwrap(),
        vec![vec![json!(7)]]
    );
    for sql in [
        "DELETE FROM items",
        "ATTACH ':memory:' AS x",
        "PRAGMA database_list",
        "SELECT * FROM payloads",
        "SELECT randomblob(42)",
    ] {
        assert!(db.select(&[aid], sql, &[]).is_err(), "{sql}");
    }
}
#[test]
fn asynchronous_save_restart_and_retarget() {
    let path = std::path::Path::new("target").join(format!(
        "hyperreact-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let root = point();
    assert!(k.bind_prompt(h, root.clone(), vec![]));
    let a = branch(
        &mut k,
        h,
        vec![json!({"role":"assistant","content":"answer"})],
    );
    let writer = Writer::start(Archive::open(&path).unwrap(), 4);
    writer.enqueue(a.clone()).unwrap();
    writer.enqueue(a.clone()).unwrap();
    assert_eq!(writer.finish().unwrap(), 2);
    {
        let raw = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            raw.query_row("SELECT count(*) FROM checkpoints", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        let mut db = Archive::open(&path).unwrap();
        let id = db.save(&a).unwrap();
        let cp = db.load(id).unwrap();
        assert_eq!(
            cp.items().collect::<Vec<_>>(),
            a.items().collect::<Vec<_>>()
        );
        assert_eq!(cp.parent().unwrap().items().count(), 5);
        let edited = db
            .edit_field(id, 5, None, &[Edit(6, "short".into())])
            .unwrap();
        assert_eq!(
            raw.query_row("SELECT count(*) FROM payloads", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            8
        );
        assert!(k.retarget_prompt(h, db.load(edited).unwrap()));
        let t = k.dispatch(h).unwrap();
        let req = k
            .responses_request(&t, 1, Window::new(1).snapshot(), |_| None)
            .unwrap();
        assert_eq!(req["input"][5]["content"], "short");
        assert_eq!(req["tools"][0]["name"], "demo");
        k.fail(t);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn live_query_precedes_archive_and_changes_are_coalesced() {
    use hyperreactor_kernel::{
        history::SqlProgram,
        prompt::{Feed, Kind, Sample},
        triggers::*,
    };
    let mut k = Kernel::new(3);
    let source = k.register(0, Rights::ALL).unwrap();
    assert!(k.bind_prompt(source, point(), vec![]));
    let cfg = |source, target| Trigger {
        source,
        target,
        policy: None,
        max_fires: 6.try_into().unwrap(),
        expires_us: 10000,
    };
    let program = k
        .register_trigger(
            1,
            Rights::FIRE | Rights::SIGNAL | Rights::RUN,
            cfg(Source::External, Target::Program(7)),
        )
        .unwrap();
    let caller = k.trigger(program, Event::External, 0, || panic!()).unwrap();
    let reader = k
        .register_trigger(2, Rights::ALL, cfg(Source::Signal, Target::Llm))
        .unwrap();
    let feed = Feed {
        id: 7,
        kind: Kind::Text,
        pre_roll_us: 0,
    };
    let sql = "SELECT json_extract(body,'$.content') FROM items ORDER BY cp DESC,pos DESC LIMIT 1";
    let mut p = SqlProgram::new(source, reader, 7, 2, sql, vec![]).unwrap();
    assert!(SqlProgram::new(source, reader, 7, 2, "DELETE FROM items", vec![]).is_err());
    for (i, text) in ["a", "a", "b"].iter().enumerate() {
        let cp = branch(
            &mut k,
            source,
            vec![json!({"role":"assistant","content":text})],
        );
        assert_eq!(p.publish(&cp).unwrap(), i != 1);
        let rev = i as i64 + 1;
        assert_eq!(p.revision(), rev);
        assert!(p.sample(reader, feed, rev + 1).is_none());
        assert!(p.sample(source, feed, rev).is_none());
        let Some(Sample::Text(v)) = p.sample(reader, feed, rev) else {
            panic!()
        };
        assert_eq!(v, json!([[text]]).to_string());
        if i != 1 {
            assert!(
                p.signal(&mut k, &caller, 3, |_, _| true, || false)
                    .is_none()
            );
            assert!(p.changed());
            let t = p.signal(&mut k, &caller, 4, |_, _| true, || true).unwrap();
            k.finish(t, Decision::Renew);
        }
        assert!(!p.changed());
        assert!(p.signal(&mut k, &caller, 4, |_, _| true, || true).is_none());
    }
    p.revoke();
    assert!(p.sample(reader, feed, 0).is_none());
    k.fail(caller);
}
