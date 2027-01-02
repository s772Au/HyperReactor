#![cfg(feature = "sqlite")]
//! Node and field level authorization for context edits and scoped queries.
use hyperreactor_kernel::{
    Decision, Kernel, Rights, Ring,
    archive_host::{ArchiveHost, EditOp, Error as HostError, RoundRef},
    history::{Archive, ContentClass, Error, Op::*, Principal, Scope, Verb, Writer},
    inference::Protocol,
    prompt::CachePoint,
    timing::Window,
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

fn temp(tag: &str) -> PathBuf {
    Path::new("target").join(format!(
        "hyperreact-acl-{tag}-{}-{}.sqlite",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}
fn cleanup(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
/// Row counts read through a second connection, independent of the archive.
fn counts(path: &Path) -> [i64; 4] {
    let raw = rusqlite::Connection::open(path).unwrap();
    ["checkpoints", "segments", "payloads", "edit_index"].map(|t| {
        raw.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    })
}
fn who(id: &str, ring: Ring, clearance: u8) -> Principal {
    Principal::new(id, ring, clearance).unwrap()
}
/// An `items.body` column carries the JSON text of one item.
fn item(v: &Value) -> Value {
    serde_json::from_str(v.as_str().unwrap()).unwrap()
}
fn root() -> Arc<CachePoint> {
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
/// One committed round of an LLM Trigger in the given ring.
fn branch(
    k: &mut Kernel,
    slot: usize,
    ring: Ring,
    base: &Arc<CachePoint>,
    delta: Vec<Value>,
) -> Arc<CachePoint> {
    let h = k
        .register_in_ring(
            ring,
            slot,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                expires_us: 1_000_000,
                max_fires: 16.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    assert!(k.bind_prompt(h, base.clone(), vec![]));
    let t = k.trigger(h, Event::External, 0, || true).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.close_stream(s, 1).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let p = k.commit_branch(&mut t, delta).unwrap();
    k.finish(t, Decision::Renew);
    p
}

/// Two branches: `base` with a Ring 1 and a Ring 2 node, and `other_base`
/// with a Ring 0 node. The Ring 1 node is private (clearance 1).
struct World {
    db: Archive,
    path: PathBuf,
    base: i64,
    sup: i64,
    fast: i64,
    other_base: i64,
    other: i64,
}
fn world(tag: &str) -> World {
    let path = temp(tag);
    let mut k = Kernel::new(4);
    let base_point = root();
    let other_point = CachePoint::committed(
        vec![json!({"role":"developer","content":"audit"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    let sup_point = branch(
        &mut k,
        0,
        Ring::Supervisor,
        &base_point,
        vec![json!({"role":"assistant","content":"plan"})],
    );
    let fast_point = branch(
        &mut k,
        1,
        Ring::Reactor,
        &base_point,
        vec![json!({"role":"assistant","content":"act"})],
    );
    let other_point2 = branch(
        &mut k,
        2,
        Ring::System,
        &other_point,
        vec![json!({"role":"assistant","content":"ledger"})],
    );
    let mut db = Archive::open(&path).unwrap();
    let base = db.save(&base_point).unwrap();
    let other_base = db.save(&other_point).unwrap();
    let sup = db.save(&sup_point).unwrap();
    let fast = db.save(&fast_point).unwrap();
    let other = db.save(&other_point2).unwrap();
    db.label(sup, Some("T1"), Some(1)).unwrap();
    db.label(fast, Some("T2"), Some(0)).unwrap();
    World {
        db,
        path,
        base,
        sup,
        fast,
        other_base,
        other,
    }
}

#[test]
fn denied_edits_leave_the_archive_untouched() {
    let World {
        mut db,
        path,
        base,
        sup,
        other_base,
        other,
        ..
    } = world("denied");
    let host = Principal::host();
    let alice = who("T1", Ring::Supervisor, 2);
    let bob = who("T2", Ring::Reactor, 2);
    let carol = who("T3", Ring::Reactor, 2);
    let dave = who("T4", Ring::Reactor, 2);
    let erin = who("T5", Ring::Reactor, 2);
    let frank = who("T6", Ring::Reactor, 2);
    // alice: reads the whole source branch and may edit the node
    db.grant(&host, "T1", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    // bob: reads the branch, cannot edit
    db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    // carol: edit without any read
    db.grant(&host, "T3", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    // dave: edit and read of the node itself, but not of its branch
    db.grant(&host, "T4", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(&host, "T4", Verb::Read, Scope::Node, sup, None)
        .unwrap();
    // erin: edit and write into the other branch, but no read of the source
    db.grant(&host, "T5", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(&host, "T5", Verb::Write, Scope::Branch, other_base, None)
        .unwrap();
    // frank: edit with a field-restricted read of the branch
    db.grant(&host, "T6", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(
        &host,
        "T6",
        Verb::Read,
        Scope::Branch,
        base,
        Some(&["role"]),
    )
    .unwrap();

    let before = (db.digest().unwrap(), counts(&path));
    assert_eq!(before.1, [5, 9, 11, 0]);
    let drop_system = [Delete(1)];
    let break_pair = [Keep(2), Delete(1)];
    let summarize = [Keep(1), Delete(1), Edit(4, "summary".into())];
    let field = [Keep(1), Edit(1, "X".into())];
    macro_rules! rejected {
        ($kind:ident, $name:literal, $call:expr) => {{
            let outcome = $call;
            assert!(
                matches!(outcome, Err(Error::$kind)),
                "{}: {outcome:?}",
                $name
            );
            // no new node, no index row, every stored byte unchanged
            assert_eq!((db.digest().unwrap(), counts(&path)), before, "{}", $name);
        }};
    }
    rejected!(
        Denied,
        "no edit right",
        db.edit_as(&bob, sup, None, &summarize)
    );
    rejected!(
        Denied,
        "no edit right, field",
        db.edit_field_as(&bob, sup, None, 1, Some(0), &field)
    );
    rejected!(
        Denied,
        "no source read right",
        db.edit_as(&carol, sup, None, &summarize)
    );
    rejected!(
        Denied,
        "node read but not branch",
        db.edit_as(&dave, sup, None, &summarize)
    );
    rejected!(
        Denied,
        "cross-branch without target write",
        db.edit_as(&alice, sup, Some(other), &summarize)
    );
    rejected!(
        Denied,
        "cross-branch without source read",
        db.edit_as(&erin, sup, Some(other), &summarize)
    );
    rejected!(
        Denied,
        "field-restricted source",
        db.edit_as(&frank, sup, None, &summarize)
    );
    rejected!(
        Denied,
        "cross-branch without target write, field",
        db.edit_field_as(&alice, sup, Some(other), 1, Some(0), &field)
    );
    // authorized callers still cannot touch system instructions or tool pairs
    rejected!(
        Protected,
        "system instruction",
        db.edit_as(&alice, sup, None, &drop_system)
    );
    rejected!(
        Protected,
        "system instruction, field",
        db.edit_field_as(&alice, sup, None, 0, None, &field)
    );
    rejected!(
        Unpaired,
        "tool pairing",
        db.edit_as(&alice, sup, None, &break_pair)
    );
    assert_eq!(db.load(sup).unwrap().items().count(), 6);

    // the same caller and operator sequence succeed once every right is present
    let v = db.edit_as(&alice, sup, None, &summarize).unwrap();
    assert_eq!(counts(&path), [6, 11, 12, 1]);
    assert_eq!(
        db.load(v).unwrap().items().cloned().collect::<Vec<_>>(),
        vec![
            json!({"role":"system","content":"stable"}),
            json!({"role":"user","content":"summary"})
        ]
    );
    drop(db);
    cleanup(&path);
}

#[test]
fn cross_branch_edit_needs_source_read_and_target_write() {
    let World {
        mut db,
        path,
        base,
        sup,
        other_base,
        other,
        ..
    } = world("cross");
    let host = Principal::host();
    let alice = who("T1", Ring::Supervisor, 2);
    let auditor = who("T0", Ring::System, 2);
    let reader = who("T2", Ring::Reactor, 2);
    db.grant(&host, "T1", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    db.grant(&host, "T0", Verb::Read, Scope::Branch, other_base, None)
        .unwrap();
    db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    let ops = [Keep(1), Delete(1), Edit(4, "summary".into())];
    let before = (db.digest().unwrap(), counts(&path));
    // source read without target write
    assert!(matches!(
        db.edit_as(&alice, sup, Some(other), &ops),
        Err(Error::Denied)
    ));
    assert_eq!((db.digest().unwrap(), counts(&path)), before);

    // a write grant on any node of the target branch covers that branch
    let write = db
        .grant(&host, "T1", Verb::Write, Scope::Node, other, None)
        .unwrap();
    let v = db.edit_as(&alice, sup, Some(other), &ops).unwrap();
    assert_eq!(counts(&path)[0], 6);
    assert_eq!(
        db.select(
            &[v, sup, other_base],
            "SELECT edited_from,edited_into,trigger_id,ring,creator,clearance FROM checkpoints WHERE id = ?1",
            &[&v.to_string()]
        )
        .unwrap(),
        vec![vec![
            json!(sup),
            json!(other_base),
            json!("T1"),
            json!(1),
            json!("T1"),
            json!(1)
        ]]
    );
    assert_eq!(
        db.load(v).unwrap().items().cloned().collect::<Vec<_>>(),
        vec![
            json!({"role":"system","content":"stable"}),
            json!({"role":"user","content":"summary"})
        ]
    );
    // the result belongs to the target branch: its readers see it, the
    // readers of the source branch do not
    let sql = format!("SELECT cp FROM items WHERE cp = {v}");
    assert_eq!(db.select_as(&auditor, &sql, &[]).unwrap().len(), 2);
    assert_eq!(db.select_as(&reader, &sql, &[]).unwrap().len(), 0);
    assert!(db.authorized(&alice, Verb::Read).unwrap().contains(&v));
    // the index keeps source, target and the write grant that allowed it
    assert_eq!(
        db.select(
            &[v, sup, other_base],
            "SELECT source,target,actor,write_grant FROM edit_index",
            &[]
        )
        .unwrap(),
        vec![vec![
            json!(sup),
            json!(other_base),
            json!("T1"),
            json!(write)
        ]]
    );

    // target write without source read
    let stranger = who("T7", Ring::Reactor, 2);
    db.grant(&host, "T7", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(&host, "T7", Verb::Write, Scope::Branch, other_base, None)
        .unwrap();
    let after = (db.digest().unwrap(), counts(&path));
    assert!(matches!(
        db.edit_as(&stranger, sup, Some(other), &ops),
        Err(Error::Denied)
    ));
    assert_eq!((db.digest().unwrap(), counts(&path)), after);

    // losing the write right closes the target branch again
    assert!(db.revoke_grant(&host, write).unwrap());
    assert!(matches!(
        db.edit_as(&alice, sup, Some(other), &ops),
        Err(Error::Denied)
    ));
    // an in-branch edit needs no write grant and stays in the source branch
    let w = db.edit_as(&alice, sup, None, &ops).unwrap();
    assert_eq!(
        db.select(
            &[w, base],
            "SELECT edited_into FROM checkpoints WHERE id = ?1",
            &[&w.to_string()]
        )
        .unwrap(),
        vec![vec![json!(base)]]
    );
    drop(db);
    cleanup(&path);
}

#[test]
fn field_visibility_filters_rows_instead_of_failing() {
    let World {
        mut db,
        path,
        base,
        sup,
        fast,
        other,
        ..
    } = world("fields");
    let host = Principal::host();
    let full = who("full", Ring::Reactor, 2);
    let limited = who("limited", Ring::Reactor, 2);
    let nobody = who("nobody", Ring::Reactor, 2);
    db.grant(&host, "full", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    db.grant(
        &host,
        "limited",
        Verb::Read,
        Scope::Branch,
        base,
        Some(&["role"]),
    )
    .unwrap();
    let sql = "SELECT cp,pos,body FROM items ORDER BY cp,pos";
    // one statement, three authorizations, three row counts, no error
    let all = db.select_as(&full, sql, &[]).unwrap();
    let some = db.select_as(&limited, sql, &[]).unwrap();
    let none = db.select_as(&nobody, sql, &[]).unwrap();
    assert_eq!(all.len(), 7);
    assert_eq!(some.len(), 5);
    assert!(none.is_empty());
    // the two tool items have no visible key left and are dropped
    assert!(
        some.iter()
            .all(|r| item(&r[2]).get("role").is_some() && item(&r[2]).get("content").is_none())
    );
    assert_eq!(
        db.select_as(
            &limited,
            "SELECT json_extract(body,'$.content') FROM items WHERE json_extract(body,'$.role')='user'",
            &[]
        )
        .unwrap(),
        vec![vec![Value::Null]]
    );
    assert_eq!(
        db.select_as(
            &limited,
            "SELECT count(*) FROM items WHERE body GLOB ?1",
            &["*stable*"]
        )
        .unwrap(),
        vec![vec![json!(0)]]
    );
    // a second, unrestricted grant on one node widens only that node
    db.grant(&host, "limited", Verb::Read, Scope::Node, other, None)
        .unwrap();
    let widened = db
        .select_as(
            &limited,
            &format!("SELECT body FROM items WHERE cp = {other}"),
            &[],
        )
        .unwrap();
    assert_eq!(widened.len(), 1);
    assert_eq!(
        item(&widened[0][0]),
        json!({"role":"assistant","content":"ledger"})
    );
    // the host scope is unaffected by any grant
    assert_eq!(db.select(&[base, sup, fast], sql, &[]).unwrap(), all);
    // the restricted surface does not widen the SQL surface
    for denied in [
        "SELECT * FROM payloads",
        "DELETE FROM items",
        "ATTACH ':memory:' AS x",
    ] {
        assert!(db.select_as(&full, denied, &[]).is_err(), "{denied}");
    }
    drop(db);
    cleanup(&path);
}

#[test]
fn ring_level_is_not_data_authorization() {
    let World {
        mut db,
        path,
        base,
        sup,
        ..
    } = world("ring");
    let host = Principal::host();
    let ring0 = who("ring0", Ring::System, 255);
    let ring2 = who("ring2", Ring::Reactor, 1);
    let low = who("low", Ring::Reactor, 0);
    let sql = format!("SELECT body FROM items WHERE cp = {sup}");
    assert_eq!(db.select(&[sup], &sql, &[]).unwrap().len(), 1);
    // Ring 0 with the highest clearance and no grant reads nothing
    assert_eq!(db.select_as(&ring0, &sql, &[]).unwrap().len(), 0);
    assert!(db.authorized(&ring0, Verb::Read).unwrap().is_empty());
    assert!(db.authorized(&ring0, Verb::Edit).unwrap().is_empty());
    assert!(matches!(
        db.edit_as(&ring0, sup, None, &[Keep(1)]),
        Err(Error::Denied)
    ));
    // an explicit grant is what opens the node, whatever the ring
    db.grant(&host, "ring2", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    assert_eq!(db.select_as(&ring2, &sql, &[]).unwrap().len(), 1);
    assert_eq!(db.select_as(&ring2, &sql, &[]).unwrap().len(), 1);
    // clearance is a separate gate on the same grant
    db.grant(&host, "low", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    assert_eq!(db.select_as(&low, &sql, &[]).unwrap().len(), 0);
    assert_eq!(
        db.select_as(&low, "SELECT count(*) FROM items", &[])
            .unwrap(),
        vec![vec![json!(6)]]
    );
    // a grant to Ring 0 is still subject to clearance
    db.grant(&host, "ring0", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    assert_eq!(db.select_as(&ring0, &sql, &[]).unwrap().len(), 1);
    drop(db);
    cleanup(&path);
}

#[test]
fn edit_index_is_queryable_by_node_actor_and_time() {
    let World {
        mut db,
        path,
        base,
        sup,
        fast,
        other_base,
        other,
    } = world("index");
    let host = Principal::host();
    let alice = who("T1", Ring::Supervisor, 2);
    let bob = who("T2", Ring::Reactor, 2);
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let tick = clock.clone();
    db.set_clock(Arc::new(move || tick.load(Ordering::SeqCst)));
    db.grant(&host, "T1", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    db.grant(&host, "T1", Verb::Write, Scope::Branch, other_base, None)
        .unwrap();
    db.grant(&host, "T2", Verb::Edit, Scope::Node, fast, None)
        .unwrap();
    db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    let first = db
        .edit_as(
            &alice,
            sup,
            None,
            &[Keep(1), Delete(1), Edit(4, "one".into())],
        )
        .unwrap();
    clock.store(2_000_000, Ordering::SeqCst);
    let second = db
        .edit_field_as(
            &bob,
            fast,
            None,
            1,
            Some(0),
            &[Keep(1), Edit(1, "X".into())],
        )
        .unwrap();
    clock.store(3_000_000, Ordering::SeqCst);
    let third = db
        .edit_as(
            &alice,
            sup,
            Some(other),
            &[Keep(1), Delete(1), Edit(4, "three".into())],
        )
        .unwrap();
    // a denied edit leaves no index row
    assert!(matches!(
        db.edit_as(&bob, sup, None, &[Keep(1)]),
        Err(Error::Denied)
    ));
    assert_eq!(counts(&path)[3], 3);
    let scope = [base, sup, fast, other_base, other, first, second, third];

    let second_id = second.to_string();
    assert_eq!(
        db.select(
            &scope,
            "SELECT node,source,target,kind,pos,part,actor,at FROM edit_index WHERE node=?1",
            &[&second_id]
        )
        .unwrap(),
        vec![vec![
            json!(second),
            json!(fast),
            json!(base),
            json!("field"),
            json!(1),
            json!(0),
            json!("T2"),
            json!(2_000_000)
        ]]
    );
    assert_eq!(
        db.select(
            &scope,
            "SELECT node FROM edit_index WHERE actor=?1 ORDER BY id",
            &["T1"]
        )
        .unwrap(),
        vec![vec![json!(first)], vec![json!(third)]]
    );
    assert_eq!(
        db.select(
            &scope,
            "SELECT node FROM edit_index WHERE at>=?1 AND at<=?2 ORDER BY id",
            &["1500000", "2500000"]
        )
        .unwrap(),
        vec![vec![json!(second)]]
    );
    assert_eq!(
        db.select(
            &scope,
            "SELECT count(*) FROM edit_index WHERE at<?1",
            &["900000"]
        )
        .unwrap(),
        vec![vec![json!(0)]]
    );
    // operator sequence and authorization source of one record
    let third_id = third.to_string();
    let record = db
        .select(
            &scope,
            "SELECT json_extract(ops,'$[0].Keep'),json_extract(ops,'$[2].Edit[1]'),authority FROM edit_index WHERE node=?1",
            &[&third_id],
        )
        .unwrap();
    assert_eq!(record[0][0], json!(1));
    assert_eq!(record[0][1], json!("three"));
    let authority = record[0][2].as_str().unwrap();
    assert!(
        authority.contains(";read=") && authority.contains(";write="),
        "{authority}"
    );
    // a caller sees the records of what it may read
    assert_eq!(
        db.select_as(&alice, "SELECT count(*) FROM edit_index", &[])
            .unwrap(),
        vec![vec![json!(3)]]
    );
    // the host path records the host as the authorization source
    let fourth = db.edit(sup, &[Keep(1)]).unwrap();
    assert_eq!(
        db.select(
            &[sup, fourth],
            "SELECT actor,authority FROM edit_index WHERE node=?1",
            &[&fourth.to_string()]
        )
        .unwrap(),
        vec![vec![json!("host"), json!("host")]]
    );
    drop(db);
    cleanup(&path);
}

#[test]
fn authorization_scope_is_queryable_and_revocation_cascades() {
    let World {
        mut db,
        path,
        base,
        sup,
        fast,
        ..
    } = world("grants");
    let host = Principal::host();
    let alice = who("T1", Ring::Supervisor, 2);
    let bob = who("T2", Ring::Reactor, 2);
    // only the host issues and revokes grants
    assert!(matches!(
        db.grant(&alice, "T2", Verb::Read, Scope::Branch, base, None),
        Err(Error::Protected)
    ));
    assert!(matches!(
        db.grant(
            &host,
            "T2",
            Verb::Edit,
            Scope::Branch,
            base,
            Some(&["role"])
        ),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        db.grant(&host, "T2", Verb::Read, Scope::Branch, 999, None),
        Err(Error::Invalid)
    ));
    let edit = db
        .grant(&host, "T1", Verb::Edit, Scope::Node, sup, None)
        .unwrap();
    let read = db
        .grant(&host, "T1", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    assert_eq!(
        db.grant(&host, "T1", Verb::Edit, Scope::Node, sup, None)
            .unwrap(),
        edit
    );
    db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None)
        .unwrap();
    assert_eq!(
        db.authorized(&alice, Verb::Read).unwrap(),
        vec![base, sup, fast]
    );
    assert_eq!(db.authorized(&alice, Verb::Edit).unwrap(), vec![sup]);
    assert_eq!(
        db.authorized(&alice, Verb::Write).unwrap(),
        Vec::<i64>::new()
    );
    assert!(db.authorized(&bob, Verb::Edit).unwrap().is_empty());
    // a caller only sees its own authorization scope
    assert_eq!(
        db.select_as(
            &alice,
            "SELECT verb,scope,node FROM grants ORDER BY id",
            &[]
        )
        .unwrap(),
        vec![
            vec![json!("edit"), json!("node"), json!(sup)],
            vec![json!("read"), json!("branch"), json!(base)]
        ]
    );
    assert_eq!(
        db.select_as(&bob, "SELECT count(*) FROM grants", &[])
            .unwrap(),
        vec![vec![json!(1)]]
    );
    // the host-scoped surface never discloses who holds rights
    assert_eq!(
        db.select(&[base, sup, fast], "SELECT count(*) FROM grants", &[])
            .unwrap(),
        vec![vec![json!(0)]]
    );

    // the creator's rights on its result derive from the edit grant
    let v = db.edit_as(&alice, sup, None, &[Keep(1)]).unwrap();
    let derived: Vec<_> = db
        .grants_of("T1")
        .unwrap()
        .into_iter()
        .filter(|g| g.node == v)
        .map(|g| (g.verb, g.scope, g.derived_from))
        .collect();
    assert_eq!(
        derived,
        vec![
            (Verb::Read, Scope::Node, Some(edit)),
            (Verb::Edit, Scope::Node, Some(edit))
        ]
    );
    assert!(db.revoke_grant(&alice, read).is_err());
    // revoking the source read right closes the node for editing
    assert!(db.revoke_grant(&host, read).unwrap());
    assert!(matches!(
        db.edit_as(&alice, sup, None, &[Keep(1)]),
        Err(Error::Denied)
    ));
    // revoking the edit right also removes the creator's derived rights
    assert!(db.revoke_grant(&host, edit).unwrap());
    assert!(db.grants_of("T1").unwrap().is_empty());
    assert!(matches!(
        db.edit_as(&alice, v, None, &[Keep(1)]),
        Err(Error::Denied)
    ));
    // revocation removes rights, never published content
    assert_eq!(db.load(v).unwrap().items().count(), 6);
    drop(db);
    cleanup(&path);
}

#[test]
fn asynchronous_write_is_visible_immediately_and_after_reopen() {
    let path = temp("ryow");
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let base = root();
    assert!(k.bind_prompt(h, base.clone(), vec![]));
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.close_stream(s, 1).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let p = k
        .commit_branch(&mut t, vec![json!({"role":"assistant","content":"answer"})])
        .unwrap();
    k.finish(t, Decision::Renew);
    let expected: Vec<_> = p.items().cloned().collect();

    let writer = Writer::start(Archive::open(&path).unwrap(), 4);
    writer.enqueue(p.clone()).unwrap();
    writer.enqueue(p.clone()).unwrap();
    let version = writer.wait_visible().unwrap();
    assert!(version >= 2);
    assert_eq!(writer.visible(), version);
    // committed: another connection already sees the nodes before the writer stops
    assert_eq!(counts(&path)[0], 2);
    {
        let db = Archive::open(&path).unwrap();
        assert_eq!(
            db.load(version)
                .unwrap()
                .items()
                .cloned()
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            db.select(&[version], "SELECT body FROM items", &[])
                .unwrap(),
            vec![vec![json!(
                json!({"role":"assistant","content":"answer"}).to_string()
            )]]
        );
    }
    assert_eq!(writer.finish().unwrap(), 2);
    // durable: the same content after a normal close and reopen
    let db = Archive::open(&path).unwrap();
    assert_eq!(
        db.load(version)
            .unwrap()
            .items()
            .cloned()
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        db.load(version).unwrap().parent().unwrap().items().count(),
        5
    );
    assert_eq!(counts(&path)[0], 2);
    drop(db);
    cleanup(&path);
}

#[test]
fn legacy_archive_opens_and_gains_labels() {
    let path = temp("legacy");
    {
        let raw = rusqlite::Connection::open(&path).unwrap();
        raw.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE archive(key BLOB NOT NULL);
             INSERT INTO archive SELECT randomblob(16);
             CREATE TABLE payloads(id INTEGER PRIMARY KEY,bucket INTEGER NOT NULL,body TEXT NOT NULL);
             CREATE TABLE checkpoints(
              id INTEGER PRIMARY KEY,parent INTEGER REFERENCES checkpoints,edited_from INTEGER REFERENCES checkpoints,
              catalog INTEGER NOT NULL REFERENCES payloads,run TEXT,trigger_id TEXT,turn_no INTEGER,ring INTEGER,
              created INTEGER NOT NULL DEFAULT(unixepoch()),CHECK(parent IS NULL OR edited_from IS NULL));
             CREATE TABLE segments(cp INTEGER REFERENCES checkpoints,pos INTEGER,payload INTEGER NOT NULL REFERENCES payloads,
              PRIMARY KEY(cp,pos)) WITHOUT ROWID;
             CREATE VIEW items AS SELECT cp,pos,body FROM segments JOIN payloads ON payloads.id=segments.payload;
             INSERT INTO payloads(id,bucket,body) VALUES(1,0,'[\"functions\",[]]'),(2,0,'{\"role\":\"user\",\"content\":\"legacy\"}');
             INSERT INTO checkpoints(id,catalog,run,trigger_id,turn_no,ring) VALUES(1,1,'old','T9',7,1);
             INSERT INTO segments VALUES(1,0,2);",
        )
        .unwrap();
    }
    let mut db = Archive::open(&path).unwrap();
    assert_eq!(
        db.select(
            &[1],
            "SELECT trigger_id,ring,creator,clearance,edited_into FROM checkpoints",
            &[]
        )
        .unwrap(),
        vec![vec![
            json!("T9"),
            json!(1),
            Value::Null,
            json!(0),
            Value::Null
        ]]
    );
    db.label(1, Some("T9"), Some(3)).unwrap();
    let host = Principal::host();
    let owner = who("T9", Ring::Supervisor, 3);
    db.grant(&host, "T9", Verb::Edit, Scope::Node, 1, None)
        .unwrap();
    db.grant(&host, "T9", Verb::Read, Scope::Branch, 1, None)
        .unwrap();
    let v = db
        .edit_as(&owner, 1, None, &[Edit(1, "fresh".into())])
        .unwrap();
    assert_eq!(
        db.load(v).unwrap().items().cloned().collect::<Vec<_>>(),
        vec![json!({"role":"user","content":"fresh"})]
    );
    assert_eq!(
        db.select(
            &[1, v],
            "SELECT node,source,target,actor,authority FROM edit_index",
            &[]
        )
        .unwrap(),
        vec![vec![
            json!(v),
            json!(1),
            json!(1),
            json!("T9"),
            json!("edit=1@host;read=2@host")
        ]]
    );
    drop(db);
    cleanup(&path);
}

/// R2/R3: the public history::Archive::revoke_grant now uses the durable
/// intent path, and a revoke that fails (forced DELETE error) records intents
/// for the root AND its derived_from read/edit child grants. The derived Read
/// row is still physically present after the failed DELETE, but it no longer
/// authorizes the child node on the same connection, on a raw reopened
/// Archive's cover/SQL, or through a restarted ArchiveHost connection. Retrying
/// after the obstruction is removed deletes the whole closure and clears both
/// intent stores.
#[test]
fn public_revoke_grant_is_durable_and_blocks_derived_read_children_until_reclaim() {
    let path = temp("durable-derived-revoke");
    cleanup(&path);
    let journal = format!("{}.revocations", path.display());
    let _ = std::fs::remove_file(&journal);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let alice = who("T2", Ring::Reactor, 0);
    let base = db.save(&root()).unwrap();
    // Node-scoped Read on base + Edit on base: the edit publishes derived
    // Read/Edit node grants on the child (only those cover the child).
    let read = db.grant(&host, "T2", Verb::Read, Scope::Node, base, None).unwrap();
    let edit = db.grant(&host, "T2", Verb::Edit, Scope::Node, base, None).unwrap();
    let child = db.edit_as(&alice, base, None, &[Keep(1)]).unwrap();
    let derived: Vec<_> = db
        .grants_of("T2")
        .unwrap()
        .into_iter()
        .filter(|g| g.derived_from == Some(edit))
        .map(|g| (g.id, g.verb, g.scope, g.node))
        .collect();
    assert_eq!(derived.len(), 2, "the editor receives two derived grants: {derived:?}");
    assert_eq!(derived[0], (derived[0].0, Verb::Read, Scope::Node, child));
    assert_eq!(derived[1], (derived[1].0, Verb::Edit, Scope::Node, child));
    assert!(derived[0].0 != derived[1].0);
    let derived_ids: Vec<i64> = derived.iter().map(|(id, _, _, _)| *id).collect();
    assert!(db.may_read(&alice, child).unwrap(), "derived child Read authorizes the child before the revoke");
    assert!(db.authorized(&alice, Verb::Read).unwrap().contains(&child));

    let admin = rusqlite::Connection::open(&path).unwrap();
    admin
        .execute_batch("CREATE TRIGGER reject_t2_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced derived revoke'); END;")
        .unwrap();
    let result = db.revoke_grant(&host, edit);
    assert!(result.is_err(), "public revoke_grant must report the failed DELETE instead of success: {result:?}");
    // Main-table intents cover the full closure: root + 2 derived rows.
    let closure_intents: i64 = admin
        .query_row(
            "SELECT count(*) FROM grant_revocations WHERE grant_id IN (?1,?2,?3)",
            rusqlite::params![edit, derived_ids[0], derived_ids[1]],
            |row| row.get(0),
        )
        .unwrap();
    let root_intents: i64 = admin
        .query_row("SELECT count(*) FROM grant_revocations WHERE grant_id=?1 AND root=1", [edit], |row| row.get(0))
        .unwrap();
    let child_intents: i64 = admin
        .query_row("SELECT count(*) FROM grant_revocations WHERE root=0", [], |row| row.get(0))
        .unwrap();
    assert_eq!((closure_intents, root_intents, child_intents), (3, 1, 2), "root + derived rows have durable main intents");
    let journal_text = std::fs::read_to_string(&journal).expect("sidecar journal exists");
    let journal_value: Value = serde_json::from_str(&journal_text).unwrap();
    let entries = journal_value["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "sidecar journal covers the whole closure: {entries:?}");
    assert!(entries.iter().any(|entry| entry["grant_id"] == json!(edit) && entry["root"] == json!(true)));
    assert!(entries.iter().filter(|entry| entry["root"] == json!(false)).count() == 2);
    let still_present: i64 = admin
        .query_row(
            "SELECT count(*) FROM grants WHERE id IN (?1,?2)",
            rusqlite::params![derived_ids[0], derived_ids[1]],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(still_present, 2, "the forced DELETE failure leaves the derived grant rows physically present");
    // The derived Read row must contribute nothing after the failed revoke.
    assert!(!db.may_read(&alice, child).unwrap(), "the pending derived Read closure id is blocked on the same connection");
    let authorized = db.authorized(&alice, Verb::Read).unwrap();
    assert!(!authorized.contains(&child), "the derived child Read no longer authorizes child: {authorized:?}");
    assert!(authorized.contains(&base), "the independent root Read on base stays live: {authorized:?}");
    let rows = db
        .select_as(&alice, "SELECT json_extract(body,'$.content') AS value FROM items WHERE cp = ?1", &[&child.to_string()])
        .unwrap();
    assert!(rows.is_empty(), "select_as cannot read the child through the blocked derived grant: {rows:?}");
    let child_items = db.load(child).unwrap().items().count();
    assert!(child_items >= 5, "the child node still holds its published items");
    drop(db);

    // A restarted ArchiveHost connection loads the sidecar closure and marks
    // the derived child ids pending (find_at/may_read fail closed too).
    let opened = ArchiveHost::open(&path).expect("fresh ArchiveHost loads sidecar closure intents");
    let peer = opened.open_connection().expect("shared peer connection");
    assert!(!peer.may_read(&alice, child).unwrap(), "the host peer blocks the derived child Read via the loaded sidecar intent");
    assert!(!peer.authorized(&alice, Verb::Read).unwrap().contains(&child));
    assert!(peer.may_read(&alice, base).unwrap(), "the unrelated root Read on base is still allowed");
    drop(peer);
    drop(opened);

    // A raw reopened Archive's cover/SQL also excludes the derived rows via
    // the durable sidecar/table intents.
    let mut reopened = Archive::open(&path).unwrap();
    assert!(!reopened.authorized(&alice, Verb::Read).unwrap().contains(&child), "raw cover refuses the derived row before reclaim");
    admin.execute_batch("DROP TRIGGER reject_t2_delete;").unwrap();
    assert!(reopened.revoke_grant(&host, edit).unwrap(), "retry reclaims the root and both derived rows");
    let left: Vec<_> = reopened.grants_of("T2").unwrap().into_iter().map(|g| g.id).collect();
    assert_eq!(left, vec![read], "only the unrelated root Read on base remains; root and derived grants are deleted");
    let main_left: i64 = admin.query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0)).unwrap();
    assert_eq!(main_left, 0, "successful reclaim clears the main intent table");
    let journal_value: Value = serde_json::from_str(&std::fs::read_to_string(&journal).unwrap()).unwrap();
    assert!(journal_value["entries"].as_array().unwrap().is_empty(), "successful reclaim clears the sidecar journal entries");
    assert!(!reopened.authorized(&alice, Verb::Read).unwrap().contains(&child), "the child stays unreadable after its derived grants are physically deleted");
    assert_eq!(reopened.load(child).unwrap().items().count(), child_items, "revocation removes rights, never published content");
    drop(admin);
    drop(reopened);
    let _ = std::fs::remove_file(&journal);
    cleanup(&path);
}

/// A real filesystem failure of the sidecar journal (simulated by putting a
/// directory where the journal file must go) never reports revocation
/// success: combined with a failing main DELETE, the call returns Err and the
/// id stays blocked in memory (the main transaction also committed its intent
/// table row). A host restart with the journal unusable fails closed instead
/// of starting open. Once both obstructions are removed, retry reclaims the
/// row and clears both intent stores.
#[test]
fn revocation_journal_write_failure_never_reports_success_and_stays_fail_closed() {
    let path = temp("durable-journal-write-failure");
    cleanup(&path);
    let journal = PathBuf::from(format!("{}.revocations", path.display()));
    let _ = std::fs::remove_dir_all(&journal);
    let _ = std::fs::remove_file(&journal);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let alice = who("T2", Ring::Reactor, 0);
    let base = db.save(&root()).unwrap();
    let grant = db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None).unwrap();
    assert!(db.may_read(&alice, base).unwrap());
    let admin = rusqlite::Connection::open(&path).unwrap();
    admin
        .execute_batch("CREATE TRIGGER reject_t2_delete BEFORE DELETE ON grants WHEN OLD.holder = 'T2' BEGIN SELECT RAISE(ABORT,'forced ACL failure'); END;")
        .unwrap();
    // Put a directory at the journal path: both reading and atomic rename to
    // that path fail at the filesystem layer.
    std::fs::create_dir(&journal).unwrap();
    let result = db.revoke_grant(&host, grant);
    assert!(result.is_err(), "a sidecar write failure plus a failed main DELETE must not report success: {result:?}");
    assert!(!db.may_read(&alice, base).unwrap(), "the failed revoke stays blocked in memory when the journal write failed");
    let main_intents: i64 = admin
        .query_row("SELECT count(*) FROM grant_revocations WHERE grant_id=?1", [grant], |row| row.get(0))
        .unwrap();
    assert_eq!(main_intents, 1, "the started main transaction kept its own intent table row even though the sidecar write failed");
    let old_rows: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE id=?1", [grant], |row| row.get(0))
        .unwrap();
    assert_eq!(old_rows, 1, "the old grant row is still present: the failed revoke did not delete it");
    let refused = ArchiveHost::open(&path);
    assert!(refused.is_err(), "a host must refuse to start while the revocation journal is unusable/corrupt (fail closed)");
    // Remove both obstructions: retry truly deletes and clears the intents.
    std::fs::remove_dir(&journal).unwrap();
    admin.execute_batch("DROP TRIGGER reject_t2_delete;").unwrap();
    assert!(db.revoke_grant(&host, grant).unwrap(), "retry with a writable journal and no trigger reclaims the row");
    let left_intents: i64 = admin
        .query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left_intents, 0, "successful reclaim clears the main intent table");
    let journal_value: Value = serde_json::from_str(&std::fs::read_to_string(&journal).unwrap()).unwrap();
    assert!(journal_value["entries"].as_array().unwrap().is_empty(), "successful reclaim writes an empty sidecar snapshot");
    assert!(!db.authorized(&alice, Verb::Read).unwrap().contains(&base), "the reclaimed grant stays closed after retry");
    drop(admin);
    drop(db);
    let _ = std::fs::remove_file(&journal);
    cleanup(&path);
}

/// P3 (r2 hardening): the read side enforces the same 4MiB raw byte cap that
/// the write side enforces. A local-key journal padded with whitespace to
/// 4MiB + 1 byte (valid JSON, entries=[]) must fail ArchiveHost startup, and
/// a raw Archive's cover/SQL surface must fail closed (authorized/select_as
/// Err). The size cap is checked on metadata before reading/parsing/key
/// comparison: an oversized foreign-key file is therefore refused too, while
/// a within-cap foreign-key journal is ignored and must not block a local
/// live grant. A corrupt local-key journal fails closed.
#[test]
fn oversized_journal_is_rejected_before_read_and_foreign_key_design_is_enforced() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("journal-oversized-read-cap");
    cleanup(&path);
    let journal = PathBuf::from(format!("{}.revocations", path.display()));
    let _ = std::fs::remove_dir_all(&journal);
    let _ = std::fs::remove_file(&journal);
    let mut db = Archive::open(&path).unwrap();
    let key_hex: String = db.key().iter().map(|b| format!("{:02x}", b)).collect();
    let host = Principal::host();
    let alice = who("T2", Ring::Reactor, 0);
    let base = db.save(&root()).unwrap();
    db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None).unwrap();
    drop(db);
    let limit = 4 * 1024 * 1024usize;
    let make_journal = |archive_key: &str, target_len: Option<usize>| -> Vec<u8> {
        let mut text = serde_json::to_vec(&json!({"version": 1, "archive_key": archive_key, "entries": []})).unwrap();
        if let Some(len) = target_len {
            assert!(text.len() <= len);
            text.resize(len, b' ');
        }
        text
    };

    // 1. Correct local key, entries=[], valid JSON padded to 4MiB + 1: the
    //    metadata/raw-byte cap rejects it before parsing or trusting entries.
    let oversized = make_journal(&key_hex, Some(limit + 1));
    std::fs::write(&journal, &oversized).unwrap();
    assert_eq!(std::fs::metadata(&journal).unwrap().len() as usize, limit + 1);
    assert!(ArchiveHost::open(&path).is_err(), "oversized local-key journal must fail host startup");
    let raw = Archive::open(&path).unwrap();
    assert!(raw.authorized(&alice, Verb::Read).is_err(), "raw authorized must fail closed on an oversized journal");
    assert!(
        raw.select_as(&alice, "SELECT json_extract(body,'$.content') AS value FROM items", &[]).is_err(),
        "raw select_as must fail closed on an oversized journal"
    );
    drop(raw);

    // 2. Foreign key + oversized: the 4MiB cap is checked before the archive
    //    key is even read/compared, so this is refused (documented design).
    let foreign_key = "ab".repeat(16);
    std::fs::write(&journal, make_journal(&foreign_key, Some(limit + 1))).unwrap();
    assert!(ArchiveHost::open(&path).is_err(), "an oversized foreign-key journal is refused by the size cap first");
    let raw = Archive::open(&path).unwrap();
    assert!(raw.authorized(&alice, Verb::Read).is_err(), "raw authorized fails closed on any oversized journal");

    // 3. Foreign key within the cap: ignored, local live grant stays readable.
    std::fs::write(&journal, make_journal(&foreign_key, None)).unwrap();
    let opened = ArchiveHost::open(&path).expect("within-cap foreign-key journal is ignored");
    let peer = opened.open_connection().unwrap();
    assert!(peer.may_read(&alice, base).unwrap(), "a foreign journal must not block a local live grant");
    drop(peer);
    drop(raw);
    drop(opened);
    let raw = Archive::open(&path).unwrap();
    assert!(raw.authorized(&alice, Verb::Read).unwrap().contains(&base), "raw cover accepts the local live grant with a foreign-key journal");

    // 4. Corrupt local-key file within the cap: fail closed everywhere.
    std::fs::write(&journal, b"{this is not valid journal JSON").unwrap();
    assert!(ArchiveHost::open(&path).is_err(), "a corrupt journal must fail host startup");
    assert!(raw.authorized(&alice, Verb::Read).is_err(), "raw authorized must fail closed on a corrupt journal");
    drop(raw);
    let _ = std::fs::remove_file(&journal);
    cleanup(&path);
}

/// P3 boundary: exactly 4MiB of valid local-key JSON (entries=[] with
/// trailing whitespace) is accepted by the read side; one byte more is
/// rejected before parsing. Host/peer reads and raw cover keep the live local
/// grant at the accepted boundary and fail closed at 4MiB + 1.
#[test]
fn journal_raw_byte_cap_accepts_exactly_four_mib_and_rejects_one_more_byte() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("journal-exact-4mib");
    cleanup(&path);
    let journal = PathBuf::from(format!("{}.revocations", path.display()));
    let _ = std::fs::remove_dir_all(&journal);
    let _ = std::fs::remove_file(&journal);
    let mut db = Archive::open(&path).unwrap();
    let key_hex: String = db.key().iter().map(|b| format!("{:02x}", b)).collect();
    let host = Principal::host();
    let alice = who("T2", Ring::Reactor, 0);
    let base = db.save(&root()).unwrap();
    db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None).unwrap();
    drop(db);
    let limit = 4 * 1024 * 1024usize;
    let make_journal = |target_len: usize| -> Vec<u8> {
        let mut text = serde_json::to_vec(&json!({"version": 1, "archive_key": key_hex, "entries": []})).unwrap();
        assert!(text.len() <= target_len);
        text.resize(target_len, b' ');
        text
    };
    std::fs::write(&journal, make_journal(limit)).unwrap();
    assert_eq!(std::fs::metadata(&journal).unwrap().len() as usize, limit);
    let opened = ArchiveHost::open(&path).expect("a valid journal of exactly 4MiB is accepted");
    let peer = opened.open_connection().unwrap();
    assert!(peer.may_read(&alice, base).unwrap(), "the live local grant is authorized at the 4MiB boundary");
    drop(peer);
    drop(opened);
    let raw = Archive::open(&path).unwrap();
    assert!(raw.authorized(&alice, Verb::Read).unwrap().contains(&base), "raw cover works at the 4MiB boundary");
    drop(raw);

    std::fs::write(&journal, make_journal(limit + 1)).unwrap();
    assert_eq!(std::fs::metadata(&journal).unwrap().len() as usize, limit + 1);
    assert!(ArchiveHost::open(&path).is_err(), "4MiB + 1 must fail host startup");
    let raw = Archive::open(&path).unwrap();
    assert!(raw.authorized(&alice, Verb::Read).is_err(), "4MiB + 1 must fail raw authorized closed");
    drop(raw);
    let _ = std::fs::remove_file(&journal);
    cleanup(&path);
}

/// R1b double-storage failure boundary (documented, NOT a cross-crash
/// guarantee): the sidecar path is a real filesystem failure (directory) AND
/// the main DB transaction cannot start because another connection holds
/// BEGIN IMMEDIATE beyond busy_timeout. No persistent store accepted the
/// intent: revoke returns Err, only the current process memory remains
/// blocked (main intents=0, old grants row still present), and a host refuses
/// to start while the journal is unusable. After both obstacles are repaired,
/// without a retry from the same process a fresh Archive/Host would still
/// authorize the old grant (the documented R1b boundary); the same process
/// still holds its in-memory pending and can retry to actually delete the row
/// and clear both intent stores. This limitation is written verbatim in
/// docs/ARCHIVE-HOST.md 13.3 and the evidence README.
#[test]
fn double_storage_failure_only_blocks_in_memory_documented_boundary() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("double-storage-failure");
    cleanup(&path);
    let journal = PathBuf::from(format!("{}.revocations", path.display()));
    let _ = std::fs::remove_dir_all(&journal);
    let _ = std::fs::remove_file(&journal);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let alice = who("T2", Ring::Reactor, 0);
    let base = db.save(&root()).unwrap();
    let grant = db.grant(&host, "T2", Verb::Read, Scope::Branch, base, None).unwrap();
    let admin = rusqlite::Connection::open(&path).unwrap();
    admin.execute_batch("BEGIN IMMEDIATE;").unwrap();
    // Journal path is a directory: both read and atomic write fail.
    std::fs::create_dir(&journal).unwrap();
    let started = std::time::Instant::now();
    let result = db.revoke_grant(&host, grant);
    let elapsed = started.elapsed();
    assert!(result.is_err(), "sidecar write failure + busy main transaction must return Err, never success: {result:?}");
    assert!(!db.may_read(&alice, base).unwrap(), "only the current process memory blocks the failed revoke");
    let main_intents: i64 = admin
        .query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0))
        .unwrap();
    let old_rows: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE id=?1", [grant], |row| row.get(0))
        .unwrap();
    assert_eq!(main_intents, 0, "the busy main transaction never started: no main-table intent exists");
    assert_eq!(old_rows, 1, "the old grant row is still present");
    assert!(ArchiveHost::open(&path).is_err(), "a host refuses to start while the journal path is unusable");
    admin.execute_batch("ROLLBACK;").unwrap();
    std::fs::remove_dir(&journal).unwrap();
    // R1b documented boundary: no durable store accepted the intent. Do not
    // claim cross-crash persistence here; the old grant is readable again by
    // a fresh reader until a retry actually deletes it.
    let fresh = Archive::open(&path).unwrap();
    assert!(
        fresh.authorized(&alice, Verb::Read).unwrap().contains(&base),
        "R1b documented boundary: with no writable durable store there is no persisted intent"
    );
    drop(fresh);
    let fresh_host = ArchiveHost::open(&path).expect("journal path is writable again");
    let peer = fresh_host.open_connection().unwrap();
    assert!(peer.may_read(&alice, base).unwrap(), "R1b documented boundary: a fresh host has no persisted block to load");
    drop(peer);
    drop(fresh_host);
    println!(
        "R1B_DOCUMENTED_BOUNDARY elapsed_ms={} result_is_err={} main_intents={main_intents} rows={old_rows}",
        elapsed.as_millis(),
        result.is_err()
    );
    // The same process still holds the in-memory pending block and can retry
    // once both obstacles are gone; this removes the row for real.
    assert!(db.revoke_grant(&host, grant).unwrap(), "same-process retry after both obstacles are removed deletes the row");
    let left_intents: i64 = admin
        .query_row("SELECT count(*) FROM grant_revocations", [], |row| row.get(0))
        .unwrap();
    let left_rows: i64 = admin
        .query_row("SELECT count(*) FROM grants WHERE id=?1", [grant], |row| row.get(0))
        .unwrap();
    assert_eq!((left_intents, left_rows), (0, 0), "retry clears the main intent and deletes the old row");
    assert!(!db.authorized(&alice, Verb::Read).unwrap().contains(&base), "after the real retry the old grant is closed");
    drop(admin);
    drop(db);
    let _ = std::fs::remove_file(&journal);
    cleanup(&path);
}

/// Continue an archived point by one ordinary child round: the loaded prefix
/// carries this archive's node stamp, so `Archive::save` files the new point
/// with `parent = parent` (the same route a model commit takes).
fn continue_from(db: &mut Archive, parent: i64, delta: Value) -> i64 {
    let mut k = Kernel::new(2);
    let h = k.register(0, Rights::ALL).unwrap();
    let p = db.load(parent).unwrap();
    assert!(k.bind_prompt(h, p, vec![]));
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.close_stream(s, 1).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    let point = k
        .commit_branch(&mut t, vec![delta])
        .expect("a committed continuation point");
    k.finish(t, Decision::Renew);
    db.save(&point).unwrap()
}

fn selected_ids(db: &Archive, who: &Principal, sql: &str, bind: &[&str]) -> Vec<i64> {
    db.select_as(who, sql, bind)
        .unwrap()
        .into_iter()
        .map(|row| row[0].as_i64().unwrap())
        .collect()
}

fn count_rows(who: &Principal, db: &Archive) -> Vec<i64> {
    selected_ids(db, who, "SELECT id FROM checkpoints ORDER BY id", &[])
}

#[test]
fn branch_grant_on_the_original_root_covers_children_of_an_edit_branch() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-cover");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let t1 = who("T1", Ring::Reactor, 0);
    let r = db.save(&root()).unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "T1", Verb::Edit, Scope::Branch, r, None).unwrap();

    let ops = [Keep(1), Edit(1, "rewritten".into())];
    let e = db.edit_as(&t1, r, None, &ops).unwrap();
    let info = db.node(e).unwrap().unwrap();
    assert_eq!(info.parent, None);
    assert_eq!(info.edited_from, Some(r));
    assert_eq!(info.edited_into, Some(r));
    assert_eq!(db.chain(e).unwrap(), vec![e]);
    assert!(db.may_read(&t1, e).unwrap());
    assert!(db.may_edit(&t1, e, None));
    assert!(db.load_for(&t1, e).is_ok());

    // A normal round commits C as an ordinary child of the edit node E.
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"reply"}));
    let info_c = db.node(c).unwrap().unwrap();
    assert_eq!(info_c.parent, Some(e));
    assert_eq!(info_c.edited_into, None);
    assert_eq!(db.chain(c).unwrap(), vec![e, c], "branch_of(C) stays E");

    let sql = "SELECT id FROM checkpoints WHERE id = ?1";
    let c_arg = c.to_string();
    assert!(db.authorized(&t1, Verb::Read).unwrap().contains(&c));
    assert!(db.authorized(&t1, Verb::Edit).unwrap().contains(&c));
    assert!(db.may_read(&t1, c).unwrap(), "may_read(C) must agree with cover");
    assert!(db.may_edit(&t1, c, None), "may_edit(C, None) must agree with cover");
    assert!(db.load_for(&t1, c).is_ok(), "load_for(C) must agree with cover");
    assert!(db.trace_node(&t1, c).unwrap().is_some());
    assert_eq!(selected_ids(&db, &t1, sql, &[&c_arg]), vec![c]);

    // Editing C publishes an edit node whose branch root is E; continuing
    // from either C or that edit node must keep working for T1.
    let c_child = continue_from(&mut db, c, json!({"role":"assistant","content":"second"}));
    assert_eq!(db.node(c_child).unwrap().unwrap().parent, Some(c));
    assert_eq!(db.chain(c_child).unwrap(), vec![e, c, c_child]);
    assert!(db.may_read(&t1, c_child).unwrap());

    let second = [Keep(1), Edit(1, "second edit".into())];
    let c_edit = db
        .edit_as(&t1, c, None, &second)
        .expect("edit_as(T1, C, None, ...) keeps the R branch grant effective");
    let edit_info = db.node(c_edit).unwrap().unwrap();
    assert_eq!(edit_info.parent, None);
    assert_eq!(edit_info.edited_from, Some(c));
    assert_eq!(edit_info.edited_into, Some(e));
    assert!(db.may_read(&t1, c_edit).unwrap());
    let c2 = continue_from(&mut db, c_edit, json!({"role":"assistant","content":"again"}));
    let info_c2 = db.node(c2).unwrap().unwrap();
    assert_eq!(info_c2.parent, Some(c_edit));
    assert_eq!(db.chain(c2).unwrap(), vec![c_edit, c2]);
    assert!(db.authorized(&t1, Verb::Read).unwrap().contains(&c2));
    assert!(db.may_read(&t1, c2).unwrap());
    assert!(db.may_edit(&t1, c2, None));
    assert!(db.load_for(&t1, c2).is_ok());
    let c2_arg = c2.to_string();
    assert_eq!(selected_ids(&db, &t1, sql, &[&c2_arg]), vec![c2]);
    let third = [Keep(1), Edit(1, "third edit".into())];
    let c2_edit = db
        .edit_as(&t1, c2, None, &third)
        .expect("a second consecutive edit on the same edit branch is allowed");
    assert_eq!(db.node(c2_edit).unwrap().unwrap().edited_into, Some(c_edit));

    // Reopening keeps the same answers: no in-memory cache makes it pass.
    drop(db);
    let mut db = Archive::open(&path).unwrap();
    for node in [e, c, c_child, c_edit, c2, c2_edit] {
        assert!(db.authorized(&t1, Verb::Read).unwrap().contains(&node), "reopen read cover {node}");
        assert!(db.authorized(&t1, Verb::Edit).unwrap().contains(&node), "reopen edit cover {node}");
        assert!(db.may_read(&t1, node).unwrap(), "reopen may_read {node}");
        assert!(db.load_for(&t1, node).is_ok(), "reopen load_for {node}");
        assert!(db.may_edit(&t1, node, None), "reopen may_edit {node}");
    }
    let c2_edit_arg = c2_edit.to_string();
    assert_eq!(selected_ids(&db, &t1, sql, &[&c2_edit_arg]), vec![c2_edit]);
    let fourth = [Keep(1), Edit(1, "fourth edit".into())];
    let c2_edit_child = continue_from(&mut db, c2_edit, json!({"role":"assistant","content":"last"}));
    let more = db
        .edit_as(&t1, c2_edit_child, None, &fourth)
        .expect("editing after reopen still uses the original R branch grant");
    assert_eq!(db.node(more).unwrap().unwrap().edited_into, Some(c2_edit));
    drop(db);
    cleanup(&path);
}

fn sorted_ids(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids
}

#[test]
fn branch_coverage_boundaries_keep_node_scope_and_other_branches_out() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-boundaries");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let r = db.save(&root()).unwrap();
    let e1 = db.edit(r, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e1, json!({"role":"assistant","content":"c"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"c2"}));
    let d = continue_from(&mut db, e1, json!({"role":"assistant","content":"d"}));
    let f = db.edit(c, &[Keep(1), Edit(1, "f".into())]).unwrap();
    let fc = continue_from(&mut db, f, json!({"role":"assistant","content":"fc"}));
    let x = continue_from(&mut db, r, json!({"role":"assistant","content":"x"}));
    let other_point = CachePoint::committed(
        vec![json!({"role":"developer","content":"elsewhere"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    let s = db.save(&other_point).unwrap();

    let branch_of = |db: &Archive, id: i64| -> i64 {
        let info = db.node(id).unwrap().unwrap();
        info.edited_into.unwrap_or_else(|| db.chain(id).unwrap()[0])
    };
    assert_eq!(branch_of(&db, r), r);
    assert_eq!(branch_of(&db, e1), r);
    assert_eq!(branch_of(&db, c), e1);
    assert_eq!(branch_of(&db, c2), e1);
    assert_eq!(branch_of(&db, d), e1);
    assert_eq!(branch_of(&db, f), e1);
    assert_eq!(branch_of(&db, fc), f, "FC is a normal child of the edit node F");
    assert_eq!(branch_of(&db, x), r);
    assert_eq!(branch_of(&db, s), s);

    let all_covered = sorted_ids(vec![r, x, e1, c, c2, d, f, fc]);
    let e_branch_covered = sorted_ids(vec![e1, c, c2, d, f, fc]);

    // R branch grant: covers normal children and the whole edit branch.
    for verb in [Verb::Read, Verb::Edit] {
        db.grant(&host, "root_rw", verb, Scope::Branch, r, None).unwrap();
    }
    let root_rw = who("root_rw", Ring::Reactor, 0);
    assert_eq!(db.authorized(&root_rw, Verb::Read).unwrap(), all_covered);
    assert_eq!(db.authorized(&root_rw, Verb::Edit).unwrap(), all_covered);
    for node in [r, x, e1, c, c2, d, f, fc] {
        assert!(db.may_read(&root_rw, node).unwrap(), "root grant covers {node}");
        assert!(db.may_edit(&root_rw, node, None), "root edit grant covers {node}");
    }
    assert!(!db.may_read(&root_rw, s).unwrap());
    assert!(!db.may_edit(&root_rw, s, None));

    // A branch grant stored at the edit branch root E1 covers E1 and its
    // branch only; R and R's other children are ancestors/other branches.
    let e_work_read = db.grant(&host, "e_work", Verb::Read, Scope::Branch, c, None).unwrap();
    let e_work_edit = db.grant(&host, "e_work", Verb::Edit, Scope::Branch, c, None).unwrap();
    for (id, expected_node) in [(e_work_read, e1), (e_work_edit, e1)] {
        let g = db.grants_of("e_work").unwrap().into_iter().find(|g| g.id == id).unwrap();
        assert_eq!(g.scope, Scope::Branch);
        assert_eq!(g.node, expected_node, "grant(C) canonicalizes to branch_of(C)=E1");
    }
    let e_work = who("e_work", Ring::Reactor, 0);
    assert_eq!(db.authorized(&e_work, Verb::Read).unwrap(), e_branch_covered);
    assert_eq!(db.authorized(&e_work, Verb::Edit).unwrap(), e_branch_covered);
    for node in [e1, c, c2, d, f, fc] {
        assert!(db.may_read(&e_work, node).unwrap(), "E1 branch grant covers {node}");
    }
    for node in [r, x, s] {
        assert!(!db.may_read(&e_work, node).unwrap(), "E1 branch grant must not cover {node}");
        assert!(!db.may_edit(&e_work, node, None), "E1 branch edit grant must not cover {node}");
    }
    // Passing an edit node to grant(Scope::Branch) still canonicalizes by
    // branch_of: branch_of(E1)=R, so this is an R branch grant (documented).
    let e_alias = db.grant(&host, "e_alias", Verb::Read, Scope::Branch, e1, None).unwrap();
    let alias_grant = db.grants_of("e_alias").unwrap().into_iter().find(|g| g.id == e_alias).unwrap();
    assert_eq!(alias_grant.node, r, "branch_of(E1) stays R");
    let e_alias_who = who("e_alias", Ring::Reactor, 0);
    assert_eq!(db.authorized(&e_alias_who, Verb::Read).unwrap(), all_covered);
    for node in [e1, c, c2, d, f, fc] {
        assert!(db.may_read(&e_alias_who, node).unwrap());
    }

    // A grant on an unrelated branch covers only that branch.
    let other_who = who("other", Ring::Reactor, 0);
    db.grant(&host, "other", Verb::Read, Scope::Branch, s, None).unwrap();
    db.grant(&host, "other", Verb::Edit, Scope::Branch, s, None).unwrap();
    assert_eq!(db.authorized(&other_who, Verb::Read).unwrap(), vec![s]);
    assert_eq!(db.authorized(&other_who, Verb::Edit).unwrap(), vec![s]);
    assert!(db.may_read(&other_who, s).unwrap());
    for node in [r, e1, c, c2, d, f, fc, x] {
        assert!(!db.may_read(&other_who, node).unwrap());
        assert!(!db.may_edit(&other_who, node, None));
    }

    // Node-scope read grant: exactly C2, not its parent, ancestor, sibling or child.
    db.grant(&host, "node_read", Verb::Read, Scope::Node, c2, None).unwrap();
    let node_read = who("node_read", Ring::Reactor, 0);
    assert_eq!(db.authorized(&node_read, Verb::Read).unwrap(), vec![c2]);
    assert_eq!(count_rows(&node_read, &db), vec![c2]);
    assert!(db.may_read(&node_read, c2).unwrap());
    for node in [r, e1, c, d, f, fc, x, s] {
        assert!(!db.may_read(&node_read, node).unwrap(), "node grant must not cover {node}");
    }
    assert!(!db.may_edit(&node_read, c2, None));
    assert!(matches!(db.edit_as(&node_read, c2, None, &[Keep(1)]), Err(Error::Denied)));

    // Node-scope edit grant on C2 (with branch Read on E1 so lineage reads pass)
    // edits C2 exactly; it must not be widened to C2's children or siblings.
    db.grant(&host, "node_edit", Verb::Read, Scope::Branch, c, None).unwrap();
    db.grant(&host, "node_edit", Verb::Edit, Scope::Node, c2, None).unwrap();
    let node_edit = who("node_edit", Ring::Reactor, 0);
    assert_eq!(db.authorized(&node_edit, Verb::Edit).unwrap(), vec![c2]);
    assert!(db.may_read(&node_edit, c2).unwrap());
    assert!(db.may_edit(&node_edit, c2, None));
    assert!(!db.may_edit(&node_edit, c, None));
    assert!(!db.may_edit(&node_edit, d, None));
    assert!(matches!(db.edit_as(&node_edit, c, None, &[Keep(1)]), Err(Error::Denied)));
    let ne = db
        .edit_as(&node_edit, c2, None, &[Keep(1), Edit(1, "node-only edit".into())])
        .expect("the node-scope edit grant is effective on its exact node");
    assert_eq!(db.node(ne).unwrap().unwrap().edited_into, Some(e1));
    assert_eq!(db.authorized(&node_edit, Verb::Edit).unwrap(), sorted_ids(vec![c2, ne]));
    assert!(db.may_read(&node_edit, ne).unwrap());
    assert!(db.may_edit(&node_edit, ne, None));
    // The derived node grants on the published node are node-scope: a normal
    // child of NE does not inherit them (Read still comes from the E1 branch grant).
    let nc = continue_from(&mut db, ne, json!({"role":"assistant","content":"ne child"}));
    assert!(db.may_read(&node_edit, nc).unwrap());
    assert!(!db.may_edit(&node_edit, nc, None), "derived node edit grant must not cover the child");
    assert!(matches!(db.edit_as(&node_edit, nc, None, &[Keep(1)]), Err(Error::Denied)));
    assert_eq!(db.node(nc).unwrap().unwrap().parent, Some(ne));

    // The E-branch workaround still edits its own branch, and only that branch.
    let ew = db
        .edit_as(&e_work, c2, None, &[Keep(1), Edit(1, "edit-branch workaround".into())])
        .expect("the E1 branch grant authorizes editing C2");
    assert_eq!(db.node(ew).unwrap().unwrap().edited_into, Some(e1));
    assert!(db.may_read(&e_work, ew).unwrap());
    assert!(db.may_edit(&e_work, ew, None));
    assert!(matches!(db.edit_as(&e_work, r, None, &[Keep(1)]), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&e_work, x, None, &[Keep(1)]), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&e_work, s, None, &[Keep(1)]), Err(Error::Denied)));
    drop(db);
    cleanup(&path);
}

#[test]
fn cross_branch_edits_into_an_edit_branch_need_a_covering_write_grant() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-write");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let r = db.save(&root()).unwrap();
    let e1 = db.edit(r, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e1, json!({"role":"assistant","content":"c"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"c2"}));
    let x = continue_from(&mut db, r, json!({"role":"assistant","content":"x"}));
    let s = db
        .save(
            &CachePoint::committed(
                vec![json!({"role":"developer","content":"elsewhere"})],
                vec![],
                Protocol::Functions,
            )
            .unwrap(),
        )
        .unwrap();
    let ops = [Keep(1), Edit(1, "moved".into())];

    // Covering write grant on R (created by grant on X; branch_of(X)=R):
    // it reaches the edit branch children too, consistently with authorized(Write).
    db.grant(&host, "mover_r", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "mover_r", Verb::Edit, Scope::Branch, r, None).unwrap();
    let mover_r = who("mover_r", Ring::Reactor, 0);
    let sx = db.grant(&host, "mover_r", Verb::Write, Scope::Branch, x, None).unwrap();
    let sx_grant = db.grants_of("mover_r").unwrap().into_iter().find(|g| g.id == sx).unwrap();
    assert_eq!(sx_grant.node, r, "write on X canonicalizes to branch root R");
    let r_branch = sorted_ids(vec![r, e1, c, c2, x]);
    assert_eq!(db.authorized(&mover_r, Verb::Write).unwrap(), r_branch);
    assert_eq!(db.authorized(&mover_r, Verb::Read).unwrap(), r_branch);
    let into_c2 = db.edit_as(&mover_r, x, Some(c2), &ops).unwrap();
    assert_eq!(db.node(into_c2).unwrap().unwrap().edited_from, Some(x));
    assert_eq!(db.node(into_c2).unwrap().unwrap().edited_into, Some(e1));
    let into_x = db.edit_as(&mover_r, c, Some(x), &ops).unwrap();
    assert_eq!(db.node(into_x).unwrap().unwrap().edited_into, Some(r));
    assert!(matches!(db.edit_as(&mover_r, x, Some(s), &ops), Err(Error::Denied)));
    assert!(db.revoke_grant(&host, sx).unwrap());
    assert!(db.authorized(&mover_r, Verb::Write).unwrap().is_empty());
    assert!(matches!(db.edit_as(&mover_r, x, Some(c2), &ops), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&mover_r, x, Some(x), &ops), Err(Error::Denied)));

    // A write grant on the target's edit branch E1 (created by grant on C)
    // authorizes filing into C/C2 but not into another branch.
    db.grant(&host, "mover", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "mover", Verb::Edit, Scope::Branch, r, None).unwrap();
    let mover = who("mover", Ring::Reactor, 0);
    for target in [c, c2, x, s] {
        assert!(matches!(db.edit_as(&mover, c, Some(target), &ops), Err(Error::Denied)), "no write grant covers target {target}");
    }
    let sw = db.grant(&host, "mover", Verb::Write, Scope::Branch, c, None).unwrap();
    let sw_grant = db.grants_of("mover").unwrap().into_iter().find(|g| g.id == sw).unwrap();
    assert_eq!(sw_grant.node, e1, "write on C canonicalizes to E1");
    let writable = db.authorized(&mover, Verb::Write).unwrap();
    for target in [e1, c, c2] {
        assert!(writable.contains(&target), "write grant on E1 covers {target}");
    }
    for target in [r, x, s] {
        assert!(!writable.contains(&target), "E1 write grant must not cover {target}");
    }
    let moved = db.edit_as(&mover, x, Some(c2), &ops).unwrap();
    assert_eq!(db.node(moved).unwrap().unwrap().edited_from, Some(x));
    assert_eq!(db.node(moved).unwrap().unwrap().edited_into, Some(e1));
    let moved_normal = db.edit_as(&mover, x, Some(c), &ops).unwrap();
    assert_eq!(db.node(moved_normal).unwrap().unwrap().edited_into, Some(e1));
    assert!(matches!(db.edit_as(&mover, x, Some(s), &ops), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&mover, s, None, &ops), Err(Error::Denied)));
    assert!(db.revoke_grant(&host, sw).unwrap());
    assert!(matches!(db.edit_as(&mover, x, Some(c2), &ops), Err(Error::Denied)));
    assert!(!db.authorized(&mover, Verb::Write).unwrap().contains(&c2));
    // Reopen: withdrawn write coverage stays withdrawn.
    drop(db);
    let mut db = Archive::open(&path).unwrap();
    assert!(db.authorized(&mover, Verb::Write).unwrap().is_empty());
    assert!(matches!(db.edit_as(&mover, x, Some(c2), &ops), Err(Error::Denied)));
    assert!(db.authorized(&mover, Verb::Read).unwrap().contains(&e1));
    drop(db);
    cleanup(&path);
}
#[test]
fn edit_branch_child_clearance_is_enforced_for_covering_branch_grants() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-clearance");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let t1 = who("T1", Ring::Reactor, 0);
    let r = db.save(&root()).unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "T1", Verb::Edit, Scope::Branch, r, None).unwrap();
    let e = db.edit_as(&t1, r, None, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"c"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"c2"}));
    db.label(c2, None, Some(2)).unwrap();

    assert!(db.authorized(&t1, Verb::Read).unwrap().contains(&c));
    assert!(!db.authorized(&t1, Verb::Read).unwrap().contains(&c2));
    assert!(!db.authorized(&t1, Verb::Edit).unwrap().contains(&c2));
    assert!(!db.may_read(&t1, c2).unwrap());
    assert!(!db.may_edit(&t1, c2, None));
    assert!(matches!(db.load_for(&t1, c2), Err(Error::Denied)));
    let ids = selected_ids(&db, &t1, "SELECT id FROM checkpoints ORDER BY id", &[]);
    assert!(ids.contains(&c) && !ids.contains(&c2));
    let before = (db.digest().unwrap(), counts(&path));
    assert!(matches!(db.edit_as(&t1, c2, None, &[Keep(1)]), Err(Error::Denied)));
    assert_eq!((db.digest().unwrap(), counts(&path)), before);

    // The same holder id with clearance 2 still passes every covering branch grant.
    let t1_high = who("T1", Ring::Reactor, 2);
    assert!(db.may_read(&t1_high, c2).unwrap());
    assert!(db.authorized(&t1_high, Verb::Read).unwrap().contains(&c2));
    let cleared = db.edit_as(&t1_high, c2, None, &[Keep(1), Edit(1, "cleared".into())]).unwrap();
    let cleared_info = db.node(cleared).unwrap().unwrap();
    assert_eq!(cleared_info.clearance, 2);
    assert_eq!(cleared_info.edited_from, Some(c2));
    assert_eq!(cleared_info.edited_into, Some(e));
    assert!(db.may_read(&t1_high, cleared).unwrap());
    assert!(!db.may_read(&t1, cleared).unwrap());
    assert!(matches!(db.edit_as(&t1, cleared, None, &[Keep(1)]), Err(Error::Denied)));

    // Low clearance can still edit a low-clearance node in the same edit branch.
    let low = db.edit_as(&t1, c, None, &[Keep(1), Edit(1, "low".into())]).unwrap();
    assert_eq!(db.node(low).unwrap().unwrap().clearance, 0);
    assert_eq!(db.node(low).unwrap().unwrap().edited_into, Some(e));
    drop(db);
    cleanup(&path);
}

#[test]
fn edit_branch_child_content_classes_gate_covering_branch_grants() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-classes");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let t1 = who("T1", Ring::Reactor, 0);
    let r = db.save(&root()).unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "T1", Verb::Edit, Scope::Branch, r, None).unwrap();
    let e = db.edit_as(&t1, r, None, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"c"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"c2"}));
    db.label_content(&host, c2, ContentClass::PRIVACY, ContentClass::NONE).unwrap();

    assert!(db.authorized(&t1, Verb::Read).unwrap().contains(&c));
    assert!(!db.authorized(&t1, Verb::Read).unwrap().contains(&c2));
    assert!(!db.authorized(&t1, Verb::Edit).unwrap().contains(&c2));
    assert!(!db.may_read(&t1, c2).unwrap());
    assert!(!db.may_edit(&t1, c2, None));
    assert!(matches!(db.load_for(&t1, c2), Err(Error::Denied)));
    let ids = selected_ids(&db, &t1, "SELECT id FROM checkpoints ORDER BY id", &[]);
    assert!(ids.contains(&c) && !ids.contains(&c2));
    let before = (db.digest().unwrap(), counts(&path));
    assert!(matches!(db.edit_as(&t1, c2, None, &[Keep(1)]), Err(Error::Denied)));
    assert_eq!((db.digest().unwrap(), counts(&path)), before);

    let wrong = t1.clone().with_allowed_classes(ContentClass::SECURITY);
    assert!(!db.may_read(&wrong, c2).unwrap(), "SECURITY does not include PRIVACY");
    let allowed = t1.clone().with_allowed_classes(ContentClass::PRIVACY);
    assert!(db.may_read(&allowed, c2).unwrap());
    assert!(db.authorized(&allowed, Verb::Read).unwrap().contains(&c2));
    let cleared = db
        .edit_as(&allowed, c2, None, &[Keep(1), Edit(1, "privacy-ok".into())])
        .expect("an allowed class passes the covering branch grant");
    let cleared_info = db.node(cleared).unwrap().unwrap();
    assert_eq!(cleared_info.content_classes, ContentClass::PRIVACY);
    assert_eq!(cleared_info.edited_into, Some(e));
    assert!(db.may_read(&allowed, cleared).unwrap());
    assert!(!db.may_read(&t1, cleared).unwrap(), "replacements cannot wash inherited classes");
    assert!(matches!(db.edit_as(&t1, cleared, None, &[Keep(1)]), Err(Error::Denied)));
    drop(db);
    cleanup(&path);
}

#[test]
fn restricted_read_branch_grants_never_gate_edit_branch_children_as_full_reads() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-fields");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let r = db.save(&root()).unwrap();
    let e = db.edit(r, &[Keep(1), Edit(1, "secret e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"deep secret"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"more secret"}));
    let restricted = who("restricted", Ring::Reactor, 0);
    db.grant(&host, "restricted", Verb::Edit, Scope::Branch, r, None).unwrap();
    db.grant(&host, "restricted", Verb::Read, Scope::Branch, r, Some(&["role"])).unwrap();
    let covered = db.authorized(&restricted, Verb::Read).unwrap();
    for n in [r, e, c, c2] {
        assert!(covered.contains(&n), "cover still lists restricted-readable {n}");
        assert!(!db.may_read(&restricted, n).unwrap());
        assert!(!db.may_edit(&restricted, n, None));
        assert!(matches!(db.load_for(&restricted, n), Err(Error::Denied)));
    }
    let before = (db.digest().unwrap(), counts(&path));
    assert!(matches!(db.edit_as(&restricted, c, None, &[Keep(1)]), Err(Error::Denied)));
    assert_eq!((db.digest().unwrap(), counts(&path)), before);
    let c_arg = c.to_string();
    let rows = db
        .select_as(&restricted, "SELECT body FROM items WHERE cp = ?1 ORDER BY pos", &[&c_arg])
        .unwrap();
    assert!(!rows.is_empty());
    for row in &rows {
        let body = item(&row[0]);
        let obj = body.as_object().unwrap();
        assert!(obj.contains_key("role"));
        assert!(!obj.contains_key("content"), "restricted projection leaked content: {body}");
    }
    assert!(db.trace_node(&restricted, c).unwrap().is_none());

    // The union of covering branch grants is still none-wins: adding an
    // unrestricted E1 branch grant makes C/C2 fully readable and editable,
    // while R itself stays restricted-only.
    let mixed = who("mixed", Ring::Reactor, 0);
    db.grant(&host, "mixed", Verb::Edit, Scope::Branch, r, None).unwrap();
    db.grant(&host, "mixed", Verb::Read, Scope::Branch, r, Some(&["role"])).unwrap();
    let full_e = db.grant(&host, "mixed", Verb::Read, Scope::Branch, c, None).unwrap();
    let full_grant = db.grants_of("mixed").unwrap().into_iter().find(|g| g.id == full_e).unwrap();
    assert_eq!(full_grant.node, e, "grant(C) stored at E1");
    assert!(db.may_read(&mixed, c).unwrap(), "unrestricted E1 grant unions with restricted R grant");
    assert!(db.may_read(&mixed, e).unwrap());
    assert!(db.may_read(&mixed, c2).unwrap());
    assert!(!db.may_read(&mixed, r).unwrap(), "E1 branch grant must not lift the R-only restriction");
    assert!(matches!(db.edit_as(&mixed, r, None, &[Keep(1)]), Err(Error::Denied)));
    let full = db
        .select_as(&mixed, "SELECT body FROM items WHERE cp = ?1 ORDER BY pos", &[&c_arg])
        .unwrap();
    assert!(full.iter().any(|row| item(&row[0]).get("content").is_some()), "mixed union exposes full fields");
    let edited = db.edit_as(&mixed, c, None, &[Keep(1), Edit(1, "unrestricted".into())]).unwrap();
    assert_eq!(db.node(edited).unwrap().unwrap().edited_into, Some(e));
    assert!(db.may_read(&mixed, edited).unwrap());
    drop(db);
    cleanup(&path);
}

#[test]
fn edit_branch_coverage_is_withdrawn_by_revocation_and_survives_reopen() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-revoke");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let t1 = who("T1", Ring::Reactor, 0);
    let r = db.save(&root()).unwrap();
    let r_read = db.grant(&host, "T1", Verb::Read, Scope::Branch, r, None).unwrap();
    let r_edit = db.grant(&host, "T1", Verb::Edit, Scope::Branch, r, None).unwrap();
    let e = db.edit_as(&t1, r, None, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"c"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"c2"}));
    let ce = db.edit_as(&t1, c, None, &[Keep(1), Edit(1, "ce".into())]).unwrap();
    let cec = continue_from(&mut db, ce, json!({"role":"assistant","content":"cec"}));
    for n in [r, e, c, c2, ce, cec] {
        assert!(db.authorized(&t1, Verb::Read).unwrap().contains(&n), "before revoke {n}");
        assert!(db.authorized(&t1, Verb::Edit).unwrap().contains(&n), "before revoke {n}");
    }

    // Revoking the Read grant at the covering root withdraws Read from the
    // edit-branch children; E and CE stay readable only through the separate
    // node Read grants derived from the still-live edit grant.
    assert!(db.revoke_grant(&host, r_read).unwrap());
    assert_eq!(db.authorized(&t1, Verb::Read).unwrap(), sorted_ids(vec![e, ce]));
    for n in [r, c, c2, cec] {
        assert!(!db.may_read(&t1, n).unwrap(), "after read revoke {n}");
        assert!(!db.may_edit(&t1, n, None), "after read revoke {n}");
        assert!(matches!(db.edit_as(&t1, n, None, &[Keep(1)]), Err(Error::Denied)));
    }
    for n in [e, ce] {
        assert!(db.may_read(&t1, n).unwrap(), "derived node Read remains {n}");
    }

    // Revoking the Edit grant cascades the derived node Read/Edit grants.
    assert!(db.revoke_grant(&host, r_edit).unwrap());
    assert!(db.authorized(&t1, Verb::Read).unwrap().is_empty());
    assert!(db.authorized(&t1, Verb::Edit).unwrap().is_empty());
    assert!(db.grants_of("T1").unwrap().is_empty(), "derived grants are gone with the edit grant");
    for n in [r, e, c, c2, ce, cec] {
        assert!(!db.may_read(&t1, n).unwrap(), "after edit revoke {n}");
        assert!(!db.may_edit(&t1, n, None), "after edit revoke {n}");
        assert!(matches!(db.edit_as(&t1, n, None, &[Keep(1)]), Err(Error::Denied)));
    }

    // Reopen: nothing is revived; the trusted host still reads every node.
    drop(db);
    let mut db = Archive::open(&path).unwrap();
    assert!(db.authorized(&t1, Verb::Read).unwrap().is_empty());
    assert!(db.authorized(&t1, Verb::Edit).unwrap().is_empty());
    assert!(db.grants_of("T1").unwrap().is_empty());
    for n in [r, e, c, c2, ce, cec] {
        assert!(!db.may_read(&t1, n).unwrap(), "reopen {n}");
        assert!(!db.may_edit(&t1, n, None), "reopen {n}");
        assert!(matches!(db.edit_as(&t1, n, None, &[Keep(1)]), Err(Error::Denied)));
        assert!(db.may_read(&host, n).unwrap());
    }
    drop(db);
    cleanup(&path);
}

#[test]
fn pending_revocation_of_a_root_grant_blocks_edit_branch_descendants() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-pending");
    cleanup(&path);
    let journal = PathBuf::from(format!("{}.revocations", path.display()));
    let _ = std::fs::remove_dir_all(&journal);
    let _ = std::fs::remove_file(&journal);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let t1 = who("T1", Ring::Reactor, 0);
    let r = db.save(&root()).unwrap();
    let r_read = db.grant(&host, "T1", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "T1", Verb::Edit, Scope::Branch, r, None).unwrap();
    let e = db.edit_as(&t1, r, None, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"c"}));
    assert!(db.may_read(&t1, c).unwrap());
    let admin = rusqlite::Connection::open(&path).unwrap();
    admin.execute_batch("BEGIN IMMEDIATE;").unwrap();
    std::fs::create_dir(&journal).unwrap();
    let result = db.revoke_grant(&host, r_read);
    assert!(result.is_err(), "a failed DELETE must not report success: {result:?}");
    // The stale Read row is still stored, but the pending revocation removes
    // its coverage of the edit-branch child in this process.
    assert!(!db.may_read(&t1, c).unwrap(), "pending Read revocation must cover edit-branch children");
    assert!(matches!(db.load_for(&t1, c), Err(Error::Denied)));
    let before = (db.digest().unwrap(), counts(&path));
    assert!(matches!(db.edit_as(&t1, c, None, &[Keep(1)]), Err(Error::Denied)));
    assert_eq!((db.digest().unwrap(), counts(&path)), before);
    // While the journal path itself is unusable, cover fails closed as a whole.
    assert!(db.authorized(&t1, Verb::Read).is_err());
    admin.execute_batch("ROLLBACK;").unwrap();
    std::fs::remove_dir(&journal).unwrap();
    // With the journal path usable again the in-memory pending id still blocks cover.
    assert!(!db.authorized(&t1, Verb::Read).unwrap().contains(&c));
    // Retrying the revocation deletes the row; the child stays closed.
    assert!(db.revoke_grant(&host, r_read).unwrap());
    assert!(!db.may_read(&t1, c).unwrap());
    assert!(!db.authorized(&t1, Verb::Read).unwrap().contains(&c));
    drop(admin);
    drop(db);
    let _ = std::fs::remove_file(&journal);
    let _ = std::fs::remove_dir_all(&journal);
    cleanup(&path);
}

#[test]
fn edit_branch_denials_do_not_leak_node_existence_through_error_types() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-existence");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let t1 = who("T1", Ring::Reactor, 0);
    let r = db.save(&root()).unwrap();
    db.grant(&host, "T1", Verb::Read, Scope::Branch, r, None).unwrap();
    db.grant(&host, "T1", Verb::Edit, Scope::Branch, r, None).unwrap();
    let e = db.edit_as(&t1, r, None, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"c"}));
    let stranger = who("T9", Ring::Reactor, 0);
    let missing = 999_999i64;
    assert!(db.node(missing).unwrap().is_none());
    // Non-host missing and existing-but-denied nodes answer the same way.
    assert!(!db.may_read(&stranger, c).unwrap());
    assert!(!db.may_read(&stranger, missing).unwrap());
    for target in [c, missing] {
        assert!(matches!(db.edit_as(&stranger, target, None, &[Keep(1)]), Err(Error::Denied)), "edit_as {target}");
        assert!(
            matches!(db.edit_field_as(&stranger, target, None, 0, None, &[Keep(1), Edit(1, "x".into())]), Err(Error::Denied)),
            "edit_field_as {target}"
        );
        assert!(!db.may_edit(&stranger, target, None));
        assert!(db.trace_node(&stranger, target).unwrap().is_none());
        assert!(matches!(db.load_for(&stranger, target), Err(Error::Denied)));
    }
    assert!(selected_ids(&db, &stranger, "SELECT id FROM checkpoints ORDER BY id", &[]).is_empty());
    // An authorized source cannot probe a missing or unwritable target either.
    let s = db
        .save(
            &CachePoint::committed(
                vec![json!({"role":"developer","content":"other"})],
                vec![],
                Protocol::Functions,
            )
            .unwrap(),
        )
        .unwrap();
    let before = db.digest().unwrap();
    assert!(matches!(db.edit_as(&t1, e, Some(missing), &[Keep(1)]), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&t1, e, Some(s), &[Keep(1)]), Err(Error::Denied)));
    assert_eq!(db.digest().unwrap(), before, "denied probes write nothing");
    // Host contracts are unchanged: missing is Invalid, existing is readable.
    assert!(matches!(db.may_read(&host, missing), Err(Error::Invalid)));
    assert!(db.may_read(&host, c).unwrap());
    drop(db);
    cleanup(&path);
}

/// D1 regression: `into` names a target node, but publish files the new edit
/// into `branch_of(target)`. `write` must cover that canonical landing branch,
/// not merely the target node's own coverage. In particular branch_of(E)=R:
/// an E-root Write grant covers E's edit branch, but must not authorize
/// `into=Some(E)` (which lands in R); an R-root Write grant does authorize it.
#[test]
fn write_into_an_edit_node_is_checked_against_its_canonical_branch() {
    std::fs::create_dir_all("target").unwrap();
    let path = temp("edit-branch-write-destination");
    cleanup(&path);
    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let r = db.save(&root()).unwrap();
    let e = db.edit(r, &[Keep(1), Edit(1, "e".into())]).unwrap();
    let c = continue_from(&mut db, e, json!({"role":"assistant","content":"c"}));
    let c2 = continue_from(&mut db, c, json!({"role":"assistant","content":"c2"}));
    let x = continue_from(&mut db, r, json!({"role":"assistant","content":"x"}));
    let s_point = CachePoint::committed(
        vec![
            json!({"role":"developer","content":"elsewhere"}),
            json!({"role":"user","content":"S private detail"}),
        ],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    let s = db.save(&s_point).unwrap();
    let s2 = db.save(&s_point).unwrap();

    let branch_of = |db: &Archive, id: i64| -> i64 {
        let info = db.node(id).unwrap().unwrap();
        info.edited_into.unwrap_or_else(|| db.chain(id).unwrap()[0])
    };
    assert_eq!(branch_of(&db, r), r);
    assert_eq!(branch_of(&db, e), r, "branch_of(E)=R");
    assert_eq!(branch_of(&db, c), e, "branch_of(C)=E");
    assert_eq!(branch_of(&db, c2), e);

    // writer: Read+Edit only on the unrelated source branch S; Write is the
    // E-root branch grant stored at E (obtained through grant(Branch, C)).
    let writer = who("writer", Ring::Reactor, 0);
    db.grant(&host, "writer", Verb::Read, Scope::Branch, s, None).unwrap();
    db.grant(&host, "writer", Verb::Edit, Scope::Branch, s, None).unwrap();
    let ew = db.grant(&host, "writer", Verb::Write, Scope::Branch, c, None).unwrap();
    let ew_grant = db.grants_of("writer").unwrap().into_iter().find(|g| g.id == ew).unwrap();
    assert_eq!((ew_grant.scope, ew_grant.node), (Scope::Branch, e), "E-root Write grant is stored at E");
    let writer_write = sorted_ids(db.authorized(&writer, Verb::Write).unwrap());
    assert_eq!(writer_write, sorted_ids(vec![e, c, c2]));
    assert!(!writer_write.contains(&r), "R is outside the E-root write grant");
    assert_eq!(sorted_ids(db.authorized(&writer, Verb::Read).unwrap()), vec![s]);
    assert_eq!(sorted_ids(db.authorized(&writer, Verb::Edit).unwrap()), vec![s]);

    let ops = [Keep(1), Edit(1, "moved from S via E".into())];
    let before = (db.digest().unwrap(), counts(&path));
    // into=E writes into branch_of(E)=R: the E-root write grant does not
    // cover R (up(R) excludes E), so this must be Denied and leave no node.
    assert!(
        matches!(db.edit_as(&writer, s, Some(e), &ops), Err(Error::Denied)),
        "E-root Write must not authorize into=Some(E) (canonical landing branch R)"
    );
    assert_eq!((db.digest().unwrap(), counts(&path)), before, "denied into=E creates nothing");
    assert!(!db.may_edit(&writer, s, Some(e)), "may_edit agrees with edit_as denial");

    // Other targets still follow the canonical branch of the target: into=C
    // (branch_of(C)=E) is covered by the E-root Write grant, and into=C2 too.
    let into_c = db.edit_as(&writer, s, Some(c), &ops).expect("E-root Write covers target C's branch E");
    let into_c_info = db.node(into_c).unwrap().unwrap();
    assert_eq!(into_c_info.edited_from, Some(s));
    assert_eq!(into_c_info.edited_into, Some(e));
    assert!(db.authorized(&writer, Verb::Write).unwrap().contains(&into_c), "published node is in the writer's write cover");
    let into_c2 = db.edit_as(&writer, s, Some(c2), &ops).expect("E-root Write covers target C2's branch E");
    assert_eq!(db.node(into_c2).unwrap().unwrap().edited_into, Some(e));
    // E still does not cover R: targeting R remains denied; targeting S2 is denied.
    let after_c = (db.digest().unwrap(), counts(&path));
    assert!(matches!(db.edit_as(&writer, s, Some(r), &ops), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&writer, s, Some(x), &ops), Err(Error::Denied)));
    assert!(matches!(db.edit_as(&writer, s, Some(s2), &ops), Err(Error::Denied)));
    assert_eq!((db.digest().unwrap(), counts(&path)), after_c);

    // R-root Write covers the canonical landing branch R of into=E, so it works.
    let root_writer = who("root_writer", Ring::Reactor, 0);
    db.grant(&host, "root_writer", Verb::Read, Scope::Branch, s, None).unwrap();
    db.grant(&host, "root_writer", Verb::Edit, Scope::Branch, s, None).unwrap();
    let rw = db.grant(&host, "root_writer", Verb::Write, Scope::Branch, r, None).unwrap();
    let rw_grant = db.grants_of("root_writer").unwrap().into_iter().find(|g| g.id == rw).unwrap();
    assert_eq!((rw_grant.scope, rw_grant.node), (Scope::Branch, r));
    let into_e = db.edit_as(&root_writer, s, Some(e), &ops).expect("R-root Write authorizes into=Some(E)");
    let into_e_info = db.node(into_e).unwrap().unwrap();
    assert_eq!(into_e_info.parent, None);
    assert_eq!(into_e_info.edited_from, Some(s));
    assert_eq!(into_e_info.edited_into, Some(r), "into=Some(E) lands in branch_of(E)=R");
    assert!(db.authorized(&root_writer, Verb::Write).unwrap().contains(&into_e));
    // R-root Write also covers targets in the edit branch (R is in up(E)).
    let root_into_c2 = db.edit_as(&root_writer, s, Some(c2), &ops).expect("R-root Write covers branch E of C2");
    assert_eq!(db.node(root_into_c2).unwrap().unwrap().edited_into, Some(e));

    // The public ArchiveHost::edit path must reject the same E-root bypass
    // before publishing anything, and accept the R-root writer into E.
    drop(db);
    {
        let mut k = Kernel::new(1);
        let h = k.register(0, Rights::ALL).unwrap();
        let mut ah = ArchiveHost::open(&path).unwrap();
        ah.set_principal(h, writer.clone());
        let before_edit = counts(&path);
        let round = RoundRef::trigger(h, Ring::Reactor, s).into_branch(e);
        let outcome = ah.edit(&round, &[EditOp::Keep(1), EditOp::Edit(1, "host moved via E".into())]);
        assert!(matches!(outcome, Err(HostError::NotAuthorized)), "ArchiveHost::edit must reject the E-root Write into=E bypass");
        assert_eq!(counts(&path), before_edit, "rejected host edit creates no checkpoint/index/segment rows");
    }
    {
        let mut k = Kernel::new(1);
        let h = k.register(0, Rights::ALL).unwrap();
        let mut ah = ArchiveHost::open(&path).unwrap();
        ah.set_principal(h, root_writer.clone());
        let round = RoundRef::trigger(h, Ring::Reactor, s).into_branch(e);
        let outcome = ah.edit(&round, &[EditOp::Keep(1), EditOp::Edit(1, "host moved via R root".into())]);
        let outcome = outcome.expect("ArchiveHost::edit accepts the R-root Write into=E");
        assert_eq!(outcome.branch, r, "host reports the canonical landing branch R");
        assert_eq!(outcome.previous_branch, s);
    }
    cleanup(&path);
}

/// The documented scope ceiling applies to the readable node set, not to the
/// number of rows stored in the archive. `select` takes an explicit allowed
/// scope of the same shape, so both entries accept exactly 4096 nodes and
/// refuse 4097 with `Error::Limit`.
#[test]
fn scoped_queries_accept_4096_nodes_and_reject_4097_with_limit() {
    let path = temp("select-as-4096-scope");
    let writer = Writer::start(Archive::open(&path).unwrap(), 4096);
    for i in 0..4096u32 {
        let point = CachePoint::committed(
            vec![json!({
                "role": "user",
                "content": [{"type": "input_text", "text": format!("node {i}")}]
            })],
            Vec::new(),
            Protocol::Functions,
        )
        .unwrap();
        assert!(
            writer.enqueue(point).is_ok(),
            "node {i} fits the writer queue"
        );
    }
    assert_eq!(writer.finish().unwrap(), 4096);

    let mut db = Archive::open(&path).unwrap();
    let host = Principal::host();
    let query = "SELECT count(*) FROM checkpoints";
    assert_eq!(
        db.select_as(&host, query, &[]).unwrap(),
        vec![vec![json!(4096)]],
        "4096 readable nodes are within the documented scope ceiling"
    );
    let raw = rusqlite::Connection::open(&path).unwrap();
    let mut stmt = raw
        .prepare("SELECT id FROM checkpoints ORDER BY id")
        .unwrap();
    let ids: Vec<i64> = stmt
        .query_map([], |row| row.get::<_, i64>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    drop(stmt);
    drop(raw);
    assert_eq!(ids.len(), 4096);
    assert_eq!(
        db.select(&ids, query, &[]).unwrap(),
        vec![vec![json!(4096)]],
        "an explicit 4096-node allowed scope is accepted"
    );

    // One more node pushes only the host's readable scope over the ceiling;
    // a principal with no grants still reads an empty scope.
    let extra = CachePoint::committed(
        vec![json!({
            "role": "user",
            "content": [{"type": "input_text", "text": "node 4096"}]
        })],
        Vec::new(),
        Protocol::Functions,
    )
    .unwrap();
    let extra_id = db.save(&extra).unwrap();
    assert_eq!(extra_id, 4097);
    assert!(
        matches!(db.select_as(&host, query, &[]), Err(Error::Limit)),
        "4097 readable nodes exceed the documented scope ceiling"
    );
    let mut over = ids;
    over.push(extra_id);
    assert!(
        matches!(db.select(&over, query, &[]), Err(Error::Limit)),
        "4097 explicitly allowed nodes exceed the scope ceiling"
    );
    let nobody = who("nobody", Ring::Reactor, 0);
    assert_eq!(
        db.select_as(&nobody, query, &[]).unwrap(),
        vec![vec![json!(0)]],
        "nodes outside the caller's readable scope do not count toward the ceiling"
    );
    drop(db);
    cleanup(&path);
}
