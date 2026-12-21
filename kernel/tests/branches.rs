use hyperreactor_kernel::{
    Decision, Kernel, Rights, entries::Builtin, inference::Protocol, prompt::*, timing::Window,
    tools::Status, triggers::*,
};
use serde_json::json;
use std::sync::Arc;

fn rule() -> Trigger {
    Trigger {
        target: Target::Llm,
        source: Source::External,
        policy: None,
        max_fires: 10.try_into().unwrap(),
        expires_us: 10_000,
    }
}

#[test]
fn concurrent_children_keep_dispatch_parent_and_rewind() {
    let mut k = Kernel::new(1);
    let mut w = Window::new(4);
    let h = k.register_trigger(0, Rights::ALL, rule()).unwrap();
    let root = CachePoint::committed(
        vec![json!({"role":"system","content":"root"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    assert!(k.bind_prompt(h, root.clone(), vec![]));
    let mut a = k.trigger(h, Event::External, 0, || true).unwrap();
    assert!(k.commit_branch(&mut a, vec![json!("premature")]).is_none());
    let a = k.open_stream(a, 0).unwrap();
    let b = k.trigger(h, Event::External, 1, || true).unwrap();
    let b = k.open_stream(b, 1).unwrap();
    k.close_stream(b, 2).unwrap();
    let mut b = k.collect_stream(b, &mut w).unwrap().unwrap();
    let pb = k
        .commit_branch(&mut b, vec![json!({"role":"assistant","content":"B"})])
        .unwrap();
    assert!(k.commit_branch(&mut b, vec![json!("duplicate")]).is_none());
    assert!(k.retarget_prompt(h, pb.clone()));
    k.finish(b, Decision::Renew);
    k.close_stream(a, 3).unwrap();
    let mut a = k.collect_stream(a, &mut w).unwrap().unwrap();
    let pa = k
        .commit_branch(&mut a, vec![json!({"role":"assistant","content":"A"})])
        .unwrap();
    for p in [pa, pb] {
        assert!(Arc::ptr_eq(p.parent().unwrap(), &root));
        assert_eq!(p.items().count(), 2);
    }
    k.finish(a, Decision::Renew);
    let c = k.trigger(h, Event::External, 4, || true).unwrap();
    assert!(k.retarget_prompt(h, root));
    let d = k.trigger(h, Event::External, 5, || true).unwrap();
    let body = |t| k.responses_request(t, 5, w.snapshot(), |_| None).unwrap();
    assert_eq!(body(&c)["input"][1]["content"], "B");
    assert_eq!(body(&d)["input"].as_array().unwrap().len(), 1);
    k.fail(c);
    k.fail(d);
}

#[test]
fn abort_keeps_device_ack_outside_history_for_authorized_text_feed() {
    let mut k = Kernel::new(2);
    k.set_receipt_limit(1);
    let h = k.register_trigger(0, Rights::ALL, rule()).unwrap();
    let other = k.register_trigger(1, Rights::ALL, rule()).unwrap();
    let root = CachePoint::committed(vec![], vec![], Protocol::Functions).unwrap();
    let feed = Feed {
        id: 7,
        kind: Kind::Text,
        pre_roll_us: 10,
    };
    assert!(k.bind_prompt(
        h,
        root.clone(),
        vec![
            Block::Feed(feed),
            Block::Tools(vec![Offer::Direct(Builtin::Click)])
        ]
    ));
    let t = k.trigger(h, Event::External, 0, || true).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.tool_chunk(s, 1, br#"{"action":{"click":{"x":1,"y":2}}}"#, true, 1)
        .unwrap();
    let job = k.next_job(1).unwrap().unwrap();
    k.abort_stream(s, 2).unwrap();
    k.job_done(job.ticket, true, 3).unwrap();
    let mut w = Window::new(2);
    assert!(k.collect_stream(s, &mut w).unwrap().is_none());
    assert_eq!(root.items().count(), 0);
    assert_eq!(k.receipts(other, 0, 10).count(), 0);
    assert_eq!(k.receipts(h, 4, 10).count(), 0);
    let t = k.trigger(h, Event::External, 10, || true).unwrap();
    let body = k
        .responses_request(&t, 10, w.snapshot(), |f| {
            assert_eq!(f, feed);
            let e = k.receipts(h, 10 - f.pre_roll_us, 10).next_back()?;
            // The stream was aborted, but the device acknowledged/applied
            // this dispatched click. Its terminal receipt status is Success;
            // the abort only cancelled the round and any unsubmitted work.
            assert_eq!(e.status, Status::Success);
            assert!(e.reported_success);
            Some(Sample::Text(format!(
                "{} ack={} state={:?}",
                e.method.name(),
                e.reported_success,
                e.status
            )))
        })
        .unwrap();
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "click ack=true state=Success"
    );
    k.fail(t);
}

#[test]
fn revoke_commit_after_collection_and_bound_receipt_retention() {
    use hyperreactor_kernel::tools::Action;
    let mut k = Kernel::new(2);
    let h = k.register_trigger(0, Rights::ALL, rule()).unwrap();
    let root = CachePoint::committed(vec![], vec![], Protocol::Functions).unwrap();
    assert!(k.bind_prompt(h, root, vec![]));
    let t = k.trigger(h, Event::External, 0, || true).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.close_stream(s, 1).unwrap();
    let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    assert!(k.revoke(None, h, Rights::COMMIT, |_, _, _| true));
    assert!(
        k.commit_branch(&mut t, vec![json!("after revoke")])
            .is_none()
    );
    k.finish(t, Decision::Renew);
    let l = k.register(1, Rights::ALL).unwrap();
    k.set_receipt_limit(1);
    for now in [10, 20] {
        let s = k
            .local_signal(l, Action::Click { x: 1, y: 1 }, now)
            .unwrap();
        let job = k.next_job(now).unwrap().unwrap();
        k.job_done(job.ticket, true, now).unwrap();
        k.collect_local(s).unwrap();
    }
    assert_eq!(
        k.receipts(l, 0, 20).map(|r| r.at_us).collect::<Vec<_>>(),
        [20]
    );
    k.set_receipt_limit(0);
    assert_eq!(k.receipts(l, 0, 20).count(), 0);
}
