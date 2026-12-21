use hyperreactor_kernel::{
    Decision, Kernel, Outcome, Rights, inference::*, roi::Roi, timing::Window, tools::*,
};
use serde_json::json;

fn compact() -> Profile {
    serde_json::from_value(json!({"protocol":"compact","target_ms":200,"effort":"low"})).unwrap()
}
#[test]
fn effort_and_protocol_are_bound_to_the_turn() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let old = k.dispatch(h).unwrap();
    assert!(k.configure_inference(Some(&old), h, compact(), |_, _, _| true));
    let new = k.dispatch(h).unwrap();
    assert_eq!(old.profile().protocol, Protocol::Functions);
    let req = new.profile().request(json!("go"), vec![json!("unused")]);
    assert_eq!(req["reasoning"]["effort"], "low");
    assert_eq!(req["tools"], json!(["unused"]));
    assert_eq!(req["tool_choice"], "none");
    assert!(req.get("target_ms").is_none());
    k.revoke(None, h, Rights::INFERENCE, |_, _, _| true);
    assert!(!k.configure_inference(Some(&old), h, Profile::default(), |_, _, _| true));
    let mut w = Window::new(2);
    assert_eq!(new.profile().p95_overrun_us(w.snapshot()), None);
    w.record_action(0, Some(130000), Some(251000), 300000);
    assert_eq!(new.profile().p95_overrun_us(w.snapshot()), Some(51000));
    for effort in ["none", "low", "high", "max"] {
        let p: Profile = serde_json::from_value(json!({"effort":effort})).unwrap();
        assert_eq!(
            p.request(json!("go"), vec![])["reasoning"]["effort"],
            effort
        );
    }
    assert!(serde_json::from_value::<Profile>(json!({"target_ms":0})).is_err());
}
#[test]
fn streamed_commands_use_snapshot_coordinates_and_existing_permissions() {
    let mut k = Kernel::new(1);
    let h = k
        .register(0, Rights::FIRE | Rights::HID | Rights::TTS)
        .unwrap();
    k.configure_inference(None, h, compact(), |_, _, _| true);
    let t = k.dispatch(h).unwrap();
    let s = k.open_stream(t, 0).unwrap();
    k.bind_roi(s, Roi::new(-300, 40, 100, 50).unwrap()).unwrap();
    k.compact_delta(s, "C 10 ", 1, |_| None).unwrap();
    assert!(k.next_job(1).unwrap().is_none());
    assert_eq!(
        k.compact_delta(s, "20;S 你好;A 7;", 2, |id| (id == 7)
            .then_some(Action::Capture)),
        Ok(3)
    );
    let j = k.next_job(2).unwrap().unwrap();
    assert!(matches!(j.action, Action::Click { x: -290, y: 60 }));
    assert!(matches!(
        k.next_job(2).unwrap().unwrap().action,
        Action::Speak { .. }
    ));
    assert!(k.next_job(2).unwrap().is_none());
    assert_eq!(k.status(s, 3), Some(Status::Denied));
}
#[test]
fn bad_commands_never_inject_a_second_action() {
    for bad in ["C 100 0;", "A 99;", "plain text;", "C -1 0;", "C 1 2 3;"] {
        let mut k = Kernel::new(1);
        let h = k.register(0, Rights::ALL).unwrap();
        k.configure_inference(None, h, compact(), |_, _, _| true);
        let t = k.dispatch(h).unwrap();
        let s = k.open_stream(t, 0).unwrap();
        k.bind_roi(s, Roi::new(0, 0, 100, 100).unwrap()).unwrap();
        assert_eq!(k.compact_delta(s, bad, 1, |_| None), Err(Error::Invalid));
        assert_eq!(
            k.compact_delta(s, "C 1 2;", 2, |_| None),
            Err(Error::Closed)
        );
        assert!(k.next_job(2).unwrap().is_none());
    }
}
#[test]
fn crop_honors_padding_negative_origins_and_scaled_centers() {
    let frame = Roi::new(-2, 0, 3, 3).unwrap();
    let crop = Roi::new(-1, 1, 2, 2).unwrap();
    let data: Vec<_> = (0..48u8).collect();
    let rows: Vec<_> = crop.rows(frame, &data, 16).unwrap().collect();
    assert_eq!(rows, vec![&data[20..28], &data[36..44]]);
    assert!(crop.rows(frame, &data[..43], 16).is_none());
    assert!(
        Roi::new(-3, 0, 1, 1)
            .unwrap()
            .rows(frame, &data, 16)
            .is_none()
    );
    assert_eq!(crop.map_pixel(3, 0, 4, 4), Some((0, 1)));
    assert_eq!(crop.map_pixel(4, 0, 4, 4), None);
}
#[test]
fn local_signal_is_fenced_and_does_not_renew_a_model_turn() {
    let mut k = Kernel::new(1);
    let h = k.register(0, Rights::ALL).unwrap();
    let old = k.dispatch(h).unwrap();
    let s = k.local_signal(h, Action::Click { x: 1, y: 2 }, 2).unwrap();
    assert_eq!(k.collect_local(s), Err(Error::Busy));
    k.revoke(None, h, Rights::HID, |_, _, _| true);
    assert!(k.next_job(3).unwrap().is_none());
    assert_eq!(k.collect_local(s), Ok(Status::Denied));
    assert_eq!(k.finish(old, Decision::Silent), Outcome::ScheduleGrace);
}
