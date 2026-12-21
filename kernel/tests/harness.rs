use hyperreactor_kernel::{
    Handle, Kernel, Outcome, Rights, Ring,
    admission::Limits,
    harness::{Error, Harness, schema},
    inference::Protocol,
    prompt::{Block, CachePoint},
    timing::Window,
    triggers::*,
};
use serde_json::json;

fn fixture() -> (Harness, [Handle; 3]) {
    let mut k = Kernel::with_limits(
        6,
        Limits {
            base_rpm: 100,
            hard_rpm: 100,
            concurrency: 8,
            voice_rpm: 0,
            voice_slots: 0,
        },
    )
    .unwrap();
    let cp = CachePoint::committed(
        vec![json!({"role":"system","content":"root"})],
        vec![schema()],
        Protocol::Functions,
    )
    .unwrap();
    let hs = std::array::from_fn(|i| {
        let h = k
            .register_in_ring(
                if i == 0 {
                    Ring::System
                } else {
                    Ring::Supervisor
                },
                i,
                Rights::ALL,
                Trigger {
                    target: Target::Llm,
                    source: if i == 0 {
                        Source::Periodic {
                            first_us: 0,
                            period_us: 2_000_000.try_into().unwrap(),
                        }
                    } else {
                        Source::External
                    },
                    policy: None,
                    max_fires: 100.try_into().unwrap(),
                    expires_us: 100_000_000,
                },
            )
            .unwrap();
        assert!(k.bind_prompt(h, cp.clone(), vec![Block::Text("abc".into())]));
        h
    });
    for &h in &hs[1..] {
        assert!(k.enable_management(h, true));
    }
    (Harness::new(k), hs)
}
#[test]
fn native_control_and_scheduler_round_trip() {
    let (mut r, [a, _, _]) = fixture();
    for op in ["get", "new", "copy"] {
        r.allow(a, a, op).unwrap()
    }
    assert_eq!(r.deadline(), Some(0));
    let t = r.ready(0, |_| true).unwrap().pop().unwrap();
    let mut w = Window::new(2);
    let body = r
        .kernel()
        .responses_request(&t, 0, w.snapshot(), |_| None)
        .unwrap();
    assert_eq!(body["tools"][0]["name"], "tg");
    let s = r.kernel_mut().open_stream(t, 0).unwrap();
    r.kernel_mut().close_stream(s, 10).unwrap();
    let mut t = r.kernel_mut().collect_stream(s, &mut w).unwrap().unwrap();
    let call = json!({"cmd":r#"copy T1 {"ms":1000}"#}).to_string();
    assert_eq!(r.tg_call(&mut t, &call, 10).unwrap(), "T4");
    assert_eq!(r.tg(&mut t, "get T4", 10).unwrap()["text"], "abc");
    assert_eq!(
        r.tg(&mut t, r#"set T4 {"text":"bad","ms":100}"#, 10),
        Err(Error::Capacity)
    );
    assert_eq!(r.tg(&mut t, "get T4", 10).unwrap()["text"], "abc");
    r.tg(&mut t, r#"set T4 {"text":"next"}"#, 10).unwrap();
    r.tg(&mut t, "T1+", 10).unwrap();
    assert_eq!(r.finish(t), Outcome::Continued);
    assert_eq!(r.deadline(), Some(1_000_010));
    let t = r.ready(1_000_010, |_| true).unwrap().pop().unwrap();
    assert!(!r.kernel().permits(t.source(), Rights::HID));
    let body = r
        .kernel()
        .responses_request(&t, 1_000_010, w.snapshot(), |_| None)
        .unwrap();
    assert_eq!(body["input"][1]["content"][0]["text"], "next");
    assert_eq!(r.finish(t), Outcome::ScheduleGrace);
    let mut g = r.ready(1_000_011, |_| true).unwrap().pop().unwrap();
    r.tg(&mut g, "+", 1_000_011).unwrap();
    assert_eq!(r.finish(g), Outcome::Continued);
}
#[test]
fn delegate_and_revoke_chain_and_reject_mixed_patch() {
    let (mut r, [a, b, c]) = fixture();
    r.allow(a, c, "@@text").unwrap();
    assert_eq!(r.allow(b, a, "get"), Err(Error::Denied));
    let mut x = r.ready(0, |_| true).unwrap().pop().unwrap();
    let mut y = r
        .kernel_mut()
        .trigger(b, Event::External, 0, || true)
        .unwrap();
    let mut z = r
        .kernel_mut()
        .trigger(c, Event::External, 0, || true)
        .unwrap();
    assert_eq!(
        r.tg(&mut x, "list", 0).unwrap().as_array().unwrap().len(),
        2
    );
    assert_eq!(r.tg(&mut x, "get T3", 0), Err(Error::Denied));
    r.tg(&mut x, "grant T2 T3 @text", 0).unwrap();
    r.tg(&mut y, "grant T3 T3 text", 0).unwrap();
    let edit = r#"set T3 {"text":"ok"}"#;
    assert_eq!(r.tg(&mut y, edit, 0), Err(Error::Denied));
    r.tg(&mut z, edit, 0).unwrap();
    assert_eq!(
        r.tg(&mut z, r#"set T3 {"text":"bad","effort":"high"}"#, 0),
        Err(Error::Denied)
    );
    r.tg(&mut x, "revoke T2 T3 @text", 0).unwrap();
    assert_eq!(r.tg(&mut z, edit, 0), Err(Error::Denied));
    assert_eq!(r.tg(&mut z, "T2+", 0), Err(Error::Denied));
    for t in [x, y, z] {
        r.kernel_mut().fail(t)
    }
}
#[test]
fn paused_still_reserved_deleted_id_never_retargets() {
    let (mut r, [a, _, _]) = fixture();
    r.allow(a, a, "new").unwrap();
    let mut t = r.ready(0, |_| true).unwrap().pop().unwrap();
    let new = r#"new T1 {"ms":1000,"text":"test"}"#;
    assert_eq!(r.tg(&mut t, new, 0).unwrap(), "T4");
    r.tg(&mut t, "pause T4", 0).unwrap();
    assert!(r.ready(1_000_000, |_| true).unwrap().is_empty());
    assert_eq!(r.tg(&mut t, new, 1_000_000), Err(Error::Capacity));
    r.tg(&mut t, "resume T4", 1_000_000).unwrap();
    let child = r.ready(1_000_000, |_| true).unwrap().pop().unwrap();
    r.tg(&mut t, "delete T4", 1_000_000).unwrap();
    assert_eq!(r.finish(child), Outcome::Stopped);
    assert_eq!(r.tg(&mut t, new, 1_000_000).unwrap(), "T4.2");
    assert_eq!(r.tg(&mut t, "delete T4", 1_000_000), Err(Error::Denied));
    r.kernel_mut().fail(t);
}

#[test]
fn base_is_dispatch_snapshot_self_waits_for_parent_commit() {
    let (mut r, [h, _, _]) = fixture();
    r.allow(h, h, "new").unwrap();
    let mut t = r.ready(0, |_| true).unwrap().pop().unwrap();
    let other = CachePoint::committed(
        vec![json!({"role":"system","content":"other"})],
        vec![schema()],
        Protocol::Functions,
    )
    .unwrap();
    assert!(r.kernel_mut().retarget_prompt(h, other));
    r.tg(&mut t, r#"new base {"ms":2000,"text":"parallel"}"#, 1)
        .unwrap();
    r.tg(&mut t, r#"new self {"ms":2000,"text":"next"}"#, 1)
        .unwrap();
    let mut w = Window::new(3);
    let stream = r.kernel_mut().open_stream(t, 2).unwrap();
    let mut ready = r.ready(2_000_001, |_| true).unwrap();
    assert_eq!(ready.len(), 2);
    let base = ready.pop().unwrap();
    let req = r
        .kernel()
        .responses_request(&base, 2_000_001, w.snapshot(), |_| None)
        .unwrap();
    assert_eq!(req["input"][0]["content"], "root");
    assert_eq!(req["input"][1]["content"][0]["text"], "parallel");
    r.kernel_mut().fail(base);
    r.kernel_mut().fail(ready.pop().unwrap());
    r.kernel_mut().close_stream(stream, 2_000_002).unwrap();
    let mut t = r
        .kernel_mut()
        .collect_stream(stream, &mut w)
        .unwrap()
        .unwrap();
    r.kernel_mut()
        .commit_branch(
            &mut t,
            vec![json!({"role":"assistant","content":"committed"})],
        )
        .unwrap();
    r.kernel_mut().fail(t);
    let next = r.ready(2_000_003, |_| true).unwrap().pop().unwrap();
    let req = r
        .kernel()
        .responses_request(&next, 2_000_003, w.snapshot(), |_| None)
        .unwrap();
    assert_eq!(req["input"][1]["content"], "committed");
    assert_eq!(req["input"][2]["content"][0]["text"], "next");
    r.kernel_mut().fail(next);
}
#[test]
fn failed_self_releases_reservation_and_grants_cannot_override_ring() {
    let (mut r, [a, b, _]) = fixture();
    r.allow(a, a, "new").unwrap();
    let mut t = r.ready(0, |_| true).unwrap().pop().unwrap();
    r.tg(&mut t, r#"new self {"ms":1000}"#, 0).unwrap();
    r.kernel_mut().fail(t);
    assert_eq!(r.deadline(), Some(2_000_000));
    let mut t = r.ready(2_000_000, |_| true).unwrap().pop().unwrap();
    r.tg(&mut t, r#"new base {"ms":1000,"text":"quick"}"#, 2_000_000)
        .unwrap();
    let mut quick = r.ready(3_000_000, |_| true).unwrap().pop().unwrap();
    assert!(!r.kernel_mut().enable_management(quick.source(), true));
    r.allow(quick.source(), quick.source(), "new").unwrap();
    assert_eq!(r.tg(&mut quick, "list", 3_000_000), Err(Error::Denied));
    let req = r
        .kernel()
        .responses_request(&quick, 3_000_000, Window::new(1).snapshot(), |_| None)
        .unwrap();
    assert_eq!(
        req["tools"][0]["parameters"]["properties"]["cmd"]["enum"],
        json!(["+"])
    );
    r.tg_call(&mut quick, r#"{"cmd":"+"}"#, 3_000_000).unwrap();
    r.finish(quick);
    assert!(r.kernel_mut().enable_management(b, false));
    let mut before = r
        .kernel_mut()
        .trigger(b, Event::External, 3_000_000, || true)
        .unwrap();
    assert!(r.kernel_mut().enable_management(b, true));
    let mut after = r
        .kernel_mut()
        .trigger(b, Event::External, 3_000_000, || true)
        .unwrap();
    assert_eq!(r.tg(&mut before, "list", 3_000_000), Err(Error::Denied));
    assert!(r.tg(&mut after, "list", 3_000_000).is_ok());
    for x in [before, after, t] {
        r.kernel_mut().fail(x)
    }
}
