#![cfg(feature = "sqlite")]
//! PHASE142 Candidate3 nested field visibility security tests (host-only, fail-closed).
use hyperreactor_kernel::{
    Ring,
    field_acl::{FieldAccess, FIELD_PATHS_FORMAT},
    history::{Archive, Error, Principal, Scope, Verb},
    inference::Protocol,
    prompt::CachePoint,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn temp(tag:&str)->PathBuf { std::env::temp_dir().join(format!("hyperreactor-nested-acl-{tag}-{}-{}.sqlite", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())) }
fn cleanup(p:&Path){ for s in ["","-wal","-shm"] { let _=std::fs::remove_file(format!("{}{s}",p.display())); } }
fn who(id:&str,ring:Ring,clr:u8)->Principal { Principal::new(id,ring,clr).unwrap() }
fn item(v:&Value)->Value { serde_json::from_str(v.as_str().unwrap()).unwrap() }
const SECRET_CANARIES: [&str; 10] = ["ada@secret","bob@secret","HIDDEN_PREF_TOKEN","HIDDEN_ARRAY_NAME","HIDDEN_IN_ARRAY","ONLYHIDDEN_SECRET","HIDDEN_Z_VAL","HIDDEN_CASE_KEY","stable-public-content","visible-assistant-content"];
fn nested_world(tag:&str)->(Archive,PathBuf,i64) {
    let path=temp(tag); let mut db=Archive::open(&path).unwrap();
    let point=CachePoint::committed(vec![
        json!({"role":"user","content":"stable-public-content","profile":{"name":"Ada","email":"ada@secret","preferences":{"theme":"dark","token":"HIDDEN_PREF_TOKEN"}},"profile.name":"literal-dotted","profile.x":{"y":"escaped-nested","z":"HIDDEN_Z_VAL"},"a\\b":"literal-backslash","star*":"wild-star","q?":"wild-question","zero[0]":"bracket-literal","arr":[{"name":"HIDDEN_ARRAY_NAME"}],"meta":null,"empty":{},"onlyhidden":{"secret":"ONLYHIDDEN_SECRET"},"Name":"HIDDEN_CASE_KEY"}),
        json!({"role":"assistant","content":"visible-assistant-content","profile":{"name":"Bob","email":"bob@secret"},"public_note":"note"}),
        json!({"role":"user","content":"tool-only-hidden","onlyhidden":{"secret":"ONLYHIDDEN_SECRET"}}),
        json!({"role":"assistant","content":"empty-profile","profile":{}}),
        json!({"role":"user","content":"array-profile","profile":[{"name":"HIDDEN_IN_ARRAY"}]}),
    ], vec![], Protocol::Functions).unwrap();
    let base=db.save(&point).unwrap(); (db,path,base)
}
fn raw_fields(path:&Path, holder:&str)->String { let conn=rusqlite::Connection::open(path).unwrap(); conn.query_row("SELECT fields FROM grants WHERE holder=?1 ORDER BY id DESC LIMIT 1",[holder],|r|r.get::<_,Option<String>>(0)).unwrap().unwrap() }
fn all_text(rows:&[Vec<Value>])->String { serde_json::to_string(rows).unwrap() }
fn assert_no_secret(text:&str, tag:&str){ for c in SECRET_CANARIES { assert!(!text.contains(c),"hidden canary {c} leaked in {tag}: {text}"); } }

#[test]
fn legacy_v1_dotted_and_backslash_are_literal_top_level_and_bytes_unchanged() {
    let (mut db,path,base)=nested_world("legacy"); let host=Principal::host(); let legacy=who("legacy",Ring::Reactor,2);
    let id=db.grant(&host,"legacy",Verb::Read,Scope::Branch,base,Some(&["role","profile.name","a\\b"])).unwrap();
    let raw=raw_fields(&path,"legacy"); assert_eq!(raw, r#"["role","profile.name","a\\b"]"#, "legacy v1 raw bytes/order preserved exactly");
    let g=db.grants_of("legacy").unwrap().into_iter().find(|g|g.id==id).unwrap(); let fields=g.fields.as_ref().expect("restricted"); assert!(!fields.is_nested()); assert_eq!(fields.legacy_keys().unwrap(), &["role".to_owned(),"profile.name".to_owned(),"a\\b".to_owned()][..]);
    let rows=db.select_as(&legacy,"SELECT cp,pos,body FROM items ORDER BY cp,pos",&[]).unwrap();
    // item1 exposes role + literal profile.name + literal a\b; item2/3/4/5 expose role only (5 rows total).
    assert_eq!(rows.len(),5); let txt=all_text(&rows); assert_no_secret(&txt,"legacy");
    for r in &rows { let b=item(&r[2]); assert!(b.get("role").is_some()); assert!(b.get("profile").is_none(),"legacy dotted top-level must never reveal nested profile object: {b}"); assert!(b.get("content").is_none()); }
    assert_eq!(item(&rows[0][2]), json!({"a\\b":"literal-backslash","profile.name":"literal-dotted","role":"user"}));
    assert_eq!(item(&rows[1][2]), json!({"role":"assistant"}));
    // legacy literal backslash/dot key grant reveals only the top-level literal key, never nested fields.
    let dot=who("dot",Ring::Reactor,2); db.grant(&host,"dot",Verb::Read,Scope::Branch,base,Some(&["profile.name"])).unwrap(); let rd=db.select_as(&dot,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rd.len(),1); assert_eq!(item(&rd[0][0]),json!({"profile.name":"literal-dotted"}));
    let bs=who("bs",Ring::Reactor,2); db.grant(&host,"bs",Verb::Read,Scope::Branch,base,Some(&["a\\b"])).unwrap(); let rb=db.select_as(&bs,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rb.len(),1); assert_eq!(item(&rb[0][0]),json!({"a\\b":"literal-backslash"}));
    drop(db); cleanup(&path);
}

#[test]
fn nested_leaf_projection_hides_siblings_and_sql_and_keeps_arrays_wildcards_literal() {
    let (mut db,path,base)=nested_world("leaf"); let host=Principal::host(); let leaf=who("leaf",Ring::Reactor,2);
    db.grant_paths(&host,"leaf",Verb::Read,Scope::Branch,base,&["profile.name"]).unwrap();
    let rows=db.select_as(&leaf,"SELECT cp,pos,body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rows.len(),2,"only items with visible profile.name remain; arrays/empty/missing drop");
    let txt=all_text(&rows); assert_no_secret(&txt,"leaf"); assert!(!txt.contains("profile.email")&&!txt.contains("profile.preferences"));
    assert_eq!(item(&rows[0][2]),json!({"profile":{"name":"Ada"}})); assert_eq!(item(&rows[1][2]),json!({"profile":{"name":"Bob"}}));
    assert_eq!(db.select_as(&leaf,"SELECT json_extract(body,'$.profile.email') FROM items",&[]).unwrap(),vec![vec![Value::Null],vec![Value::Null]]);
    assert_eq!(db.select_as(&leaf,"SELECT count(*) FROM items WHERE body GLOB ?1",&["*ada@secret*"]).unwrap(),vec![vec![json!(0)]]);
    assert!(db.select_as(&leaf,"SELECT body FROM payloads",&[]).is_err()); assert!(db.select_as(&leaf,"SELECT * FROM payloads",&[]).is_err());
    // Terminal whole subtree includes object/array/empty unchanged, but never sibling top-level.
    let terminal=who("terminal",Ring::Reactor,2); db.grant_paths(&host,"terminal",Verb::Read,Scope::Branch,base,&["profile"]).unwrap(); let rt=db.select_as(&terminal,"SELECT cp,pos,body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rt.len(),4,"items1,2,4,5 have profile; item3 lacks profile");
    assert_eq!(item(&rt[0][2]), json!({"profile":{"email":"ada@secret","name":"Ada","preferences":{"theme":"dark","token":"HIDDEN_PREF_TOKEN"}}}));
    assert_eq!(item(&rt[1][2]), json!({"profile":{"email":"bob@secret","name":"Bob"}}));
    assert_eq!(item(&rt[2][2]), json!({"profile":{}}),"terminal empty object is explicitly visible");
    assert_eq!(item(&rt[3][2]), json!({"profile":[{"name":"HIDDEN_IN_ARRAY"}]}),"terminal array whole value is visible");
    let tt=all_text(&rt); assert!(!tt.contains("stable-public-content")&&!tt.contains("visible-assistant-content")&&!tt.contains("ONLYHIDDEN_SECRET"));
    // Deeper path through array never traverses elements; terminal array only is intentional above.
    let deeparr=who("deeparr",Ring::Reactor,2); db.grant_paths(&host,"deeparr",Verb::Read,Scope::Branch,base,&["arr.name"]).unwrap(); assert!(db.select_as(&deeparr,"SELECT body FROM items",&[]).unwrap().is_empty());
    let arr=who("arr",Ring::Reactor,2); db.grant_paths(&host,"arr",Verb::Read,Scope::Branch,base,&["arr"]).unwrap(); let ra=db.select_as(&arr,"SELECT body FROM items",&[]).unwrap(); assert_eq!(ra.len(),1); assert_eq!(item(&ra[0][0]),json!({"arr":[{"name":"HIDDEN_ARRAY_NAME"}]}));
    // Wildcard-looking chars are ordinary literal object keys, never patterns.
    let wild=who("wild",Ring::Reactor,2); db.grant_paths(&host,"wild",Verb::Read,Scope::Branch,base,&["star*","q?","zero[0]"]).unwrap(); let rw=db.select_as(&wild,"SELECT body FROM items",&[]).unwrap(); assert_eq!(rw.len(),1); assert_eq!(item(&rw[0][0]),json!({"q?":"wild-question","star*":"wild-star","zero[0]":"bracket-literal"}));
    let pattern=who("pattern",Ring::Reactor,2); db.grant_paths(&host,"pattern",Verb::Read,Scope::Branch,base,&["profile.*"]).unwrap(); assert!(db.select_as(&pattern,"SELECT body FROM items",&[]).unwrap().is_empty(),"* is literal child, not wildcard");
    // Escaped dotted and backslash paths parse into literal segment keys; deeper escaped parent preserves exact match only.
    let esc=who("esc",Ring::Reactor,2); db.grant_paths(&host,"esc",Verb::Read,Scope::Branch,base,&["profile\\.name","a\\\\b","profile\\.x.y"]).unwrap(); let re=db.select_as(&esc,"SELECT body FROM items",&[]).unwrap(); assert_eq!(re.len(),1); assert_eq!(item(&re[0][0]),json!({"a\\b":"literal-backslash","profile.name":"literal-dotted","profile.x":{"y":"escaped-nested"}})); assert!(!all_text(&re).contains("HIDDEN_Z_VAL"));
    // Exact Unicode/case: wrong case is valid filter but matches nothing (no casefold/normalization).
    let case=who("case",Ring::Reactor,2); db.grant_paths(&host,"case",Verb::Read,Scope::Branch,base,&["profile.Name"]).unwrap(); assert!(db.select_as(&case,"SELECT body FROM items",&[]).unwrap().is_empty());
    drop(db); cleanup(&path);
}

#[test]
fn host_only_bounds_canonical_dedup_v1_v2_distinct_union_and_revocation() {
    let (mut db,path,base)=nested_world("poly"); let host=Principal::host(); let archive_before=db.grants_of("bounds").unwrap().len();
    let outsider=who("outsider",Ring::Reactor,2); assert!(matches!(db.grant_paths(&outsider,"bounds",Verb::Read,Scope::Branch,base,&["profile.name"]),Err(Error::Protected)));
    let invalid_paths: Vec<Vec<String>> = vec![vec!["".into()],vec!["profile.".into()],vec![".profile".into()],vec!["profile..name".into()],vec!["profile\\x".into()],vec!["profile\\".into()],vec![vec!["s";9].join(".")],vec![vec!["x";65].join(".")],vec!["p".repeat(513)],vec!["p".repeat(1025)]];
    for paths in invalid_paths { let refs:Vec<&str>=paths.iter().map(String::as_str).collect(); assert!(matches!(db.grant_paths(&host,"bounds",Verb::Read,Scope::Branch,base,&refs),Err(Error::Invalid)),"invalid path must reject {paths:?}"); }
    let many:Vec<String>=(0..65).map(|i|format!("k{i}")).collect(); let refs:Vec<&str>=many.iter().map(String::as_str).collect(); assert!(matches!(db.grant_paths(&host,"bounds",Verb::Read,Scope::Branch,base,&refs),Err(Error::Invalid)),"65 paths rejected"); assert_eq!(db.grants_of("bounds").unwrap().len(),archive_before,"rejected grants create no row");
    assert!(matches!(db.grant_paths(&host,"bounds",Verb::Edit,Scope::Branch,base,&["profile.name"]),Err(Error::Invalid))); assert!(db.grants_of("bounds").unwrap().is_empty());
    // Exactly64 paths valid (disjoint keys -> no shadowing).
    let ok64:Vec<String>=(0..64).map(|i|format!("k{i}")).collect(); let refs:Vec<&str>=ok64.iter().map(String::as_str).collect(); let id64=db.grant_paths(&host,"bounds64",Verb::Read,Scope::Branch,base,&refs).unwrap(); assert!(id64>0);
    // 8 segments exact valid; 9 invalid already above. Decoded bytes512 exact valid.
    let seg8=vec!["s";8].join("."); let id8=db.grant_paths(&host,"bounds8",Verb::Read,Scope::Branch,base,&[seg8.as_str()]).unwrap(); assert!(id8>0);
    let p512="x".repeat(512); let id512=db.grant_paths(&host,"bounds512",Verb::Read,Scope::Branch,base,&[p512.as_str()]).unwrap(); assert!(id512>0);
    // Canonical v2: duplicates/unsorted/ancestor-shadowed collapse deterministically; same semantic set same id/raw.
    let id=db.grant_paths(&host,"canon",Verb::Read,Scope::Branch,base,&["profile.name","profile","profile.name","a.b"]).unwrap();
    let raw=raw_fields(&path,"canon"); let expected=format!(r#"{{"format":"{FIELD_PATHS_FORMAT}","paths":[["a","b"],["profile"]]}}"#); assert_eq!(raw,expected);
    let id2=db.grant_paths(&host,"canon",Verb::Read,Scope::Branch,base,&["profile","a.b","a.b"]).unwrap(); assert_eq!(id,id2,"canonical semantic duplicate returns same grant id");
    let gf=db.grants_of("canon").unwrap(); assert_eq!(gf.len(),1); assert!(gf[0].fields.as_ref().unwrap().is_nested()); assert!(gf[0].fields.as_ref().unwrap().legacy_keys().is_none());
    // Legacy v1 and v2 with same subtree are distinct rows/raw; revoking one leaves the other; v2 narrower never subtracts legacy.
    let id_legacy=db.grant(&host,"mix",Verb::Read,Scope::Branch,base,Some(&["profile"])).unwrap(); let id_v2=db.grant_paths(&host,"mix",Verb::Read,Scope::Branch,base,&["profile.name"]).unwrap(); assert_ne!(id_legacy,id_v2); assert_eq!(db.grants_of("mix").unwrap().len(),2);
    let mix=who("mix",Ring::Reactor,2); let r=db.select_as(&mix,"SELECT cp,pos,body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(r.len(),4); let m=all_text(&r); assert!(m.contains("ada@secret")&&m.contains("HIDDEN_PREF_TOKEN")); assert_eq!(item(&r[0][2]),json!({"profile":{"email":"ada@secret","name":"Ada","preferences":{"theme":"dark","token":"HIDDEN_PREF_TOKEN"}}}));
    assert!(db.revoke_grant(&host,id_legacy).unwrap()); let r=db.select_as(&mix,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(r.len(),2); let m=all_text(&r); assert!(!m.contains("ada@secret")&&!m.contains("HIDDEN_PREF_TOKEN")); assert_eq!(item(&r[0][0]),json!({"profile":{"name":"Ada"}}));
    assert!(db.revoke_grant(&host,id_v2).unwrap()); assert!(db.select_as(&mix,"SELECT body FROM items",&[]).unwrap().is_empty());
    // Two restricted v2 grants union; terminal ancestor subsumes descendants; revoking one keeps other.
    let un=who("union",Ring::Reactor,2); let u1=db.grant_paths(&host,"union",Verb::Read,Scope::Branch,base,&["profile.name"]).unwrap(); let u2=db.grant_paths(&host,"union",Verb::Read,Scope::Branch,base,&["profile.email","profile.preferences.theme"]).unwrap(); let ru=db.select_as(&un,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(ru.len(),2); assert_eq!(item(&ru[0][0]),json!({"profile":{"email":"ada@secret","name":"Ada","preferences":{"theme":"dark"}}})); assert_eq!(item(&ru[1][0]),json!({"profile":{"email":"bob@secret","name":"Bob"}}));
    assert!(db.revoke_grant(&host,u2).unwrap()); let ru=db.select_as(&un,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(ru.len(),2); assert_eq!(item(&ru[0][0]),json!({"profile":{"name":"Ada"}})); assert!(db.revoke_grant(&host,u1).unwrap()); assert!(db.select_as(&un,"SELECT body FROM items",&[]).unwrap().is_empty());
    drop(db); cleanup(&path);
}

#[test]
fn nested_restricted_is_not_full_gate_and_own_grant_v2_row_is_opaque_canonical() {
    let (mut db,path,base)=nested_world("gates"); let host=Principal::host(); let g=who("gate",Ring::Reactor,2);
    let id=db.grant_paths(&host,"gate",Verb::Read,Scope::Node,base,&["profile.name"]).unwrap();
    assert!(!db.may_read(&g,base).unwrap(),"nested restricted grant is never a full read"); assert!(!db.may_edit(&g,base,None)); assert!(matches!(db.load_for(&g,base),Err(Error::Denied)));
    let r=db.select_as(&g,"SELECT id,fields FROM grants",&[]).unwrap(); assert_eq!(r.len(),1); let fields=r[0][1].as_str().unwrap(); assert_eq!(fields,format!(r#"{{"format":"{FIELD_PATHS_FORMAT}","paths":[["profile","name"]]}}"#)); let parsed:Value=serde_json::from_str(fields).unwrap(); assert_eq!(parsed["format"],json!(FIELD_PATHS_FORMAT)); assert_eq!(parsed["paths"],json!([["profile","name"]]));
    assert_eq!(db.select_as(&g,"SELECT count(*) FROM edit_index",&[]).unwrap(),vec![vec![json!(0)]]);
    // Host raw read path is unaffected by restricted non-host grants.
    let host_rows=db.select(&[base],"SELECT body FROM items ORDER BY pos",&[]).unwrap(); assert_eq!(host_rows.len(),5); assert!(all_text(&host_rows).contains("ada@secret"));
    let gf=db.grants_of("gate").unwrap(); assert_eq!(gf[0].id,id); assert!(matches!(&gf[0].fields,Some(FieldAccess{..})));
    // re-open archive via same path would decode typed grant (own reader), still restricted, not widened.
    drop(gf); drop(db); let db=Archive::open(&path).unwrap(); let g=who("gate",Ring::Reactor,2); assert!(!db.may_read(&g,base).unwrap()); let rows=db.select_as(&g,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rows.len(),2); assert!(all_text(&rows).contains("Ada")&&!all_text(&rows).contains("ada@secret")); drop(db); cleanup(&path);
}

#[test]
fn malformed_noncanonical_v2_and_legacy_bad_values_fail_closed_without_full_or_legacy_fallback() {
    let (mut db,path,base)=nested_world("malformed"); let host=Principal::host(); let victim=who("victim",Ring::Reactor,2);
    let id=db.grant_paths(&host,"victim",Verb::Read,Scope::Branch,base,&["profile.name"]).unwrap(); let valid=raw_fields(&path,"victim");
    assert!(serde_json::from_str::<Vec<String>>(&valid).is_err(),"old811 decoder expects Vec<String>; v2 object must fail deserialize (failclosed)");
    let malformed=[r#"{"format":"hyperreactor.field-paths/1","paths":[["profile","name"]]}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[["profile","name"]],"extra":1}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[["profile","name"],["profile","email"]]}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[["profile"],["profile","name"]]}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[["profile","name"],["profile","name"]]}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[]}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[["profile",""]]}"#.to_owned(), r#"{"format":"hyperreactor.field-paths/2","paths":[["s","s","s","s","s","s","s","s","s"]]}"#.to_owned(), format!(r#"{{"format":"hyperreactor.field-paths/2","paths":[["{}"]]}}"#, "x".repeat(513)), r#"{"format":"hyperreactor.field-paths/2", "paths":[["profile","name"]]}"#.to_owned(), r#"null"#.to_owned(), r#"["profile",1]"#.to_owned()];
    for (i,bad) in malformed.iter().enumerate() {
        { let conn=rusqlite::Connection::open(&path).unwrap(); conn.execute("UPDATE grants SET fields=?1 WHERE id=?2",rusqlite::params![bad,id]).unwrap(); }
        let g=db.grants_of("victim"); assert!(matches!(g,Err(Error::Invalid)),"malformed v2 #{i} must fail grants_of closed: {bad}");
        let s=db.select_as(&victim,"SELECT body FROM items",&[]); assert!(matches!(s,Err(Error::Invalid)),"malformed v2 #{i} must fail select_as closed, never full/legacy: {bad}");
        let txt=format!("{g:?} {s:?}"); assert_no_secret(&txt,&format!("malformed error #{i}"));
    }
    { let conn=rusqlite::Connection::open(&path).unwrap(); conn.execute("UPDATE grants SET fields=?1 WHERE id=?2",rusqlite::params![valid,id]).unwrap(); }
    let rows=db.select_as(&victim,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rows.len(),2); assert_eq!(item(&rows[0][0]),json!({"profile":{"name":"Ada"}}));
    // Legacy malformed non-string array fails decode too (not silently empty/full).
    { let conn=rusqlite::Connection::open(&path).unwrap(); conn.execute("UPDATE grants SET fields=?1 WHERE id=?2",rusqlite::params![r#"["role",7]"#,id]).unwrap(); }
    assert!(matches!(db.grants_of("victim"),Err(Error::Invalid)));
    drop(db); cleanup(&path);
}

#[test]
fn legacy_large_v1_arrays_keep_old_acceptance_while_large_v2_object_is_guarded_failclosed() {
    let (mut db,path,base)=nested_world("large-legacy"); let host=Principal::host(); let h=who("large",Ring::Reactor,2);
    let id=db.grant(&host,"large",Verb::Read,Scope::Branch,base,Some(&["role"])).unwrap();
    // Old811 decode used serde_json::from_str::<Vec<String>> without a size cap.
    // A >1MiB legacy array/string remains literal top-level key data, never full.
    let huge_key=format!("HIDDEN_LEGACY_LARGE_{}", "k".repeat(1_100_000));
    let legacy=serde_json::to_string(&vec!["role".to_owned(),huge_key.clone()]).unwrap(); assert!(legacy.len()>1_048_576);
    { let conn=rusqlite::Connection::open(&path).unwrap(); conn.execute("UPDATE grants SET fields=?1 WHERE id=?2",rusqlite::params![legacy,id]).unwrap(); }
    let gf=db.grants_of("large").unwrap(); assert_eq!(gf.len(),1); let fields=gf[0].fields.as_ref().expect("still restricted"); assert!(!fields.is_nested()); assert_eq!(fields.legacy_keys().unwrap().len(),2); assert_eq!(fields.legacy_keys().unwrap()[0],"role");
    let rows=db.select_as(&h,"SELECT body FROM items ORDER BY cp,pos",&[]).unwrap(); assert_eq!(rows.len(),5,"still legacy top-level restricted rows, only role visible"); let text=all_text(&rows); assert!(!text.contains("HIDDEN_LEGACY_LARGE_")&&!text.contains("ada@secret")); assert!(rows.iter().all(|r|item(&r[0])==json!({"role":item(&r[0])["role"]})));
    // The new v2 object guard still rejects oversized stored text before parsing.
    let huge_v2=format!(r#"{{"format":"{FIELD_PATHS_FORMAT}","paths":[["role"]],"pad":"{}"}}"#, "p".repeat(1_100_000)); assert!(huge_v2.len()>1_048_576);
    { let conn=rusqlite::Connection::open(&path).unwrap(); conn.execute("UPDATE grants SET fields=?1 WHERE id=?2",rusqlite::params![huge_v2,id]).unwrap(); }
    let g=db.grants_of("large"); assert!(matches!(g,Err(Error::Invalid))); let s=db.select_as(&h,"SELECT body FROM items",&[]); assert!(matches!(s,Err(Error::Invalid))); assert!(!format!("{g:?} {s:?}").contains("HIDDEN_LEGACY_LARGE_"));
    drop(db); cleanup(&path);
}
#[test]
fn nested_path_limits_count_utf8_bytes_raw_input_and_reject_noncanonical_text() {
    let (mut db, path, base) = nested_world("bounds2");
    let host = Principal::host();

    // An empty path list is invalid and writes no grant row.
    let empty: &[&str] = &[];
    assert!(matches!(
        db.grant_paths(&host, "empty", Verb::Read, Scope::Branch, base, empty),
        Err(Error::Invalid)
    ));
    assert!(db.grants_of("empty").unwrap().is_empty());

    // Nested path grants are read-only: Edit and Write are refused before any
    // row is created.
    for verb in [Verb::Edit, Verb::Write] {
        assert!(matches!(
            db.grant_paths(
                &host,
                "nonread",
                verb,
                Scope::Branch,
                base,
                &["profile.name"]
            ),
            Err(Error::Invalid)
        ));
    }
    assert!(db.grants_of("nonread").unwrap().is_empty());

    // Decoded segment bytes are UTF-8 bytes: 170 three-byte characters plus two
    // ASCII bytes hit the exact 512-byte bound; one more byte is refused.
    let exact_utf8 = format!("{}ab", "字".repeat(170));
    assert_eq!(exact_utf8.len(), 512);
    let id_utf8 = db
        .grant_paths(
            &host,
            "utf8",
            Verb::Read,
            Scope::Branch,
            base,
            &[exact_utf8.as_str()],
        )
        .unwrap();
    assert!(id_utf8 > 0);
    let too_long_utf8 = format!("{exact_utf8}c");
    assert_eq!(too_long_utf8.len(), 513);
    assert!(matches!(
        db.grant_paths(
            &host,
            "utf8",
            Verb::Read,
            Scope::Branch,
            base,
            &[too_long_utf8.as_str()]
        ),
        Err(Error::Invalid)
    ));

    // Canonical v2 order is UTF-8 byte order and exact Unicode is preserved.
    let id_order = db
        .grant_paths(
            &host,
            "order",
            Verb::Read,
            Scope::Branch,
            base,
            &["é", "z", "中", "a"],
        )
        .unwrap();
    assert!(id_order > 0);
    assert_eq!(
        raw_fields(&path, "order"),
        format!(
            r#"{{"format":"{}","paths":[["a"],["z"],["é"],["中"]]}}"#,
            FIELD_PATHS_FORMAT
        )
    );

    // The 1024-byte raw dotted cap is checked before escapes are decoded: 512
    // decoded backslash bytes need 1024 raw bytes and are accepted, while two
    // 256-backslash-decoding segments need 1025 raw bytes with only 512 decoded
    // bytes and are refused.
    let slash = char::from(92u8).to_string();
    let extreme = slash.repeat(1024);
    assert_eq!(extreme.len(), 1024);
    let id_extreme = db
        .grant_paths(
            &host,
            "raw_bound",
            Verb::Read,
            Scope::Branch,
            base,
            &[extreme.as_str()],
        )
        .unwrap();
    assert!(id_extreme > 0);
    let half = slash.repeat(512);
    let over_raw = format!("{half}.{half}");
    assert_eq!(over_raw.len(), 1025);
    assert!(matches!(
        db.grant_paths(
            &host,
            "raw_bound",
            Verb::Read,
            Scope::Branch,
            base,
            &[over_raw.as_str()]
        ),
        Err(Error::Invalid)
    ));

    // Stored v2 text is strict canonical JSON: swapped object key order or
    // leading/trailing whitespace fails closed instead of widening or falling
    // back to legacy/full access.
    let victim = who("canon_text", Ring::Reactor, 2);
    let id = db
        .grant_paths(
            &host,
            "canon_text",
            Verb::Read,
            Scope::Branch,
            base,
            &["profile.name"],
        )
        .unwrap();
    let valid = raw_fields(&path, "canon_text");
    let swapped = format!(
        r#"{{"paths":[["profile","name"]],"format":"{}"}}"#,
        FIELD_PATHS_FORMAT
    );
    let padded_leading = format!(" {valid}");
    let padded_trailing = format!("{valid}\n");
    for (tag, malformed) in [
        ("swapped", swapped),
        ("leading", padded_leading),
        ("trailing", padded_trailing),
    ] {
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE grants SET fields=?1 WHERE id=?2",
                rusqlite::params![malformed, id],
            )
            .unwrap();
        }
        let g = db.grants_of("canon_text");
        assert!(
            matches!(g, Err(Error::Invalid)),
            "noncanonical v2 {tag} must fail grants_of closed"
        );
        let s = db.select_as(&victim, "SELECT body FROM items", &[]);
        assert!(
            matches!(s, Err(Error::Invalid)),
            "noncanonical v2 {tag} must fail select_as closed"
        );
        let text = format!("{g:?} {s:?}");
        assert!(!text.contains("ada@secret") && !text.contains("bob@secret"));
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "UPDATE grants SET fields=?1 WHERE id=?2",
            rusqlite::params![valid, id],
        )
        .unwrap();
    }
    let rows = db
        .select_as(&victim, "SELECT body FROM items ORDER BY cp,pos", &[])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(item(&rows[0][0]), json!({"profile": {"name": "Ada"}}));
    drop(db);
    cleanup(&path);
}
