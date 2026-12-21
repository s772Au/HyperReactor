use hyperreactor_kernel::{
    Decision, Kernel, Outcome, Rights,
    entries::Builtin,
    inference::{Profile, Protocol},
    prompt::*,
    timing::Window,
    tools::{Action, Error},
    triggers::*,
};
use serde_json::json;

#[test]
fn fixed_prefix_ordered_feeds_timing_and_authorized_edit() {
    let mut k = Kernel::new(2);
    let h = k
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                source: Source::Periodic {
                    first_us: 0,
                    period_us: 100_000.try_into().unwrap(),
                },
                target: Target::Llm,
                policy: None,
                expires_us: 2_000_000,
                max_fires: 6.try_into().unwrap(),
            },
        )
        .unwrap();
    let m = k.register(1, Rights::FIRE | Rights::MESSAGE).unwrap();
    let editor = k.dispatch(m).unwrap();
    let history = vec![
        json!({"role":"system","content":"stable"}),
        json!({"role":"assistant","content":"done"}),
    ];
    let core = vec![json!({"type":"function","name":"act","parameters":{"type":"object"}})];
    let cp = CachePoint::committed(history.clone(), core.clone(), Protocol::Functions).unwrap();
    let frames = Feed {
        id: 2,
        kind: Kind::Frames,
        pre_roll_us: 40_000,
    };
    let filter = Feed {
        id: 3,
        kind: Kind::Text,
        pre_roll_us: 2_000,
    };
    assert!(k.bind_prompt(
        h,
        cp.clone(),
        vec![
            Block::Feed(frames),
            Block::Text("before".into()),
            Block::Feed(filter),
            Block::Timing,
            Block::Tools(vec![Offer::Direct(Builtin::Click)])
        ]
    ));
    assert!(!k.bind_prompt(h, cp, vec![]));
    assert_eq!(
        k.feeds(h).unwrap().collect::<Vec<_>>(),
        vec![frames, filter]
    );
    let old = k.trigger(h, Event::Timer, 0, || true).unwrap();
    assert_eq!(
        k.pre_roll(h).unwrap().collect::<Vec<_>>(),
        vec![(60_000, frames), (98_000, filter)]
    );
    assert!(!k.edit_text(Some(&editor), h, 1, "no".into(), |_, _, _| false));
    assert!(!k.edit_text(Some(&editor), h, 0, "no".into(), |_, _, _| true));
    assert!(k.edit_text(Some(&editor), h, 1, "after".into(), |_, _, _| true));
    k.revoke(None, m, Rights::MESSAGE, |_, _, _| true);
    assert!(!k.edit_text(Some(&editor), h, 1, "denied".into(), |_, _, _| true));
    let mut w = Window::new(3);
    assert!(w.record_action(0, Some(80_000), Some(245_000), 350_000));
    let build = |k: &Kernel, t: &hyperreactor_kernel::Turn, now| {
        k.responses_request(t, now, w.snapshot(), |f| {
            Some(if f == frames {
                Sample::Images(vec![
                    "https://example.com/1.png".into(),
                    "https://example.com/2.png".into(),
                ])
            } else {
                Sample::Text("filtered".into())
            })
        })
        .unwrap()
    };
    let a = build(&k, &old, 0);
    let new = k.trigger(h, Event::Timer, 100_000, || true).unwrap();
    let b = build(&k, &new, 100_000);
    for body in [&a, &b] {
        assert_eq!(body["input"].as_array().unwrap()[..2], history);
        assert_eq!(body["tools"], json!(core));
        let content = &body["input"][2]["content"];
        assert_eq!(content[0]["image_url"], "https://example.com/1.png");
        assert_eq!(content[1]["image_url"], "https://example.com/2.png");
        assert_eq!(content[3]["text"], "filtered");
        assert!(
            content[4]["text"]
                .as_str()
                .unwrap()
                .contains("TTFA=245/245ms ~2/2 slots")
        );
        assert_eq!(content[5]["text"], "Actions: [click]");
    }
    assert_eq!(a["input"][2]["content"][2]["text"], "before");
    assert_eq!(b["input"][2]["content"][2]["text"], "after");
    assert!(k.revoke(None, h, Rights::VIEW, |_, _, _| true));
    assert_eq!(
        k.responses_request(&new, 100_000, w.snapshot(), |_| panic!()),
        Err(BuildError::Denied)
    );
    k.finish(old, Decision::Renew);
    k.finish(new, Decision::Renew);
    k.fail(editor);
}

#[test]
fn compact_first_action_before_renew_and_end() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let p = Profile {
        protocol: Protocol::Compact,
        ..Profile::default()
    };
    k.configure_inference(None, h, p, |_, _, _| true);
    let cp = CachePoint::committed(vec![], vec![], Protocol::Compact).unwrap();
    assert!(k.bind_prompt(
        h,
        cp,
        vec![Block::Tools(vec![Offer::Macro {
            id: 7,
            method: Builtin::Click,
            label: "go".into()
        }])]
    ));
    assert!(!k.configure_inference(None, h, Profile::default(), |_, _, _| true));
    let mut w = Window::new(2);
    let t = k.dispatch(h).unwrap();
    let request = k
        .responses_request(&t, 0, w.snapshot(), |_| panic!())
        .unwrap();
    assert!(request.get("tools").is_none());
    assert_eq!(
        request["input"][0]["content"][0]["text"],
        "Actions: [A 7=go]"
    );
    let s = k.open_stream(t, 0).unwrap();
    k.first_token(s, 1).unwrap();
    k.compact_delta(s, "A 7;", 2, |_| Some(Action::Click { x: 4, y: 5 }))
        .unwrap();
    let j = k.next_job(2).unwrap().unwrap();
    assert_eq!(k.first_action_us(s), Some(2));
    k.compact_delta(s, "R;", 3, |_| panic!()).unwrap();
    k.job_done(j.ticket, true, 4).unwrap();
    k.close_stream(s, 6).unwrap();
    let t = k.collect_stream(s, &mut w).unwrap().unwrap();
    let decision = t.compact_decision().unwrap();
    assert_eq!(decision, Decision::Renew);
    assert_eq!(k.finish(t, decision), Outcome::Continued);
    for bad in ["C 4 5;", "A 9;", "A 7;"] {
        let t = k.dispatch(h).unwrap();
        let s = k.open_stream(t, 8).unwrap();
        assert_eq!(
            k.compact_delta(s, bad, 9, |_| Some(Action::Capture)),
            Err(Error::Invalid)
        );
        k.abort_stream(s, 10).unwrap();
        assert!(k.collect_stream(s, &mut w).unwrap().is_none());
    }
}
#[test]
fn raw_audio_is_not_silently_dropped() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let cp = CachePoint::committed(vec![], vec![], Protocol::Functions).unwrap();
    assert!(k.bind_prompt(
        h,
        cp,
        vec![Block::Feed(Feed {
            id: 3,
            kind: Kind::Audio,
            pre_roll_us: 500_000
        })]
    ));
    let t = k.dispatch(h).unwrap();
    assert_eq!(
        k.responses_request(&t, 0, Window::new(2).snapshot(), |_| panic!()),
        Err(BuildError::UnsupportedAudio)
    );
    k.fail(t);
}
