use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    inference::{Profile, Protocol},
    prompt::{Block, CachePoint, Offer},
    timing::Window,
    tools::{Action, Error, Status, Stream},
};
use serde_json::json;

fn setup() -> (Kernel, Handle, Stream) {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let profile = Profile {
        protocol: Protocol::Symbols,
        ..Default::default()
    };
    assert!(k.configure_inference(None, h, profile, |_, _, _| true));
    let core = json!({"name":"tg","type":"function"});
    let cp = CachePoint::committed(vec![], vec![core.clone()], Protocol::Symbols).unwrap();
    let a = Offer::Symbol {
        code: '1',
        action: Action::Click { x: 1, y: 2 },
        label: "click".into(),
    };
    let b = Offer::Symbol {
        code: '2',
        action: Action::Speak {
            text: "hello".into(),
        },
        label: "speak".into(),
    };
    assert!(!k.bind_prompt(
        h,
        cp.clone(),
        vec![Block::Tools(vec![a.clone(), a.clone()])]
    ));
    assert!(k.bind_prompt(h, cp, vec![Block::Tools(vec![a, b])]));
    let t = k.dispatch(h).unwrap();
    let req = k
        .responses_request(&t, 0, Window::new(1).snapshot(), |_| panic!())
        .unwrap();
    assert_eq!(req["tools"][0], core);
    assert_eq!(req["tool_choice"], "none");
    let s = k.open_stream(t, 0).unwrap();
    (k, h, s)
}
#[test]
fn first_delta_dispatches_repeats_serialize_and_replays_are_ignored() {
    let (mut k, _, s) = setup();
    assert_eq!(k.symbol_delta(s, 4, "1", 1), Ok(1));
    let a = k.next_job(1).unwrap().unwrap();
    assert_eq!(k.symbol_delta(s, 4, "1", 2), Ok(0));
    assert_eq!(k.symbol_delta(s, 7, "12+", 3), Ok(2));
    let b = k.next_job(3).unwrap().unwrap();
    assert_eq!(b.ticket.id(), 3);
    assert_eq!(k.status(s, 2), Some(Status::Waiting));
    assert!(k.next_job(3).unwrap().is_none());
    k.job_done(a.ticket, true, 4).unwrap();
    let c = k.next_job(4).unwrap().unwrap();
    assert_eq!(c.ticket.id(), 2);
    k.job_done(c.ticket, true, 5).unwrap();
    k.job_done(b.ticket, true, 6).unwrap();
    k.close_stream(s, 7).unwrap();
    let t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    assert_eq!(t.compact_decision(), Some(Decision::Renew));
    k.finish(t, Decision::Renew);
}

#[test]
fn symbols_respect_revocation_and_stream_boundaries() {
    let (mut k, h, s) = setup();
    k.symbol_delta(s, 0, "12", 1).unwrap();
    k.revoke(None, h, Rights::HID, |_, _, _| true);
    let b = k.next_job(2).unwrap().unwrap();
    assert_eq!(b.ticket.id(), 2);
    assert_eq!(k.status(s, 1), Some(Status::Denied));
    k.revoke(None, h, Rights::TTS, |_, _, _| true);
    assert!(!k.valid_job(b.ticket));
    k.job_done(b.ticket, false, 3).unwrap();
    k.close_stream(s, 4).unwrap();
    assert_eq!(k.symbol_delta(s, 5, "1", 5), Err(Error::Closed));
    let t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
    assert_eq!(t.compact_decision(), Some(Decision::Silent));
    k.finish(t, Decision::Silent);
}
#[test]
fn malformed_or_excessive_sequences_fail_closed() {
    for bad in ["1 2", "1?", "1+2", "[1,2]", "🦊", "3", &"1".repeat(129)] {
        let (mut k, _, s) = setup();
        assert!(k.symbol_delta(s, 0, bad, 1).is_err());
        assert!(k.next_job(2).unwrap().is_none());
        k.abort_stream(s, 3).unwrap();
        assert!(k.collect_stream(s, &mut Window::new(1)).unwrap().is_none());
    }
}
