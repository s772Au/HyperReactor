//! T04 phase 1: the device bridge and the host skeleton.
//!
//! Every case drives the bridge from a real kernel job: a stream is opened on
//! a turn the scheduler emitted, commands are submitted with `tool_chunk`, and
//! the bridge translates, evaluates, sends and settles them. No browser, no
//! network and no model are involved.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    adapter::{ActOp, DeviceRequest, MouseButton},
    entries::Builtin,
    host::{
        Host, HostDeps,
        config::{DeviceConfig, HostConfig},
        device_bridge::{BridgeContext, BridgeEvent, DeviceBridge, NullOutput},
        round::{Phase, RoundTable},
        scene::SceneState,
        testing::{ActScript, RecordingDevice, RecordingOutput, scene},
    },
    obs::{EventBus, EventKind},
    security::{Mode, Policy, Rule},
    tools::{Action, Freshness, Status},
    triggers::{Event, Source, Target, Trigger},
};
use serde_json::json;
use std::sync::Arc;

const NOW: u64 = 1_000_000;

/// A policy for a device that reports no element metadata: the element rules
/// are off, everything else keeps its default. A deployment that can measure a
/// hit test keeps the defaults and installs a hit-test hook instead.
fn open_policy() -> Policy {
    let mut policy = Policy::default();
    for rule in [
        Rule::TargetIdentity,
        Rule::HitTestMissing,
        Rule::HitTestFailed,
        Rule::UnidentifiedTarget,
    ] {
        policy.set(rule, Mode::Off);
    }
    policy
}

struct Fixture {
    kernel: Kernel,
    handle: Handle,
    bridge: DeviceBridge,
    device: Arc<RecordingDevice>,
    rounds: RoundTable,
    bus: EventBus,
    scene: SceneState,
}

impl Fixture {
    fn new(policy: Policy) -> Self {
        Self::with_device(policy, RecordingDevice::new(scene("https://example.com/app", 1, 1)))
    }

    fn with_device(policy: Policy, device: RecordingDevice) -> Self {
        Self::with_device_config(policy, device, DeviceConfig::default())
    }

    fn with_device_config(policy: Policy, device: RecordingDevice, config: DeviceConfig) -> Self {
        let device = Arc::new(device);
        let mut kernel = Kernel::new(4);
        kernel.set_receipt_limit(64);
        let handle = kernel
            .register_trigger(
                0,
                Rights::ALL,
                Trigger {
                    target: Target::Llm,
                    source: Source::External,
                    expires_us: u64::MAX,
                    max_fires: 1000.try_into().unwrap(),
                    policy: None,
                },
            )
            .expect("a legacy model trigger");
        let bridge = DeviceBridge::new(device.clone(), config, policy, Arc::new(NullOutput));
        let mut scene = SceneState::new();
        scene.observe(&super_scene(), NOW);
        Self {
            kernel,
            handle,
            bridge,
            device,
            rounds: RoundTable::new(),
            bus: EventBus::default(),
            scene,
        }
    }

    /// Open a model stream on a fresh turn and submit one command per action.
    fn stream(&mut self, actions: &[Action]) -> hyperreactor_kernel::tools::Stream {
        let turn = self
            .kernel
            .trigger(self.handle, Event::External, NOW, || true)
            .expect("the round starts");
        let stream = self
            .kernel
            .open_stream(turn, NOW)
            .map_err(|_| "not a model turn")
            .expect("a model stream");
        for (index, action) in actions.iter().enumerate() {
            self.kernel
                .tool_chunk(
                    stream,
                    index as u32 + 1,
                    command(action).as_bytes(),
                    true,
                    NOW,
                )
                .expect("the command is accepted");
        }
        stream
    }

    /// Start a round the way the host does (so it has a RoundState with its
    /// firing time and stream) and submit one command per action on its stream.
    fn begin_round(&mut self, now: u64, actions: &[Action]) -> (hyperreactor_kernel::host::round::RoundId, hyperreactor_kernel::tools::Stream) {
        let turn = self
            .kernel
            .trigger(self.handle, Event::External, now, || true)
            .expect("the round starts");
        let id = self.rounds.begin(turn, now);
        let stream = self
            .kernel
            .open_stream(self.rounds.take_turn(id).unwrap(), now)
            .expect("a model stream");
        let state = self.rounds.get_mut(id).unwrap();
        state.stream = Some(stream);
        state.phase = Phase::Executing;
        self.commands(stream, actions, now);
        (id, stream)
    }

    /// Submit more commands on an existing round's stream.
    fn commands(&mut self, stream: hyperreactor_kernel::tools::Stream, actions: &[Action], now: u64) {
        let first = self.rounds.by_stream(stream).map_or(1, |id| {
            self.rounds.get(id).map_or(1, |r| r.effect_ids.len() as u32 + 1)
        });
        for (index, action) in actions.iter().enumerate() {
            self.kernel
                .tool_chunk(
                    stream,
                    first + index as u32,
                    command(action).as_bytes(),
                    true,
                    now,
                )
                .expect("the command is accepted");
        }
    }

    fn dispatch(&mut self, now: u64) -> usize {
        let mut ctx = BridgeContext {
            scene: &self.scene,
            rounds: &mut self.rounds,
            bus: &self.bus,
        };
        self.bridge.dispatch(&mut self.kernel, now, &mut ctx)
    }

    fn poll(&mut self, now: u64) -> Vec<BridgeEvent> {
        let mut ctx = BridgeContext {
            scene: &self.scene,
            rounds: &mut self.rounds,
            bus: &self.bus,
        };
        self.bridge.poll(&mut self.kernel, now, &mut ctx)
    }

    fn events(&self, kind: EventKind) -> Vec<hyperreactor_kernel::obs::ObsEvent> {
        self.bus
            .snapshot(0)
            .into_iter()
            .filter(|event| event.kind == kind)
            .collect()
    }

    fn receipts(&self) -> Vec<hyperreactor_kernel::tools::Receipt> {
        self.kernel.receipts(self.handle, 0, u64::MAX).cloned().collect()
    }
}

fn super_scene() -> hyperreactor_kernel::adapter::SceneInfo {
    scene("https://example.com/app", 1, 1)
}

/// The kernel command that carries one action. `Action` only deserializes, so
/// the test writes the wire form the kernel itself parses.
fn command(action: &Action) -> String {
    use hyperreactor_kernel::input::Button;
    let button_name = |button: &Button| match button {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
        Button::X1 => "x1",
        Button::X2 => "x2",
    };
    let inner = match action {
        Action::Click { x, y } => json!({"click": {"x": x, "y": y}}),
        Action::ClickObject { object } => json!({"click_object": {"object": object}}),
        Action::DblClick { x, y } => json!({"dbl_click": {"x": x, "y": y}}),
        Action::DblClickObject { object } => json!({"dbl_click_object": {"object": object}}),
        Action::Type { text } => json!({"type": {"text": text}}),
        Action::FillObject { object, text } => {
            json!({"fill_object": {"object": object, "text": text}})
        }
        Action::Press { code } => json!({"press": {"code": code}}),
        Action::KeyUp { code } => json!({"key_up": {"code": code}}),
        Action::HoldKey { code } => json!({"hold_key": {"code": code}}),
        Action::HoldButton { button } => json!({"hold_button": {"button": button_name(button)}}),
        Action::ButtonUp { button } => json!({"button_up": {"button": button_name(button)}}),
        Action::Move { x, y, restore } => json!({"move": {"x": x, "y": y, "restore": restore}}),
        Action::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
        } => json!({"drag": {"from_x": from_x, "from_y": from_y, "to_x": to_x, "to_y": to_y}}),
        Action::DragObject {
            object,
            to_x,
            to_y,
        } => json!({"drag_object": {"object": object, "to_x": to_x, "to_y": to_y}}),
        Action::Scroll { dx, dy } => json!({"scroll": {"dx": dx, "dy": dy}}),
        Action::ScrollObject { object, dx, dy } => {
            json!({"scroll_object": {"object": object, "dx": dx, "dy": dy}})
        }
        Action::Hover { x, y } => json!({"hover": {"x": x, "y": y}}),
        Action::HoverObject { object } => json!({"hover_object": {"object": object}}),
        Action::Focus { window, restore } => {
            json!({"focus": {"window": window, "restore": restore}})
        }
        Action::VirtualClick { window, x, y } => {
            json!({"virtual_click": {"window": window, "x": x, "y": y}})
        }
        Action::Speak { text } => json!({"speak": {"text": text}}),
        Action::Display { text } => json!({"display": {"text": text}}),
        Action::Announce { text } => json!({"announce": {"text": text}}),
        Action::Capture => json!("capture"),
        Action::FillAt { x, y, text } => json!({"fill_at": {"x": x, "y": y, "text": text}}),
        Action::ScrollAt { x, y, dx, dy } => {
            json!({"scroll_at": {"x": x, "y": y, "dx": dx, "dy": dy}})
        }
    };
    json!({"action": inner}).to_string()
}

/// Every action that maps onto one of the adapter's operations with a
/// complete request. The coordinate forms that the protocol cannot express
/// are covered by `an_incomplete_request_is_refused_with_a_reason`.
fn device_actions() -> Vec<(Action, ActOp)> {
    vec![
        (Action::Click { x: 10, y: 20 }, ActOp::Click),
        (Action::ClickObject { object: 7 }, ActOp::Click),
        (Action::DblClick { x: 30, y: 40 }, ActOp::Dblclick),
        (Action::DblClickObject { object: 8 }, ActOp::Dblclick),
        (
            Action::FillObject {
                object: 9,
                text: "hello".into(),
            },
            ActOp::Fill,
        ),
        (Action::Press { code: 0x0D }, ActOp::Press),
        (Action::KeyUp { code: 0x0D }, ActOp::KeyUp),
        (Action::HoldKey { code: 0x10 }, ActOp::HoldKey),
        (
            Action::HoldButton {
                button: hyperreactor_kernel::input::Button::Left,
            },
            ActOp::HoldButton,
        ),
        (
            Action::Move {
                x: 5,
                y: 6,
                restore: true,
            },
            ActOp::Move,
        ),
        (
            Action::DragObject {
                object: 11,
                to_x: 3,
                to_y: 4,
            },
            ActOp::Drag,
        ),
        (
            Action::Drag {
                from_x: 1,
                from_y: 2,
                to_x: 3,
                to_y: 4,
            },
            ActOp::Drag,
        ),
        (
            Action::ScrollObject {
                object: 12,
                dx: 0,
                dy: -120,
            },
            ActOp::Scroll,
        ),
        (
            Action::FillAt {
                x: 20,
                y: 30,
                text: "typed".into(),
            },
            ActOp::Fill,
        ),
        (
            Action::ScrollAt {
                x: 40,
                y: 50,
                dx: 0,
                dy: 120,
            },
            ActOp::Scroll,
        ),
        (Action::HoverObject { object: 13 }, ActOp::Hover),
        (
            Action::Focus {
                window: 42,
                restore: true,
            },
            ActOp::Focus,
        ),
        (
            Action::VirtualClick {
                window: 42,
                x: 9,
                y: 10,
            },
            ActOp::VirtualClick,
        ),
    ]
}

#[test]
fn an_incomplete_request_is_refused_with_a_reason() {
    // The adapter protocol needs an object for `fill` and `hover` and a point
    // or an object for `scroll`. The coordinate forms of the kernel carry
    // none of those, so the bridge refuses them instead of sending a request
    // the device must reject. A coordinate drag is complete now that `act`
    // carries `from`.
    let mut fixture = Fixture::new(open_policy());
    let cases = [
        (Action::Type { text: "hello".into() }, "fill"),
        (Action::Hover { x: 7, y: 8 }, "hover"),
        (Action::Scroll { dx: 0, dy: 120 }, "scroll"),
    ];
    // `FillAt` and `ScrollAt` carry the target the protocol needs, so the
    // coordinate forms of typing and scrolling are complete requests now.
    for (action, op) in cases {
        let stream = fixture.stream(std::slice::from_ref(&action));
        assert_eq!(fixture.dispatch(NOW), 0, "{op} must not reach the device");
        assert!(
            fixture.device.acts().is_empty(),
            "no half-formed {op} request is sent"
        );
        assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
        let rejected = fixture.events(EventKind::EffectRejected);
        let last = rejected.last().expect("a rejection event");
        assert_eq!(last.data["op"], json!(op));
        assert!(
            last.data["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "the refusal names the missing target: {}",
            last.data
        );
    }
    assert_eq!(fixture.bridge.stats().refused, 3);
}

fn scaled_fixture(w: u32, h: u32, dpr: f64) -> Fixture {
    let mut f = Fixture::new(Policy::default());
    let mut info = super_scene();
    info.viewport = hyperreactor_kernel::adapter::Viewport { w, h, dpr };
    f.scene.observe(&info, NOW);
    f
}

#[test]
fn physical_move_preserves_fractional_css_points() {
    for (dpr, x, y, expected) in [
        (0.75, 300, 150, (400.0, 200.0)),
        (0.75, 479, 299, (479.0 / 0.75, 299.0 / 0.75)),
        (1.5, 959, 599, (959.0 / 1.5, 599.0 / 1.5)),
        (2.0, 1279, 799, (639.5, 399.5)),
    ] {
        let mut f = scaled_fixture(640, 400, dpr);
        let (_, stream) = f.begin_round(NOW, &[Action::Move { x, y, restore: false }]);
        assert_eq!(f.dispatch(NOW), 1, "DPR {dpr}, ({x}, {y})");
        f.poll(NOW + 1);
        let acts = f.device.acts();
        let point = acts[0].at.as_ref().unwrap();
        assert_eq!((point.x, point.y), expected);
        assert_eq!(f.kernel.status(stream, 1), Some(Status::Success));
    }
}

#[test]
fn physical_drag_preserves_both_ends_at_the_edge() {
    let mut f = scaled_fixture(640, 400, 2.0);
    let (_, stream) = f.begin_round(NOW, &[Action::Drag {
        from_x: 1279, from_y: 0, to_x: 0, to_y: 799,
    }]);
    assert_eq!(f.dispatch(NOW), 1);
    f.poll(NOW + 1);
    let acts = f.device.acts();
    let from = acts[0].from.as_ref().unwrap();
    let at = acts[0].at.as_ref().unwrap();
    assert_eq!((from.x, from.y, at.x, at.y), (639.5, 0.0, 0.0, 399.5));
    assert_eq!(f.kernel.status(stream, 1), Some(Status::Success));
}

#[test]
fn physical_viewport_excludes_the_first_outside_pixel_on_either_end() {
    // 643 * 0.75 = 482.25. Pixel 482 maps below 643 CSS px but the
    // rounded physical width is 482, so the last valid pixel is 481.
    for (dpr, x, y) in [(0.75, 482, 1), (0.75, 1, 302), (2.0, -1, 0), (2.0, 1, 806)] {
        for action in [
            Action::Move { x, y, restore: false },
            Action::Drag { from_x: x, from_y: y, to_x: 0, to_y: 0 },
            Action::Drag { from_x: 0, from_y: 0, to_x: x, to_y: y },
        ] {
            let mut f = scaled_fixture(643, 403, dpr);
            let (round, stream) = f.begin_round(NOW, &[action]);
            assert_eq!(f.dispatch(NOW), 0, "DPR {dpr}, ({x}, {y})");
            f.poll(NOW + 1);
            assert!(f.device.acts().is_empty());
            assert_eq!(f.rounds.get(round).unwrap().ledger.rejected, 1);
            assert_ne!(f.kernel.status(stream, 1), Some(Status::Success));
        }
    }
}

#[test]
fn a_drag_approval_binds_to_the_whole_action() {
    use hyperreactor_kernel::security::{EffectOp, EffectRequest};
    // Two drags that differ only in the end point must not share an approval.
    let build = |to_x: i32, to_y: i32| {
        let mut request = EffectRequest::new(EffectOp::Drag, 1, 1);
        request.scene_url = Some("https://example.com/app".to_owned());
        request.from = Some((10, 20));
        request.at = Some(hyperreactor_kernel::security::Point { x: to_x, y: to_y });
        request.button = Some(hyperreactor_kernel::security::Button::Left);
        request.hold_ms = Some(120);
        request
    };
    let first = build(700, 500);
    let same = build(700, 500);
    let other = build(700, 501);
    assert_eq!(first.digest(), same.digest(), "the same action binds the same way");
    assert_ne!(
        first.digest(),
        other.digest(),
        "changing only the end point changes what an approval is bound to"
    );
    let confirmation = first.confirmation_for(hyperreactor_kernel::security::Rule::IrreversibleAction);
    let scene = hyperreactor_kernel::security::SceneState {
        url: Some("https://example.com/app".to_owned()),
        foreground: true,
        visible: true,
        epoch: 1,
        revision: 1,
        ..Default::default()
    };
    assert!(confirmation.covers(&first, &scene, hyperreactor_kernel::security::Rule::IrreversibleAction));
    assert!(!confirmation.covers(&other, &scene, hyperreactor_kernel::security::Rule::IrreversibleAction));
}

#[test]
fn declared_device_ops_refuse_drag_before_send_and_keep_click_available() {
    let device = RecordingDevice::new(super_scene()).with_ops(&["click"]);
    let mut fixture = Fixture::with_device(open_policy(), device);
    let drag = Action::Drag {
        from_x: 1,
        from_y: 2,
        to_x: 3,
        to_y: 4,
    };
    let (id, stream) = fixture.begin_round(NOW, &[drag]);
    let sent = fixture.dispatch(NOW);
    assert!(
        fixture.device.acts().is_empty(),
        "unsupported drag reached the device"
    );
    assert_eq!(sent, 0);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    let ledger = &fixture.rounds.get(id).unwrap().ledger;
    assert_eq!(ledger.rejected, 1);
    assert!(ledger.drained());
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].round, Some(id.get()));
    assert_eq!(rejected[0].data["effect_id"], 1);
    assert_eq!(rejected[0].data["op"], "drag");
    assert!(
        rejected[0].data["reason"].as_str().unwrap().contains("unsupported")
    );
    assert!(fixture.events(EventKind::EffectDispatched).is_empty());
    assert!(fixture.events(EventKind::EffectApplied).is_empty());

    let click = fixture.stream(&[Action::Click { x: 9, y: 10 }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(click, 1), Some(Status::Success));
    let acts = fixture.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].op, ActOp::Click);
    assert_eq!(fixture.events(EventKind::EffectRejected).len(), 1);
    assert_eq!(fixture.events(EventKind::EffectDispatched).len(), 1);
    assert_eq!(fixture.events(EventKind::EffectApplied).len(), 1);
}

#[test]
fn declared_device_ops_do_not_block_release_or_local_output() {
    let device = RecordingDevice::new(super_scene()).with_ops(&["hold_key"]);
    let mut fixture = Fixture::with_device(open_policy(), device);
    let (id, stream) = fixture.begin_round(NOW, &[Action::HoldKey { code: 0x10 }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
    assert_eq!(fixture.bridge.release_for(Some(id), NOW + 1), 1);
    fixture.poll(NOW + 1);
    assert!(fixture.device.requests().iter().any(|(_, request, _)| {
        matches!(request, DeviceRequest::Release(release)
            if release == &hyperreactor_kernel::adapter::ReleaseRequest::keys(&["Shift"]))
    }));
    let (_, speech) = fixture.begin_round(NOW + 2, &[Action::Speak { text: "ready".into() }]);
    assert_eq!(fixture.dispatch(NOW + 2), 1);
    assert_eq!(fixture.kernel.status(speech, 1), Some(Status::Success));
    assert_eq!(fixture.device.acts().len(), 1);
    assert!(fixture.events(EventKind::EffectRejected).is_empty());
}

#[test]
fn every_adapter_operation_is_translated_and_acknowledged() {
    let mut fixture = Fixture::new(open_policy());
    let actions = device_actions();
    let mut receipts = 0;
    // One action per round: the kernel serialises effects that claim the same
    // control, so a round full of them would only dispatch the first.
    for (action, expected) in actions {
        let stream = fixture.stream(std::slice::from_ref(&action));
        assert_eq!(fixture.dispatch(NOW), 1, "{expected:?} reaches the device");
        let acts = fixture.device.acts();
        let act = acts.last().expect("one request");
        assert_eq!(act.op, expected);
        assert_eq!(act.epoch, 1, "every act carries the scene epoch");
        fixture.poll(NOW);
        assert_eq!(
            fixture.kernel.status(stream, 1),
            Some(Status::Success),
            "{expected:?} is settled"
        );
        receipts += 1;
    }
    assert_eq!(fixture.receipts().len(), receipts, "receipts reach the kernel buffer");
    assert!(fixture.receipts().iter().all(|r| r.status == Status::Success));
    assert_eq!(fixture.events(EventKind::EffectDispatched).len(), receipts);
    assert_eq!(fixture.events(EventKind::EffectApplied).len(), receipts);
    assert_eq!(fixture.bridge.stats().applied, receipts as u64);
    assert_eq!(fixture.bridge.pending(), 0);
}

#[test]
fn fill_at_is_sent_as_a_coordinate_fill_without_an_object_id() {
    let mut fixture = Fixture::new(open_policy());
    let stream = fixture.stream(&[Action::FillAt {
        x: 20,
        y: 30,
        text: "typed".into(),
    }]);
    assert_eq!(fixture.dispatch(NOW), 1, "FillAt reaches the device");
    let acts = fixture.device.acts();
    let act = acts.last().expect("one request");
    assert_eq!(act.op, ActOp::Fill);
    assert_eq!(act.at.map(|p| (p.x, p.y)), Some((20.0, 30.0)));
    assert_eq!(act.object_id, None, "a coordinate fill carries no object id");
    assert_eq!(act.text.as_deref(), Some("typed"));
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
}

#[test]
fn key_and_button_releases_take_the_names_the_adapter_expects() {
    let mut fixture = Fixture::new(open_policy());
    let mut texts = Vec::new();
    for action in [
        Action::Press { code: 0x0D },
        Action::HoldKey { code: 0x41 },
        Action::HoldButton {
            button: hyperreactor_kernel::input::Button::Right,
        },
    ] {
        let stream = fixture.stream(std::slice::from_ref(&action));
        assert_eq!(fixture.dispatch(NOW), 1);
        texts.push(
            fixture
                .device
                .acts()
                .last()
                .and_then(|act| act.text.clone())
                .unwrap_or_default(),
        );
        fixture.poll(NOW);
        assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
    }
    assert_eq!(texts, vec!["Enter".to_owned(), "A".to_owned(), "right".to_owned()]);

    // A released button is a `release` request, not an act.
    let stream = fixture.stream(&[Action::ButtonUp {
        button: hyperreactor_kernel::input::Button::Right,
    }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    let releases: Vec<_> = fixture
        .device
        .requests()
        .into_iter()
        .filter_map(|(_, request, _)| match request {
            DeviceRequest::Release(release) => Some(release),
            _ => None,
        })
        .collect();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].buttons, Some(vec![MouseButton::Right]));
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
}

#[test]
fn speak_display_and_announce_go_to_the_output_sink() {
    let device = Arc::new(RecordingDevice::new(super_scene()));
    let output = Arc::new(RecordingOutput::new());
    let mut kernel = Kernel::new(2);
    let handle = kernel
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Llm,
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: 10.try_into().unwrap(),
                policy: None,
            },
        )
        .unwrap();
    let mut bridge = DeviceBridge::new(
        device.clone(),
        DeviceConfig::default(),
        open_policy(),
        output.clone(),
    );
    let mut scene = SceneState::new();
    scene.observe(&super_scene(), NOW);
    let mut rounds = RoundTable::new();
    let bus = EventBus::default();
    let turn = kernel.trigger(handle, Event::External, NOW, || true).unwrap();
    let stream = kernel.open_stream(turn, NOW).unwrap();
    for (id, action) in [
        Action::Speak { text: "one".into() },
        Action::Display { text: "two".into() },
        Action::Announce { text: "three".into() },
    ]
    .iter()
    .enumerate()
    {
        kernel
            .tool_chunk(
                stream,
                id as u32 + 1,
                command(action).as_bytes(),
                true,
                NOW,
            )
            .unwrap();
    }
    let mut ctx = BridgeContext {
        scene: &scene,
        rounds: &mut rounds,
        bus: &bus,
    };
    assert_eq!(bridge.dispatch(&mut kernel, NOW, &mut ctx), 3);
    assert!(device.acts().is_empty(), "no device action is involved");
    assert_eq!(output.spoken(), vec!["one".to_owned(), "three".to_owned()]);
    assert_eq!(output.displayed(), vec!["two".to_owned(), "three".to_owned()]);
    assert_eq!(bridge.pending(), 0);
}

#[test]
fn a_denied_or_unconfirmed_effect_never_reaches_the_device() {
    // S09: the scene is not foreground, so the default policy denies.
    let mut fixture = Fixture::new(Policy::default());
    fixture.scene.foreground = false;
    let stream = fixture.stream(&[Action::Move { x: 1, y: 2, restore: false }]);
    assert_eq!(fixture.dispatch(NOW), 0);
    assert!(fixture.device.acts().is_empty(), "no request is sent");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.bridge.stats().denied, 1);
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["rule"], json!("S09"));
    assert_eq!(fixture.receipts().len(), 1);
    assert_eq!(fixture.receipts()[0].status, Status::Failed);

    // The same rule in confirm mode asks for a human; without an approval the
    // effect is not submitted either.
    let mut policy = Policy::default();
    policy.set(Rule::SceneNotForeground, Mode::Confirm);
    let mut fixture = Fixture::new(policy);
    fixture.scene.foreground = false;
    let stream = fixture.stream(&[Action::Move { x: 1, y: 2, restore: false }]);
    assert_eq!(fixture.dispatch(NOW), 0);
    assert!(fixture.device.acts().is_empty());
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.events(EventKind::EffectRejected)[0].data["rule"], json!("S09"));
}

#[test]
fn a_stale_effect_and_a_vetoed_final_check_send_nothing() {
    // Freshness: the round is older than the declared maximum age.
    let mut fixture = Fixture::new(open_policy());
    assert!(fixture.kernel.configure_freshness(
        fixture.handle,
        Freshness {
            max_age_us: std::num::NonZeroU64::new(1_000),
            skip_after_newer_success: false,
        }
    ));
    let stream = fixture.stream(&[Action::Click { x: 1, y: 2 }]);
    assert_eq!(fixture.dispatch(NOW + 5_000), 0);
    assert!(fixture.device.acts().is_empty(), "an expired effect is not sent");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Stale));

    // Final validation: the guard drops its permit, so nothing is submitted.
    let mut fixture = Fixture::new(open_policy());
    assert!(fixture.kernel.set_guard(fixture.handle, Builtin::Click, |_action, _permit| {}));
    let stream = fixture.stream(&[Action::Click { x: 1, y: 2 }]);
    assert_eq!(fixture.dispatch(NOW), 0);
    assert!(fixture.device.acts().is_empty());
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::ConditionFailed));

    // A guard that submits lets the effect through.
    let mut fixture = Fixture::new(open_policy());
    assert!(fixture.kernel.set_guard(fixture.handle, Builtin::Click, |_action, permit| {
        permit.submit();
    }));
    let stream = fixture.stream(&[Action::Click { x: 1, y: 2 }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    assert_eq!(fixture.device.acts().len(), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
}

#[test]
fn an_uncertain_receipt_is_never_replayed() {
    let device = RecordingDevice::new(super_scene());
    device.script([ActScript::uncertain("the device lost the receipt")]);
    let mut fixture = Fixture::with_device(open_policy(), device);
    let stream = fixture.stream(&[Action::Click { x: 1, y: 2 }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.device.acts().len(), 1, "the action is sent once");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.bridge.stats().uncertain, 1);
    assert_eq!(fixture.events(EventKind::EffectUncertain).len(), 1);
    // Nothing is queued again by a later step.
    assert_eq!(fixture.dispatch(NOW + 1_000), 0);
    assert_eq!(fixture.device.acts().len(), 1);
}

#[test]
fn estop_cancels_what_has_not_started_and_releases_keys() {
    let device = RecordingDevice::new(super_scene());
    device.hold_acts(true);
    let mut fixture = Fixture::with_device(open_policy(), device);
    let stream = fixture.stream(&[
        Action::Click { x: 1, y: 2 },
        Action::HoldKey { code: 0x10 },
    ]);
    assert_eq!(fixture.dispatch(NOW), 2);
    assert_eq!(fixture.bridge.pending(), 2);

    fixture.bridge.estop("panel", NOW + 10);
    assert_eq!(fixture.device.estops(), vec!["panel".to_owned()]);
    assert_eq!(fixture.device.cancels().len(), 1, "unstarted acts are withdrawn");
    let releases = fixture
        .device
        .requests()
        .into_iter()
        .filter(|(_, request, _)| matches!(request, DeviceRequest::Release(_)))
        .count();
    assert_eq!(releases, 1, "every held input is released");
    assert!(fixture.device.requests().iter().any(|(_, request, _)|
        matches!(request, DeviceRequest::Release(r) if r.keys.is_none() && r.buttons.is_none())
    ));

    fixture.poll(NOW + 20);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.kernel.status(stream, 2), Some(Status::Failed));
    assert_eq!(fixture.bridge.pending(), 0);

    // A new effect after the stop is refused before it reaches the device.
    let later = fixture.stream(&[Action::Click { x: 3, y: 4 }]);
    assert_eq!(fixture.dispatch(NOW + 30), 0);
    assert_eq!(fixture.device.acts().len(), 2, "nothing was sent after the stop");
    assert_eq!(fixture.kernel.status(later, 1), Some(Status::Failed));
    assert_eq!(fixture.bridge.stats().refused, 1);
}

#[test]
fn a_closed_device_leaves_an_unanswered_effect_unknown() {
    let device = RecordingDevice::new(super_scene());
    device.hold_acts(true);
    let mut fixture = Fixture::with_device(open_policy(), device);
    let stream = fixture.stream(&[Action::Click { x: 1, y: 2 }]);
    fixture.dispatch(NOW);
    fixture.device.close("the adapter exited");
    let events = fixture.poll(NOW + 10);
    assert!(events.iter().any(|e| matches!(e, BridgeEvent::Closed { .. })));
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.events(EventKind::EffectUncertain).len(), 1);
    assert_eq!(fixture.device.acts().len(), 1, "nothing is replayed");
}

#[test]
fn a_round_ledger_follows_its_effects() {
    let mut fixture = Fixture::new(open_policy());
    let turn = fixture
        .kernel
        .trigger(fixture.handle, Event::External, NOW, || true)
        .unwrap();
    let id = fixture.rounds.begin(turn, NOW);
    let stream = fixture
        .kernel
        .open_stream(fixture.rounds.take_turn(id).unwrap(), NOW)
        .unwrap();
    fixture.rounds.get_mut(id).unwrap().stream = Some(stream);
    fixture.rounds.get_mut(id).unwrap().phase = Phase::Executing;
    fixture
        .kernel
        .tool_chunk(
            stream,
            1,
            command(&Action::Click { x: 1, y: 2 }).as_bytes(),
            true,
            NOW,
        )
        .unwrap();
    fixture.dispatch(NOW);
    assert_eq!(fixture.rounds.get(id).unwrap().ledger.dispatched, 1);
    fixture.poll(NOW);
    let round = fixture.rounds.get(id).unwrap();
    assert_eq!(round.ledger.applied, 1);
    assert!(round.ledger.drained());
    let effect = fixture.events(EventKind::EffectApplied);
    assert_eq!(effect[0].round, Some(id.get()));
    assert_eq!(effect[0].data["op"], json!("click"));
}

#[test]
fn a_host_without_a_model_starts_no_model_round() {
    use hyperreactor_kernel::contract::config::{RpmClass, SourceKind};
    let device = Arc::new(RecordingDevice::new(super_scene()));
    let mut config = HostConfig::default();
    config.concurrency.admission = None;
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(hyperreactor_kernel::host::ManualClock::new(NOW));
    let mut host = Host::new(config, deps);
    // The host asks for the scene once, before it has any work.
    assert_eq!(device.requests().len(), 1);
    let mut config = hyperreactor_kernel::contract::TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.first_ms = Some(2_000);
    config.source.period_ms = Some(10);
    config.limits.expires_at_us = Some(10_000_000);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    let handle = host
        .register(
            0,
            hyperreactor_kernel::Ring::Reactor,
            Rights::ALL,
            Arc::new(config),
            NOW,
        )
        .expect("the instance is registered");
    assert_eq!(host.step(1_000_000), 0, "not due yet");
    assert_eq!(host.kernel().next_due_us(handle), Some(2_000_000));
    assert_eq!(host.next_wake_us(), Some(2_000_000));
    assert_eq!(host.step(2_000_000), 0, "no model round without a model");
    assert_eq!(host.model_counters(), (0, 0));
    assert_eq!(host.rounds().len(), 0);
    // Idle: no device request beyond the first scene observation.
    assert_eq!(device.requests().len(), 1);
    assert!(
        host.bus()
            .snapshot(0)
            .iter()
            .any(|event| event.kind == EventKind::TriggerCreated)
    );
}

#[test]
fn an_adapter_estop_stops_the_host() {
    let device = Arc::new(RecordingDevice::new(super_scene()));
    device.push(hyperreactor_kernel::adapter::DeviceMessage::Estop {
        reason: "the page crashed".to_owned(),
    });
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(hyperreactor_kernel::host::ManualClock::new(NOW));
    let mut host = Host::new(HostConfig::default(), deps);
    // The device pump delivers the message and wakes the host.
    for _ in 0..300 {
        if host.is_estopped() {
            break;
        }
        host.step(NOW);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(host.is_estopped());
    assert_eq!(host.estop_reason(), Some("the page crashed"));
    assert_eq!(device.estops(), vec!["the page crashed".to_owned()]);
    assert_eq!(host.deliver(Event::External, NOW + 1), 0, "no round starts after a stop");
}

#[test]
fn the_stop_handle_is_the_third_estop_entry() {
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::new(super_scene())));
    deps.clock = Arc::new(hyperreactor_kernel::host::ManualClock::new(NOW));
    let mut host = Host::new(HostConfig::default(), deps);
    let stop = host.stop_handle();
    stop.stop();
    host.step(NOW);
    assert!(host.is_estopped());
    assert_eq!(host.estop_reason(), Some("stop handle"));
}

#[test]
fn decision_and_turn_are_returned_when_a_round_finishes() {
    let mut fixture = Fixture::new(open_policy());
    let turn = fixture
        .kernel
        .trigger(fixture.handle, Event::External, NOW, || true)
        .unwrap();
    let stream = fixture.kernel.open_stream(turn, NOW).unwrap();
    fixture.kernel.close_stream(stream, NOW).unwrap();
    let turn = fixture
        .kernel
        .collect_stream(stream, &mut hyperreactor_kernel::timing::Window::new(4))
        .unwrap()
        .expect("an un-aborted stream returns its turn");
    assert_eq!(fixture.kernel.finish(turn, Decision::Renew), hyperreactor_kernel::Outcome::Continued);
}

/// W7.9: a page change while the action is queued is judged by the scene at
/// commit time, not by the scene that queued it.
#[test]
fn a_queued_effect_is_rechecked_against_the_changed_page_and_sends_nothing() {
    let mut fixture = Fixture::new(Policy::default());
    assert!(fixture.scene.foreground);
    let stream = fixture.stream(&[Action::Move { x: 1, y: 2, restore: false }]);
    // The page loses foreground after the command was sealed and queued.
    fixture.scene.foreground = false;
    fixture.scene.revision += 1;
    assert_eq!(fixture.dispatch(NOW), 0);
    assert!(fixture.device.acts().is_empty(), "no device request on a failed final check");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["rule"], json!("S09"));
}

// W7.9: queued effects are judged against the scene they were planned on, not
// against whatever scene is current when the scheduler reaches them.

#[test]
fn a_queued_model_effect_cannot_migrate_to_a_redirected_scene() {
    use hyperreactor_kernel::security::Navigation;
    let mut fixture = Fixture::new(Policy::default());
    // The host observes the scene before it starts any work.
    assert_eq!(fixture.dispatch(NOW), 0);
    let (_id, stream) = fixture.begin_round(NOW, &[Action::Move { x: 1, y: 2, restore: false }]);
    // While the effect is queued the page redirects cross-origin.
    fixture.scene.url = Some("https://other.example/landing".to_owned());
    fixture.scene.epoch = 2;
    fixture.scene.revision += 1;
    fixture.scene.navigation = Navigation::Redirect { hops: 1 };
    fixture.scene.observed_us = NOW + 500;
    assert_eq!(fixture.dispatch(NOW + 600), 0);
    assert!(fixture.device.acts().is_empty(), "a redirected page must not receive the old effect");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["rule"], json!("S11"));
    assert_eq!(rejected[0].data["rule_name"], json!("epoch_mismatch"));
}

#[test]
fn a_queued_model_effect_is_refused_when_the_page_mutated_under_it() {
    let mut fixture = Fixture::new(Policy::default());
    assert_eq!(fixture.dispatch(NOW), 0);
    let (_id, stream) = fixture.begin_round(NOW, &[Action::Move { x: 1, y: 2, restore: false }]);
    // A DOM mutation advances the revision without changing the URL or focus.
    fixture.scene.revision += 1;
    fixture.scene.observed_us = NOW + 50;
    assert_eq!(fixture.dispatch(NOW + 60), 0);
    assert!(fixture.device.acts().is_empty());
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["rule"], json!("S12"));
}

#[test]
fn a_stale_effect_keeps_its_planned_epoch_for_the_adapter() {
    use hyperreactor_kernel::security::Navigation;
    // Even when a deployment switches every navigation rule off, the adapter
    // request still carries the generation the effect was planned on so the
    // device itself can refuse it.
    let mut policy = Policy::default();
    for rule in [
        Rule::EpochMismatch,
        Rule::RevisionMismatch,
        Rule::UnexpectedNavigation,
        Rule::CrossOrigin,
        Rule::StaleScene,
    ] {
        policy.set(rule, Mode::Off);
    }
    let mut fixture = Fixture::new(policy);
    assert_eq!(fixture.dispatch(NOW), 0);
    fixture.begin_round(NOW, &[Action::Move { x: 1, y: 2, restore: false }]);
    fixture.scene.url = Some("https://other.example/landing".to_owned());
    fixture.scene.epoch = 2;
    fixture.scene.revision += 1;
    fixture.scene.navigation = Navigation::Redirect { hops: 1 };
    fixture.scene.observed_us = NOW + 500;
    assert_eq!(fixture.dispatch(NOW + 600), 1);
    let acts = fixture.device.acts();
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0].epoch, 1, "the adapter must see the planned generation, not the redirect's");
}

#[test]
fn an_approval_for_the_old_revision_does_not_follow_a_queued_round() {
    use hyperreactor_kernel::host::device_bridge::ApprovalHook;
    use hyperreactor_kernel::security::{Confirmation, EffectOp, EffectRequest, Point};

    struct Fixed(Confirmation);
    impl ApprovalHook for Fixed {
        fn approve(
            &self,
            _request: &EffectRequest,
            _scene: &hyperreactor_kernel::security::SceneState,
            _rule: Rule,
        ) -> Option<Confirmation> {
            Some(self.0.clone())
        }
    }

    let mut policy = Policy::default();
    policy.set(Rule::SceneNotForeground, Mode::Confirm);
    // Let only the approval decide; otherwise S12 would refuse before S09.
    policy.set(Rule::RevisionMismatch, Mode::Off);
    let mut approved = EffectRequest::new(EffectOp::Move, 1, 1);
    approved.scene_url = Some("https://example.com/app".to_owned());
    approved.at = Some(Point { x: 1, y: 2 });
    let confirmation = approved.confirmation_for(Rule::SceneNotForeground);

    let mut fixture = Fixture::new(policy);
    assert_eq!(fixture.dispatch(NOW), 0);
    fixture.scene.foreground = false;
    fixture.bridge.install_approval(Arc::new(Fixed(confirmation)));
    let (_id, stream) = fixture.begin_round(NOW, &[Action::Move { x: 1, y: 2, restore: false }]);
    // The page moves to revision 2 after the approval was given.
    fixture.scene.revision += 1;
    fixture.scene.observed_us = NOW + 50;
    assert_eq!(fixture.dispatch(NOW + 60), 0);
    assert!(fixture.device.acts().is_empty(), "the old approval must not cover the new revision");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.events(EventKind::EffectRejected)[0].data["rule"], json!("S09"));
}

// W7.3 / W3.6: what the device actually accepted decides what is still held.

#[test]
fn a_rejected_hold_cannot_release_another_rounds_key() {
    let device = RecordingDevice::new(super_scene());
    device.script([ActScript::rejected("blocked")]);
    let mut fixture = Fixture::with_device(open_policy(), device);
    assert_eq!(fixture.dispatch(NOW), 0);
    let (round_a, stream_a) = fixture.begin_round(NOW, &[Action::HoldKey { code: 0x10 }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream_a, 1), Some(Status::Failed), "the device rejected the hold");

    let (round_b, stream_b) = fixture.begin_round(NOW + 10, &[Action::HoldKey { code: 0x10 }]);
    assert_eq!(fixture.dispatch(NOW + 10), 1);
    fixture.poll(NOW + 10);
    assert_eq!(fixture.kernel.status(stream_b, 1), Some(Status::Success));

    // Round A's cleanup has nothing to release: its hold never went down.
    assert_eq!(fixture.bridge.release_for(Some(round_a), NOW + 20), 0);
    let releases = fixture
        .device
        .requests()
        .into_iter()
        .filter_map(|(_, request, _)| match request {
            DeviceRequest::Release(release) => Some(release),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(releases.is_empty(), "round A must not release round B's key: {releases:?}");

    // Round B is the owner: its cleanup releases Shift and records what the
    // adapter confirmed.
    assert_eq!(fixture.bridge.release_for(Some(round_b), NOW + 30), 1);
    let releases = fixture
        .device
        .requests()
        .into_iter()
        .filter_map(|(_, request, _)| match request {
            DeviceRequest::Release(release) => Some(release),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].keys, Some(vec!["Shift".to_owned()]));
    assert_eq!(releases[0].buttons, Some(vec![]), "missing means release every button");
    fixture.poll(NOW + 40);
    let confirmed = fixture.events(EventKind::Other("input.released".to_owned()));
    assert_eq!(confirmed.len(), 1);
    assert_eq!(confirmed[0].data["purpose"], json!("release"));
    assert_eq!(confirmed[0].data["requested"]["keys"], json!(["Shift"]));
    assert_eq!(fixture.bridge.stats().release_failed, 0);
}

#[test]
fn side_buttons_neither_touch_the_device_nor_release_another_rounds_middle_button() {
    use hyperreactor_kernel::{adapter::ReleaseRequest, input::Button};
    for button in [Button::X1, Button::X2] {
        for (action, op) in [
            (Action::HoldButton { button }, "hold_button"),
            (Action::ButtonUp { button }, "release"),
        ] {
            let mut f = Fixture::new(open_policy());
            let (owner, held) = f.begin_round(NOW, &[Action::HoldButton { button: Button::Middle }]);
            assert_eq!(f.dispatch(NOW), 1);
            f.poll(NOW);
            assert_eq!(f.kernel.status(held, 1), Some(Status::Success));
            assert_eq!(f.device.acts()[0].text.as_deref(), Some("middle"));

            let (other, side) = f.begin_round(NOW + 1, &[action]);
            assert_eq!(f.dispatch(NOW + 1), 0, "{op} {button:?}");
            assert_eq!(f.kernel.status(side, 1), Some(Status::Failed));
            let rejected = f.events(EventKind::EffectRejected);
            assert_eq!(rejected.len(), 1);
            assert_eq!(rejected[0].round, Some(other.get()));
            assert_eq!(rejected[0].data["op"], op);
            assert!(rejected[0].data["reason"].as_str().unwrap().contains(&format!("{button:?}")));
            assert_eq!(f.bridge.release_for(Some(other), NOW + 2), 0);
            assert_eq!(f.device.requests().len(), 1, "only the middle hold was sent");

            assert_eq!(f.bridge.release_for(Some(owner), NOW + 3), 1);
            f.poll(NOW + 4);
            let requests = f.device.requests();
            assert_eq!(requests.len(), 2);
            assert!(matches!(&requests[1].1, DeviceRequest::Release(r)
                if *r == ReleaseRequest::buttons(&[MouseButton::Middle])));
            let receipts = f.events(EventKind::Other("input.released".into()));
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].round, Some(owner.get()));
        }
    }
}

#[test]
fn overlapping_holds_release_only_after_the_last_owner_leaves() {
    use hyperreactor_kernel::{adapter::ReleaseRequest, input::Button};
    for (hold, expected) in [
        (
            Action::HoldKey { code: 0x10 },
            ReleaseRequest::keys(&["Shift"]),
        ),
        (
            Action::HoldButton {
                button: Button::Left,
            },
            ReleaseRequest::buttons(&[MouseButton::Left]),
        ),
    ] {
        for reverse in [false, true] {
            let mut f = Fixture::new(open_policy());
            let (a, sa) = f.begin_round(NOW, std::slice::from_ref(&hold));
            assert_eq!(f.dispatch(NOW), 1);
            f.poll(NOW);
            let (b, sb) = f.begin_round(NOW + 1, std::slice::from_ref(&hold));
            assert_eq!(f.dispatch(NOW + 1), 1);
            f.poll(NOW + 1);
            for stream in [sa, sb] {
                assert_eq!(f.kernel.status(stream, 1), Some(Status::Success));
            }
            let (first, last) = if reverse { (b, a) } else { (a, b) };
            assert_eq!(f.bridge.release_for(Some(first), NOW + 2), 0);
            assert_eq!(f.bridge.release_for(Some(last), NOW + 3), 1);
            f.poll(NOW + 4);
            let releases: Vec<_> = f
                .device
                .requests()
                .into_iter()
                .filter_map(|(_, request, _)| match request {
                    DeviceRequest::Release(release) => Some(release),
                    _ => None,
                })
                .collect();
            assert_eq!(releases, vec![expected.clone()]);
            let receipts = f.events(EventKind::Other("input.released".into()));
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].round, Some(last.get()));
        }
    }
}

#[test]
fn overlapping_pending_hold_cannot_orphan_the_first_owners_cleanup() {
    for (answer, accepted) in [
        (ActScript::applied(), true),
        (ActScript::rejected("busy"), false),
    ] {
        let mut f = Fixture::new(open_policy());
        let hold = [Action::HoldKey { code: 0x10 }];
        let (a, _) = f.begin_round(NOW, &hold);
        assert_eq!(f.dispatch(NOW), 1);
        f.poll(NOW);
        f.device.hold_acts(true);
        let (b, _) = f.begin_round(NOW + 1, &hold);
        assert_eq!(f.dispatch(NOW + 1), 1);
        let ticket = f.device.held_tickets()[0];
        assert!(f.device.start_held(ticket));
        assert_eq!(f.bridge.release_for(Some(a), NOW + 2), 0);
        assert!(f.device.answer_held(ticket, answer));
        f.poll(NOW + 3);
        assert_eq!(
            f.bridge.release_for(Some(b), NOW + 4),
            usize::from(accepted)
        );
        f.poll(NOW + 5);
        let receipts = f.events(EventKind::Other("input.released".into()));
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].round, Some(if accepted { b } else { a }.get()));
        assert_eq!(receipts[0].data["requested"]["keys"], json!(["Shift"]));
    }
}

#[test]
fn overlapping_failed_cleanup_is_retryable_without_claiming_a_live_hold() {
    use hyperreactor_kernel::adapter::{Device, DeviceMessage, Failure, ResponseBody};
    for new_owner in [false, true] {
        let mut f = Fixture::new(open_policy());
        let hold = [Action::HoldKey { code: 0x10 }];
        let (a, _) = f.begin_round(NOW, &hold);
        assert_eq!(f.dispatch(NOW), 1);
        f.poll(NOW);
        assert_eq!(f.bridge.release_for(Some(a), NOW + 1), 1);
        let mut replies = f.device.poll();
        let [DeviceMessage::Response(response)] = replies.as_mut_slice() else {
            panic!("expected one release receipt");
        };
        assert!(matches!(response.body, ResponseBody::Release(_)));
        response.body = ResponseBody::Failed(Failure {
            code: "busy".into(),
            message: "still down".into(),
        });
        let mut ctx = BridgeContext {
            scene: &f.scene,
            rounds: &mut f.rounds,
            bus: &f.bus,
        };
        f.bridge
            .poll_messages(&mut f.kernel, NOW + 2, &mut ctx, replies);
        let failures = f.events(EventKind::Other("input.release_failed".into()));
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].round, Some(a.get()));
        assert_eq!(f.bridge.stats().release_failed, 1);
        let last = if new_owner {
            let (b, _) = f.begin_round(NOW + 3, &hold);
            assert_eq!(f.dispatch(NOW + 3), 1);
            f.poll(NOW + 3);
            assert_eq!(f.bridge.release_for(Some(a), NOW + 4), 0);
            b
        } else {
            a
        };
        assert_eq!(f.bridge.release_for(Some(last), NOW + 5), 1);
        f.poll(NOW + 6);
        let receipts = f.events(EventKind::Other("input.released".into()));
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].round, Some(last.get()));
        assert_eq!(receipts[0].data["requested"]["keys"], json!(["Shift"]));
        assert_eq!(f.bridge.release_for(Some(a), NOW + 7), 0);
    }
}

#[test]
fn a_key_up_the_device_rejects_leaves_the_key_held_for_a_later_release() {
    let device = RecordingDevice::new(super_scene());
    device.script([ActScript::applied(), ActScript::rejected("busy")]);
    let mut fixture = Fixture::with_device(open_policy(), device);
    assert_eq!(fixture.dispatch(NOW), 0);
    let (round, stream) = fixture.begin_round(NOW, &[Action::HoldKey { code: 0x10 }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
    fixture
        .kernel
        .tool_chunk(stream, 2, command(&Action::KeyUp { code: 0x10 }).as_bytes(), true, NOW + 10)
        .expect("the key-up is queued");
    assert_eq!(fixture.dispatch(NOW + 10), 1);
    fixture.poll(NOW + 10);
    assert_eq!(fixture.kernel.status(stream, 2), Some(Status::Failed), "the device refused the key-up");
    // The key never came up, so the host still owns it and must release it.
    assert_eq!(fixture.bridge.release_for(Some(round), NOW + 20), 1);
    let keys = fixture
        .device
        .requests()
        .into_iter()
        .filter_map(|(_, request, _)| match request {
            DeviceRequest::Release(release) => release.keys,
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(keys, vec!["Shift".to_owned()]);
}

/// W7.9: an approval answers only the exact effect and scene revision it was
/// granted for; a changed target or a moved page needs a new approval.
#[test]
fn an_approval_is_bound_to_the_original_effect_and_scene_revision() {
    use hyperreactor_kernel::host::device_bridge::ApprovalHook;
    use hyperreactor_kernel::security::{Confirmation, EffectOp, Point};

    struct Fixed(Confirmation);
    impl ApprovalHook for Fixed {
        fn approve(
            &self,
            _request: &hyperreactor_kernel::security::EffectRequest,
            _scene: &hyperreactor_kernel::security::SceneState,
            _rule: Rule,
        ) -> Option<Confirmation> {
            Some(self.0.clone())
        }
    }

    let mut policy = Policy::default();
    policy.set(Rule::SceneNotForeground, Mode::Confirm);

    // The human approved Move(1, 2) on epoch 1, revision 1.
    let mut approved = hyperreactor_kernel::security::EffectRequest::new(EffectOp::Move, 1, 1);
    approved.scene_url = Some("https://example.com/app".to_owned());
    approved.at = Some(Point { x: 1, y: 2 });
    let confirmation = approved.confirmation_for(Rule::SceneNotForeground);

    // Same effect on the same scene revision: the approval covers it.
    let mut fixture = Fixture::new(policy.clone());
    fixture.scene.foreground = false;
    fixture.bridge.install_approval(Arc::new(Fixed(confirmation.clone())));
    let stream = fixture.stream(&[Action::Move { x: 1, y: 2, restore: false }]);
    assert_eq!(fixture.dispatch(NOW), 1);
    assert_eq!(fixture.device.acts().len(), 1);
    fixture.poll(NOW);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));

    // A different target (Move(3, 4)) is not covered by that approval.
    let mut fixture = Fixture::new(policy.clone());
    fixture.scene.foreground = false;
    fixture.bridge.install_approval(Arc::new(Fixed(confirmation.clone())));
    let stream = fixture.stream(&[Action::Move { x: 3, y: 4, restore: false }]);
    assert_eq!(fixture.dispatch(NOW), 0);
    assert!(fixture.device.acts().is_empty(), "a changed target is not approved");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    assert_eq!(fixture.events(EventKind::EffectRejected)[0].data["rule"], json!("S09"));

    // The page advanced to revision 2 after the approval: the effect is the
    // same, but the approval is no longer for the current scene revision.
    let mut fixture = Fixture::new(policy);
    fixture.scene.foreground = false;
    fixture.bridge.install_approval(Arc::new(Fixed(confirmation)));
    let stream = fixture.stream(&[Action::Move { x: 1, y: 2, restore: false }]);
    fixture.scene.revision = 2;
    assert_eq!(fixture.dispatch(NOW), 0);
    assert!(fixture.device.acts().is_empty(), "a moved page invalidates the approval");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
}

// R2 B1: a same-URL reload is a new document even though URL/title/viewport
// are identical. The adapter now advances epoch+revision; the host sees that
// new identity and refuses every effect planned on the old document.
#[test]
fn a_same_url_reload_invalidates_a_queued_model_round() {
    let mut fixture = Fixture::new(open_policy());
    assert_eq!(fixture.dispatch(NOW), 0);
    let (_id, stream) = fixture.begin_round(NOW, &[Action::Move { x: 1, y: 2, restore: false }]);
    // Adapter reload transition: URL unchanged, new epoch and revision.
    fixture.scene.epoch = 2;
    fixture.scene.revision += 1;
    fixture.scene.observed_us = NOW + 500;
    assert_eq!(fixture.dispatch(NOW + 600), 0);
    assert!(fixture.device.acts().is_empty(), "a same-URL reload must not receive the old model effect");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["rule"], json!("S11"));
    assert_eq!(rejected[0].data["rule_name"], json!("epoch_mismatch"));
}

#[test]
fn a_same_url_reload_invalidates_a_queued_program_round_even_after_mutation() {
    use hyperreactor_kernel::host::round::RoundKind;
    let mut fixture = Fixture::new(open_policy());
    assert_eq!(fixture.dispatch(NOW), 0);
    let (id, stream) = fixture.begin_round(NOW, &[Action::Move { x: 1, y: 2, restore: false }]);
    fixture.rounds.get_mut(id).unwrap().kind = RoundKind::Program;
    // Same URL reload advances epoch/revision. Even when the program round is
    // long-lived and would ignore a mere DOM revision, the document identity
    // moved and the old plan must be refused.
    fixture.scene.epoch = 2;
    fixture.scene.revision += 1;
    fixture.scene.observed_us = NOW + 100;
    assert_eq!(fixture.dispatch(NOW + 120), 0);
    assert!(fixture.device.acts().is_empty(), "a program round cannot cross a same-URL reload");
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Failed));
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].data["rule"], json!("S11"));
}

// R2 B2: DOM revision advancement must not block an explicit pure release;
// the release runs on the current revision of the same document.
#[test]
fn explicit_key_up_survives_a_dom_revision_change_and_applies_current_revision() {
    let mut fixture = Fixture::new(open_policy());
    assert_eq!(fixture.dispatch(NOW), 0);
    let (_id, stream) = fixture.begin_round(NOW, &[Action::HoldKey { code: 0x10 }]);
    assert_eq!(fixture.dispatch(NOW + 10), 1);
    fixture.poll(NOW + 10);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
    fixture.scene.revision += 1;
    fixture.scene.observed_us = NOW + 50;
    fixture
        .kernel
        .tool_chunk(stream, 2, command(&Action::KeyUp { code: 0x10 }).as_bytes(), true, NOW + 60)
        .expect("the key-up command is accepted");
    assert_eq!(fixture.dispatch(NOW + 60), 1, "the pure key_up must reach the device after a DOM mutation");
    let acts = fixture.device.acts();
    assert_eq!(acts.len(), 2);
    assert_eq!(acts[1].op, ActOp::KeyUp);
    assert_eq!(acts[1].revision, Some(2), "release is judged on the current revision");
    fixture.poll(NOW + 60);
    assert_eq!(fixture.kernel.status(stream, 2), Some(Status::Success));
    let rejected = fixture.events(EventKind::EffectRejected);
    assert!(rejected.is_empty(), "the release must not be rejected by S12: {rejected:?}");
}

#[test]
fn explicit_button_up_survives_a_dom_revision_change() {
    let mut fixture = Fixture::new(open_policy());
    assert_eq!(fixture.dispatch(NOW), 0);
    let (_id, stream) = fixture.begin_round(
        NOW,
        &[Action::HoldButton { button: hyperreactor_kernel::input::Button::Left }],
    );
    assert_eq!(fixture.dispatch(NOW + 10), 1);
    fixture.poll(NOW + 10);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
    fixture.scene.revision += 1;
    fixture.scene.observed_us = NOW + 50;
    fixture
        .kernel
        .tool_chunk(
            stream,
            2,
            command(&Action::ButtonUp {
                button: hyperreactor_kernel::input::Button::Left,
            })
            .as_bytes(),
            true,
            NOW + 60,
        )
        .expect("the button-up command is accepted");
    assert_eq!(fixture.dispatch(NOW + 60), 1, "the pure button_up must reach the device after a DOM mutation");
    let releases: Vec<_> = fixture
        .device
        .requests()
        .into_iter()
        .filter_map(|(_, request, _)| match request {
            DeviceRequest::Release(release) => Some(release),
            _ => None,
        })
        .collect();
    assert_eq!(releases.len(), 1, "button_up is a release request: {releases:?}");
    assert_eq!(releases[0].buttons, Some(vec![MouseButton::Left]));
    fixture.poll(NOW + 60);
    assert_eq!(fixture.kernel.status(stream, 2), Some(Status::Success));
    assert!(fixture.events(EventKind::EffectRejected).is_empty());
}

#[test]
fn an_observation_past_scene_max_age_refuses_planned_effects() {
    const MAX_AGE: u64 = 5_000;
    let mut fixture = Fixture::with_device_config(
        open_policy(),
        RecordingDevice::new(super_scene()),
        DeviceConfig {
            scene_max_age_us: MAX_AGE,
            ..DeviceConfig::default()
        },
    );
    // The boundary itself is still fresh: now - observed <= max_age.
    let (_, first) = fixture.begin_round(NOW + MAX_AGE, &[Action::Click { x: 10, y: 20 }]);
    assert_eq!(
        fixture.dispatch(NOW + MAX_AGE),
        1,
        "the observation is usable at its limit"
    );
    fixture.poll(NOW + MAX_AGE);
    assert_eq!(fixture.kernel.status(first, 1), Some(Status::Success));

    let (round, stale) = fixture.begin_round(NOW + MAX_AGE + 1, &[Action::Click { x: 10, y: 20 }]);
    assert_eq!(
        fixture.dispatch(NOW + MAX_AGE + 1),
        0,
        "one microsecond past the limit is refused"
    );
    assert_eq!(
        fixture.device.acts().len(),
        1,
        "no stale effect reaches the device"
    );
    assert_eq!(fixture.kernel.status(stale, 1), Some(Status::Failed));
    let ledger = &fixture.rounds.get(round).unwrap().ledger;
    assert_eq!(ledger.rejected, 1);
    assert!(ledger.drained());
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].round, Some(round.get()));
    assert_eq!(rejected[0].data["effect_id"], 1);
    assert_eq!(rejected[0].data["op"], "click");
    assert_eq!(
        rejected[0].data["reason"],
        "the scene observation is too old"
    );
    assert!(rejected[0].data.get("rule").is_none());
    let stats = fixture.bridge.stats();
    assert_eq!((stats.dispatched, stats.applied, stats.refused), (1, 1, 1));

    // Zero disables the age gate: the last observation stays usable.
    let mut unbounded = Fixture::new(open_policy());
    let (_, later) = unbounded.begin_round(NOW, &[Action::Click { x: 10, y: 20 }]);
    assert_eq!(
        unbounded.dispatch(NOW + 10_000),
        1,
        "zero means no age limit"
    );
    unbounded.poll(NOW + 10_000);
    assert_eq!(unbounded.kernel.status(later, 1), Some(Status::Success));
}

#[test]
fn a_saturated_device_bridge_refuses_new_jobs_until_a_receipt_frees_a_slot() {
    let device = RecordingDevice::new(super_scene());
    device.hold_acts(true);
    let mut fixture = Fixture::with_device_config(
        open_policy(),
        device,
        DeviceConfig {
            max_pending: 1,
            ..DeviceConfig::default()
        },
    );
    let (round, stream) = fixture.begin_round(
        NOW,
        &[Action::Click { x: 10, y: 20 }, Action::Press { code: 0x0D }],
    );
    assert_eq!(
        fixture.dispatch(NOW),
        1,
        "the first job fills the single slot"
    );
    assert_eq!(fixture.bridge.pending(), 1);
    assert_eq!(fixture.device.acts().len(), 1);
    assert_eq!(fixture.kernel.status(stream, 2), Some(Status::Failed));
    let ledger = &fixture.rounds.get(round).unwrap().ledger;
    assert_eq!(ledger.rejected, 1);
    assert!(
        !ledger.drained(),
        "the dispatched click is still awaiting its receipt"
    );
    let rejected = fixture.events(EventKind::EffectRejected);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].round, Some(round.get()));
    assert_eq!(rejected[0].data["effect_id"], 2);
    assert_eq!(rejected[0].data["op"], "press");
    assert_eq!(rejected[0].data["reason"], "the device bridge is saturated");
    assert!(rejected[0].data.get("rule").is_none());
    let stats = fixture.bridge.stats();
    assert_eq!((stats.dispatched, stats.refused), (1, 1));

    fixture.device.start_acts();
    fixture.poll(NOW + 10);
    assert_eq!(fixture.kernel.status(stream, 1), Some(Status::Success));
    assert_eq!(fixture.bridge.pending(), 0);
    assert_eq!(fixture.bridge.stats().applied, 1);
    assert!(fixture.rounds.get(round).unwrap().ledger.drained());
    fixture.device.hold_acts(false);

    let (_later, next) = fixture.begin_round(NOW + 20, &[Action::Press { code: 0x0D }]);
    assert_eq!(
        fixture.dispatch(NOW + 20),
        1,
        "a settled job frees the slot"
    );
    fixture.poll(NOW + 20);
    assert_eq!(fixture.kernel.status(next, 1), Some(Status::Success));
    assert_eq!(fixture.bridge.stats().dispatched, 2);
    assert_eq!(fixture.bridge.stats().refused, 1);
}
