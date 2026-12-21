use hyperreactor_kernel::{Decision::*, Kernel, Outcome::*, Rights};

#[test]
fn silence_blocks_only_source_and_grace_cannot_recurse() {
    let mut k = Kernel::new(2);
    let a = k.register(0, Rights::ALL).unwrap();
    let b = k.register(1, Rights::ALL).unwrap();
    let t = k.dispatch(a).unwrap();
    let late = k.dispatch(a).unwrap();
    assert_eq!(k.finish(t, Silent), ScheduleGrace);
    assert!(k.dispatch(a).is_none());
    let other = k.dispatch(b).unwrap();
    k.fail(other);
    assert_eq!(k.finish(late, Silent), Stale);
    let grace = k.dispatch_grace(a).unwrap();
    assert!(k.dispatch_grace(a).is_none());
    assert_eq!(k.finish(grace, Silent), Stopped);
    assert!(k.dispatch_grace(a).is_none());
}

#[test]
fn grace_can_renew_and_older_silence_cannot_undo_it() {
    let mut k = Kernel::new(1);
    let a = k.register(0, Rights::ALL).unwrap();
    let old = k.dispatch(a).unwrap();
    let new = k.dispatch(a).unwrap();
    assert_eq!(k.finish(new, Renew), Continued);
    assert_eq!(k.finish(old, Silent), Stale);
    let t = k.dispatch(a).unwrap();
    assert_eq!(k.finish(t, Silent), ScheduleGrace);
    let g = k.dispatch_grace(a).unwrap();
    assert_eq!(k.finish(g, Renew), Continued);
    assert!(k.dispatch(a).is_some());
}

#[test]
fn targeted_stop_checks_grant_and_reused_slot() {
    let mut k = Kernel::new(2);
    let a = k.register(0, Rights::ALL).unwrap();
    let b = k.register(1, Rights::ALL).unwrap();
    let caller = k.dispatch(a).unwrap();
    let late = k.dispatch(b).unwrap();

    assert!(!k.revoke(Some(&caller), b, Rights::FIRE, |_, _, _| false));
    assert!(
        k.revoke(Some(&caller), b, Rights::FIRE, |x, y, r| x == Some(a)
            && y == b
            && r == Rights::FIRE)
    );
    assert!(k.dispatch(b).is_none());
    assert!(k.permits(late.source(), Rights::HID));
    assert!(k.register(1, Rights::ALL).is_none());
    assert_eq!(k.finish(late, Renew), Stopped);
    let replacement = k.register(1, Rights::ALL).unwrap();
    assert!(!k.revoke(Some(&caller), b, Rights::ALL, |_, _, _| true));
    assert!(k.permits(replacement, Rights::FIRE));
    assert!(k.revoke(Some(&caller), a, Rights::FIRE, |_, _, _| true));
    assert_eq!(k.finish(caller, Silent), Stopped);
    assert!(k.dispatch_grace(a).is_none());
}

#[test]
fn mask_affects_inflight_and_future_turns_atomically() {
    let mut k = Kernel::new(1);
    let a = k.register(0, Rights::ALL).unwrap();
    let t = k.dispatch(a).unwrap();
    let mask = Rights::HID | Rights::MESSAGE;
    assert!(!k.revoke(Some(&t), a, mask, |_, _, bits| bits == Rights::HID));
    assert!(k.permits(a, mask));
    assert!(k.revoke(Some(&t), a, mask, |_, _, _| true));
    assert!(!k.permits(t.source(), Rights::HID));
    let next = k.dispatch(a).unwrap();
    assert!(!k.permits(next.source(), Rights::MESSAGE));
    assert!(k.permits(a, Rights::TTS | Rights::COMMIT));
    assert!(k.revoke(None, a, Rights::REVOKE, |_, _, _| true));
    assert!(!k.revoke(Some(&t), a, Rights::ALL, |_, _, _| true));
    assert!(k.revoke(None, a, Rights::ALL, |_, _, _| true));
    assert!(!k.permits(a, Rights::COMMIT));
    k.fail(t);
    k.fail(next);
    assert!(k.register(0, Rights::FIRE).is_some());
}

#[test]
fn revoke_during_grace_and_cross_session_isolation() {
    let mut k = Kernel::new(1);
    let mut other = Kernel::new(1);
    let a = k.register(0, Rights::ALL).unwrap();
    let b = other.register(0, Rights::ALL).unwrap();
    let t = k.dispatch(a).unwrap();
    assert!(!other.revoke(Some(&t), b, Rights::FIRE, |_, _, _| true));
    assert_eq!(k.finish(t, Silent), ScheduleGrace);
    let g = k.dispatch_grace(a).unwrap();
    assert!(k.revoke(None, a, Rights::FIRE | Rights::HID, |_, _, _| true));
    assert!(k.permits(g.source(), Rights::TTS));
    assert_eq!(k.finish(g, Renew), Stopped);
    assert!(k.dispatch(a).is_none());
}
