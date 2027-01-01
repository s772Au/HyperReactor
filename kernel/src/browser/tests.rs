use super::*;

fn make(extra: Vec<Value>) -> Runtime {
    let mut routes = vec![json!({"kind":"event","ring":1,"follow":true})];
    routes.extend(extra);
    let routes = routes
        .into_iter()
        .map(|mut v| {
            v["frames"] = json!(2);
            v["pre_ms"] = json!(800);
            v["ttl_ms"] = json!(30000);
            v["effort"] = json!("low");
            if v["follow"].is_null() {
                v["follow"] = json!(false)
            }
            serde_json::from_value(v).unwrap()
        })
        .collect();
    Runtime::new(
        6,
        24,
        routes,
        vec![
            json!({"role":"system","content":"core"}),
            json!({"role":"user","content":"task"}),
        ],
        (None, None, None),
    )
    .unwrap()
}
fn start(r: &mut Runtime, id: u64, lane: usize, time: u64) -> Value {
    r.begin(
        id,
        lane,
        false,
        "{}".into(),
        vec![format!("frame:{id}")],
        time,
    )
    .unwrap()
}
fn finish(r: &mut Runtime, id: u64, time: u64) -> Value {
    r.end(id, format!("reply-{id}"), true, (Some(3), None, 7), time)
        .unwrap()
}

#[test]
fn staged_child_snapshot_policy_and_retired_generation() {
    let mut r = make(vec![]);
    start(&mut r, 1, 0, 1);
    assert_eq!(
        r.manage(
            1,
            r#"new self {"text":"child","ms":10,"frames":3,"pre_ms":600}"#,
            2
        ),
        Some(json!("T2"))
    );
    assert_eq!(r.routes(3)[1]["enabled"], false);
    assert!(r.manage(1, "+", 4).is_some());
    finish(&mut r, 1, 5);
    let rows = r.routes(6);
    assert_eq!(rows[1]["enabled"], true);
    assert_eq!(rows[1]["frames"], 3);
    let req = start(&mut r, 2, 1, 10003);
    assert_eq!(req["input"][3]["content"], "reply-1");
    assert!(r.manage(2, "list", 10004).is_none());
    start(&mut r, 3, 0, 10005);
    assert!(r.manage(3, "delete T2", 10006).is_some());
    assert_eq!(finish(&mut r, 2, 10007)["outcome"], "Failed");
    let replacement = r.manage(3, r#"new base {"ms":20}"#, 10008).unwrap();
    assert_ne!(replacement, "T2");
    assert!(r.manage(3, "pause T2", 10009).is_none());
    assert_eq!(r.routes(10010)[1]["enabled"], false);
}
#[test]
fn grants_macro_revoke_and_signal() {
    let mut r = make(vec![
        json!({"kind":"event","ring":1}),
        json!({"kind":"signal","ring":2,"source":0}),
    ]);
    start(&mut r, 1, 0, 1);
    start(&mut r, 2, 1, 2);
    assert!(
        r.define(2, "T3", "A".into(), vec![json!({"look":true})])
            .is_none()
    );
    r.manage(1, "grant T2 T3 macro", 3).unwrap();
    r.define(2, "T3", "A".into(), vec![json!({"look":true})])
        .unwrap();
    assert_eq!(r.emit(1, "T3", "only here".into(), 4), Some(json!(2)));
    let req = start(&mut r, 3, 2, 5);
    assert!(req.to_string().contains("only here"));
    assert!(r.expand(3, "A".into()).is_some());
    r.manage(1, "revoke T2 T3 macro", 6).unwrap();
    assert!(r.expand(3, "A".into()).is_none());
}
#[test]
fn sql_visibility_and_non_destructive_edit() {
    let mut r = make(vec![
        json!({"kind":"query","ring":2,"source":0,"query":"SELECT count(*) FROM items"}),
    ]);
    start(&mut r, 1, 0, 1);
    r.manage(1, "+", 2).unwrap();
    assert_eq!(finish(&mut r, 1, 3)["changed"], json!([1]));
    assert_eq!(r.routes(4)[1]["changed"], true);
    let q = start(&mut r, 2, 1, 5);
    assert!(q.to_string().contains("[[2]]"));
    assert!(r.query(2, "SELECT * FROM items").is_none());
    assert_eq!(r.routes(6)[1]["changed"], false);
    start(&mut r, 3, 0, 7);
    assert!(r.query(3, "DELETE FROM items").is_none());
    assert_eq!(r.query(3, "SELECT count(*) FROM items"), Some(json!([[4]])));
    assert!(r.edit(3, &[Op::Delete(2)]).is_none());
    r.edit(3, &[Op::Keep(2), Op::Edit(2, "summary".into())])
        .unwrap();
    r.manage(3, "+", 8).unwrap();
    finish(&mut r, 3, 9);
    let req = start(&mut r, 4, 0, 10);
    assert_eq!(req["input"][2]["content"], "summary");
    assert!(!req.to_string().contains("reply-1"));
}

#[test]
fn track_pair_with_far_scroll_offset_does_not_overflow_region_math() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const W: usize = 1280;
    const H: usize = 25;
    let mut raw = vec![0u8; W * H * 3];
    let mut state = 0x1234_5678u32;
    for byte in &mut raw {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (state >> 24) as u8;
    }
    let mut jpeg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpeg, 90)
        .encode(&raw, W as u16, H as u16, jpeg_encoder::ColorType::Rgb)
        .unwrap();
    let image = STANDARD.encode(jpeg);
    // clip x + w - 1 == i32::MAX: a valid Roi whose exclusive right edge is
    // i32::MAX + 1. The 385px region around the verified center must not wrap.
    let pair: visual::Pair = serde_json::from_value(json!({
        "clip": [2_147_482_368i64, 0, W, H],
        "center": [2_147_483_635i64, 12],
        "previous": image.clone(),
        "current": image,
        "gap_us": 0,
        "age_us": 0,
        "method": "last_position"
    }))
    .unwrap();
    let runtime = make(vec![]);
    let owner = runtime.lanes[0].source;
    assert!(pair.select(owner, 10_000, None).is_some());
}

#[test]
fn signal_begin_coerces_non_object_json_context_without_panicking() {
    for (idx, bad_ctx) in ["null", "[]", "123", "true", "\"text\"", "{bad"].into_iter().enumerate() {
        let mut r = make(vec![json!({"kind": "signal", "ring": 2, "source": 0})]);
        start(&mut r, 1, 0, 1);
        assert_eq!(r.emit(1, "T2", "hello".into(), 2), Some(json!(1)));
        let req = r
            .begin(
                10 + idx as u64,
                1,
                false,
                bad_ctx.to_owned(),
                vec![format!("frame:{}", 10 + idx)],
                3,
            )
            .expect("non-object JSON context must coerce to object instead of panicking");
        assert!(req.to_string().contains("hello"), "context={bad_ctx}");
        let end = finish(&mut r, 10 + idx as u64, 4);
        assert_eq!(end["outcome"], "Continued", "context={bad_ctx}");
    }
}

#[test]
fn end_reports_failed_and_releases_turn_when_recipe_is_missing() {
    let mut r = make(vec![]);
    start(&mut r, 1, 0, 1);
    let flight = r.active.get_mut(&1).unwrap();
    flight.turn.recipe = None;
    let source = flight.turn.source();
    let end = finish(&mut r, 1, 2);
    assert_eq!(end["outcome"], "Failed");
    assert_eq!(r.hr.kernel_mut().lookup(source).unwrap().active, 0, "turn slot must be released");
}

#[test]
fn collect_failure_aborts_busy_stream_and_releases_turn() {
    let mut kernel = Kernel::new(1);
    let source = kernel.register(0, Rights::ALL).unwrap();
    let turn = kernel.dispatch(source).unwrap();
    let stream = kernel.open_stream(turn, 0).unwrap();
    kernel
        .tool_chunk(
            stream,
            1,
            br#"{"action":{"click":{"x":1,"y":2}}}"#,
            true,
            1,
        )
        .unwrap();
    kernel.close_stream(stream, 2).unwrap();
    let mut stats = Window::new(1);
    assert!(collect_stream_or_abort(&mut kernel, stream, 2, &mut stats).is_none());
    assert!(kernel.collect_stream(stream, &mut stats).is_err());
    assert_eq!(kernel.lookup(source).unwrap().active, 0, "failed collection must release the turn");
}

#[test]
fn collect_failure_abandons_running_stream_and_ignores_late_ack() {
    let mut kernel = Kernel::new(1);
    let source = kernel.register(0, Rights::ALL).unwrap();
    let turn = kernel.dispatch(source).unwrap();
    let stream = kernel.open_stream(turn, 0).unwrap();
    kernel
        .tool_chunk(stream, 1, br#"{"action":{"click":{"x":1,"y":2}}}"#, true, 1)
        .unwrap();
    kernel.close_stream(stream, 2).unwrap();
    let job = kernel.next_job(2).unwrap().expect("call is running");
    let mut stats = Window::new(1);

    assert!(collect_stream_or_abort(&mut kernel, stream, 2, &mut stats).is_none());
    assert!(matches!(
        kernel.collect_stream(stream, &mut stats),
        Err(crate::tools::Error::Unknown)
    ));
    assert_eq!(
        kernel.lookup(source).unwrap().active,
        0,
        "abandoned stream must release the turn"
    );
    assert_eq!(
        kernel.job_done(job.ticket, true, 3),
        Err(crate::tools::Error::Unknown)
    );

    let next_turn = kernel
        .dispatch(source)
        .expect("slot is reusable after abandonment");
    assert!(kernel.open_stream(next_turn, 3).is_ok());
}

