#![cfg(feature = "sqlite")]
use hyperreactor_kernel::{history::{Archive, Op}, inference::Protocol, prompt::CachePoint};
use serde_json::{Value, json};
use std::sync::Arc;
fn point(delta: Vec<Value>) -> Arc<CachePoint> {
    CachePoint::committed(delta, vec![json!({"type":"function","name":"demo"})], Protocol::Functions).unwrap()
}
fn fresh_path(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("phase9fix-{}-{}-{}.sqlite", tag, std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
}
fn payload_count(path: &std::path::Path) -> i64 {
    rusqlite::Connection::open(path).unwrap().query_row("SELECT count(*) FROM payloads", [], |r| r.get(0)).unwrap()
}
fn segment_payloads(path: &std::path::Path, cp: i64) -> Vec<i64> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut stmt = conn.prepare("SELECT payload FROM segments WHERE cp=? ORDER BY pos").unwrap();
    stmt.query_map([cp], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect()
}
fn raw_body(path: &std::path::Path, payload: i64) -> String {
    rusqlite::Connection::open(path).unwrap().query_row("SELECT body FROM payloads WHERE id=?", [payload], |r| r.get(0)).unwrap()
}
fn cp_body(path: &std::path::Path, cp: i64) -> String { raw_body(path, segment_payloads(path, cp)[0]) }
fn items_serialized(archive: &Archive, id: i64) -> Vec<String> {
    archive.load(id).unwrap().items().map(|v| v.to_string()).collect()
}
fn cleanup(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm"] { let _ = std::fs::remove_file(format!("{}{suffix}", path.display())); }
}
fn parse(s: &str) -> Value { serde_json::from_str(s).unwrap() }
#[test]
fn nested_signed_zero_both_directions_preserve_raw_db_and_loaded_signs() {
    let path = fresh_path("signed");
    let plus = parse(r#"{"role":"user","content":[{"type":"input_text","text":"sign"}],"nested":{"temperature":0.0,"values":[0.0,1,1.0,"x",true,null]}}"#);
    let minus = parse(r#"{"role":"user","content":[{"type":"input_text","text":"sign"}],"nested":{"temperature":-0.0,"values":[-0.0,1,1.0,"x",true,null]}}"#);
    assert_eq!(plus, minus, "serde Value Eq aliases signed zero; test needs serialization-exact memo");
    assert_ne!(plus.to_string(), minus.to_string());
    assert!(plus.to_string().contains(r#""temperature":0.0"#));
    assert!(minus.to_string().contains(r#""temperature":-0.0"#));
    let mut archive = Archive::open(&path).unwrap();
    let p_plus = point(vec![plus.clone()]); let ip = archive.save(&p_plus).unwrap();
    let n_plus = payload_count(&path); let pay_plus = segment_payloads(&path, ip)[0];
    let raw_plus = cp_body(&path, ip);
    assert!(raw_plus.contains(r#""temperature":0.0"#) && raw_plus.contains(r#""values":[0.0,1,1.0"#));
    assert!(!raw_plus.contains("-0.0"));
    assert_eq!(items_serialized(&archive, ip), vec![plus.to_string()]);
    // +0 -> -0: old Value Eq would hit +0 payload id and persist wrong sign.
    let p_minus = point(vec![minus.clone()]); let im = archive.save(&p_minus).unwrap();
    assert_eq!(payload_count(&path), n_plus + 1, "-0.0 must add an exactly distinct payload row");
    let pay_minus = segment_payloads(&path, im)[0]; assert_ne!(pay_minus, pay_plus);
    let raw_minus = cp_body(&path, im);
    assert!(raw_minus.contains(r#""temperature":-0.0"#) && raw_minus.contains(r#""values":[-0.0,1,1.0"#));
    assert_eq!(items_serialized(&archive, im), vec![minus.to_string()]);
    // -0 -> +0 again (A-B-A) must reuse the original +0 row, not the memo or -0 row.
    let p_plus2 = point(vec![plus.clone()]); let ip2 = archive.save(&p_plus2).unwrap();
    assert_eq!(payload_count(&path), n_plus + 1);
    assert_eq!(segment_payloads(&path, ip2), vec![pay_plus]);
    assert!(cp_body(&path, ip2).contains(r#""temperature":0.0"#));
    assert_eq!(items_serialized(&archive, ip2), vec![plus.to_string()]);
    let p_minus2 = point(vec![minus.clone()]); let im2 = archive.save(&p_minus2).unwrap();
    assert_eq!(payload_count(&path), n_plus + 1);
    assert_eq!(segment_payloads(&path, im2), vec![pay_minus]);
    assert!(cp_body(&path, im2).contains(r#""temperature":-0.0"#));
    drop(archive);
    let reopened = Archive::open(&path).unwrap();
    assert_eq!(items_serialized(&reopened, ip).last().unwrap(), &plus.to_string());
    assert_eq!(items_serialized(&reopened, im).last().unwrap(), &minus.to_string());
    assert_eq!(raw_body(&path, pay_plus), plus.to_string());
    assert_eq!(raw_body(&path, pay_minus), minus.to_string());
    drop(reopened); cleanup(&path);
}
#[test]
fn number_forms_strings_bools_null_arrays_and_nested_objects_do_not_alias() {
    let path = fresh_path("forms");
    let mut archive = Archive::open(&path).unwrap();
    let forms = ["1", "1.0", "-0.0", "0.0", r#""1""#, "true", "false", "null", "[1,2]", "[2,1]", r#"{"a":1,"b":[1.0,true]}"#];
    let mut count = 0i64; let mut first_one = 0i64;
    for (i, text) in forms.iter().enumerate() {
        let value = parse(text);
        let p = point(vec![value.clone()]); let id = archive.save(&p).unwrap();
        count += 1;
        let expected = 1 + count; // one shared catalog payload plus i distinct delta payloads
        assert_eq!(payload_count(&path), expected, "distinct serialization {text} must not be aliased");
        let pay = segment_payloads(&path, id)[0];
        assert_eq!(raw_body(&path, pay), value.to_string(), "raw payload text must match {text}");
        assert_eq!(items_serialized(&archive, id), vec![value.to_string()]);
        if i == 0 { first_one = pay; }
    }
    // Reuse each exact spelling, starting with integer 1 after a different object.
    let p_one = point(vec![parse("1")]); let id = archive.save(&p_one).unwrap();
    assert_eq!(payload_count(&path), 1 + count);
    assert_eq!(segment_payloads(&path, id), vec![first_one]);
    assert_eq!(raw_body(&path, first_one), "1");
    cleanup(&path);
}
#[test]
fn multi_item_aba_reopen_rollback_fault_and_other_caller_stay_exact() {
    let path = fresh_path("flow");
    let a1 = json!({"role":"user","content":[{"type":"input_text","text":"A alpha"}]});
    let a2 = parse(r#"{"role":"assistant","content":[{"type":"input_text","text":"A two"}],"meta":{"n":-0.0,"v":[1,1.0]}}"#);
    let b = json!({"role":"user","content":[{"type":"input_text","text":"B only"}]});
    let mut archive = Archive::open(&path).unwrap();
    let pa = point(vec![a1.clone(), a2.clone()]); let ia = archive.save(&pa).unwrap();
    let after_a = payload_count(&path); let pays_a = segment_payloads(&path, ia);
    assert_eq!(pays_a.len(), 2);
    let pb = point(vec![b.clone()]); let ib = archive.save(&pb).unwrap();
    let after_b = payload_count(&path); assert!(after_b > after_a);
    let pa2 = point(vec![a1.clone(), a2.clone()]); let ia2 = archive.save(&pa2).unwrap();
    assert_eq!(payload_count(&path), after_b, "A-B-A must not add duplicate rows");
    assert_eq!(segment_payloads(&path, ia2), pays_a);
    assert_eq!(items_serialized(&archive, ia2), vec![a1.to_string(), a2.to_string()]);
    assert_eq!(items_serialized(&archive, ib), vec![b.to_string()]);
    drop(archive);
    let mut archive = Archive::open(&path).unwrap();
    let pa3 = point(vec![a1.clone(), a2.clone()]); let ia3 = archive.save(&pa3).unwrap();
    assert_eq!(payload_count(&path), after_b, "fresh memo after reopen must still use DB lookup and add no rows");
    assert_eq!(segment_payloads(&path, ia3), pays_a);
    assert_eq!(items_serialized(&archive, ia3), vec![a1.to_string(), a2.to_string()]);
    // Rollback after one new item already entered the transaction-local memo.
    let before_fault = payload_count(&path);
    let c = "C_ROLLBACK_MARK".repeat(4_096); // ~64KiB, fits in budget below
    let d = "D_ROLLBACK_MARK".repeat(65_536); // ~1MiB, exceeds budget
    let pages: i64 = rusqlite::Connection::open(&path).unwrap().query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
    archive.limit_pages((pages + 32) as u32).unwrap();
    let pc = point(vec![json!({"role":"user","content":c}), json!({"role":"user","content":d})]);
    assert!(archive.save(&pc).is_err(), "second item must exceed capping page budget and roll back first item");
    assert_eq!(payload_count(&path), before_fault, "failed transaction must leave no C/D payload rows");
    let leaked: i64 = rusqlite::Connection::open(&path).unwrap().query_row("SELECT count(*) FROM payloads WHERE body LIKE '%ROLLBACK_MARK%'", [], |r| r.get(0)).unwrap();
    assert_eq!(leaked, 0);
    archive.limit_pages(1_000_000).unwrap();
    let pa4 = point(vec![a1.clone(), a2.clone()]); let ia4 = archive.save(&pa4).unwrap();
    assert_eq!(payload_count(&path), before_fault, "old committed memo must remain valid after rollback");
    assert_eq!(segment_payloads(&path, ia4), pays_a);
    assert_eq!(items_serialized(&archive, ia4), vec![a1.to_string(), a2.to_string()]);
    // Other caller: edit_field still uses original segment() (no memo) and must not disturb it.
    let pe = point(vec![json!({"role":"assistant","content":"hello world"})]);
    let ie = archive.save(&pe).unwrap(); let before_edit = payload_count(&path);
    let child = archive.edit_field(ie, 0, None, &[Op::Edit(5, " there".into())]).unwrap();
    assert!(payload_count(&path) > before_edit);
    let child_ser = items_serialized(&archive, child);
    assert!(child_ser[0].contains(" there world"), "edited child uses original segment path: {child_ser:?}");
    let before_reuse = payload_count(&path);
    let pe2 = point(vec![json!({"role":"assistant","content":"hello world"})]); let ie2 = archive.save(&pe2).unwrap();
    assert_eq!(payload_count(&path), before_reuse, "memo for original payload remains reusable after other caller");
    assert!(!items_serialized(&archive, ie2)[0].contains(" there world"));
    assert!(items_serialized(&archive, child)[0].contains(" there world"));
    drop(archive); cleanup(&path);
}
