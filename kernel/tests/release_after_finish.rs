include!("support/w2_menu.rs");

use hyperreactor_kernel::adapter::MouseButton;

#[test]
fn a_normal_model_round_finishes_and_releases_its_held_key_and_button() {
    // A normal commit/finish_round must not leave an input held: the round
    // ends, then the Host releases whatever that round still owns even if the
    // device did not answer in time for an explicit key_up.
    for (args, want_key, want_button) in [
        (r#"{"text":"Shift"}"#, Some("Shift"), None),
        (r#"{"button":"left"}"#, None, Some("left")),
    ] {
        let mut rig = Rig::new(
            Ring::Reactor,
            &["hold_key", "hold_button", "key_up", "button_up"],
            true,
            vec![vec![call("c1", if want_key.is_some() { "hold_key" } else { "hold_button" }, args), completed()]],
            Default::default(),
        );
        rig.fire_and_settle();
        assert!(
            rig.drive_until(|rig| {
                rig.host.rounds().is_empty()
                    && rig.host.llm_rounds().is_empty()
                    && rig.device.requests().iter().any(|(_, request, _)| matches!(request, DeviceRequest::Release(_)))
            }),
            "the normal round finishes and releases its held input"
        );
        let releases: Vec<_> = rig
            .device
            .requests()
            .into_iter()
            .filter_map(|(_, request, _)| match request {
                DeviceRequest::Release(release) => Some(release),
                _ => None,
            })
            .collect();
        assert_eq!(releases.len(), 1, "exactly one tracked release: {releases:?}");
        assert_eq!(releases[0].keys, want_key.map(|s| vec![s.to_owned()]));
        assert_eq!(
            releases[0].buttons,
            want_button.map(|_| vec![MouseButton::Left])
        );
        assert!(
            rig.drive_until(|rig| !rig.host.bus().snapshot(0).iter().all(|e| e.kind != EventKind::Other("input.released".to_owned()))),
            "the release is tracked as input.released"
        );
    }
}
