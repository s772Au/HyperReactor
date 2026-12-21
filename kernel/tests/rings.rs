use hyperreactor_kernel::{
    Decision, Kernel, Rights, Ring,
    inference::{Effort, Profile},
    triggers::*,
};

fn rule(source: Source) -> Trigger {
    Trigger {
        target: Target::Llm,
        source,
        expires_us: 1000,
        max_fires: 3.try_into().unwrap(),
        policy: None,
    }
}
#[test]
fn rings_bound_management_without_assigning_effort() {
    let mut k = Kernel::new(3);
    let [sys, supervisor, fast] = [Ring::System, Ring::Supervisor, Ring::Reactor].map(|r| {
        let i = match r {
            Ring::System => 0,
            Ring::Supervisor => 1,
            Ring::Reactor => 2,
        };
        k.register_in_ring(r, i, Rights::ALL, rule(Source::External))
            .unwrap()
    });
    let [a, b, c] =
        [sys, supervisor, fast].map(|h| k.trigger(h, Event::External, 0, || true).unwrap());
    assert_eq!(a.ring(), Ring::System);
    assert_eq!(b.ring(), Ring::Supervisor);
    assert_eq!(c.ring(), Ring::Reactor);
    let profile = Profile {
        effort: Effort::High,
        target_ms: 900.try_into().ok(),
        ..Profile::default()
    };
    assert!(!k.configure_inference(Some(&c), supervisor, profile, |_, _, _| true));
    assert!(!k.revoke(Some(&b), sys, Rights::FIRE, |_, _, _| true));
    assert!(!k.revoke(Some(&c), supervisor, Rights::FIRE, |_, _, _| true));
    assert!(!k.revoke(Some(&a), fast, Rights::HID, |_, _, _| false));
    assert!(k.configure_inference(Some(&b), fast, profile, |_, _, _| true));
    assert_eq!(c.profile().effort, Effort::None);
    let d = k.trigger(fast, Event::External, 1, || true).unwrap();
    assert_eq!(d.profile(), profile);
    assert_eq!(d.ring(), Ring::Reactor);
    assert!(k.revoke(Some(&a), supervisor, Rights::HID, |_, _, _| true));
    for t in [a, b, c, d] {
        k.finish(t, Decision::Renew);
    }
}

#[test]
fn optional_external_route_has_no_implicit_privilege_or_generation_leak() {
    let mut k = Kernel::new(2);
    let system = k
        .register_in_ring(Ring::System, 0, Rights::ALL, rule(Source::Signal))
        .unwrap();
    let user = k
        .register_trigger(1, Rights::ALL, rule(Source::External))
        .unwrap();
    let t = k.trigger(user, Event::External, 0, || true).unwrap();
    assert!(k.signal(&t, system, 1, |_, _| false, || true).is_none());
    let sub = k.signal(&t, system, 1, |_, _| true, || true).unwrap();
    assert_eq!(sub.ring(), Ring::System);
    assert_eq!(t.ring(), Ring::Reactor);
    assert!(k.revoke(None, system, Rights::FIRE, |_, _, _| true));
    k.finish(sub, Decision::Renew);
    let new = k.register(0, Rights::ALL).unwrap();
    assert_eq!(k.ring(system), None);
    assert_eq!(k.ring(new), Some(Ring::Reactor));
    k.finish(t, Decision::Renew);
}

#[test]
fn discovery_policy_only_applies_to_live_tools_not_history() {
    use hyperreactor_kernel::inference::Protocol;
    use hyperreactor_kernel::prompt::{Block, CachePoint};
    use serde_json::json;
    let mut k = Kernel::new(4);
    let search = json!({"type":"tool_search","execution":"client"});
    let core = json!({"type":"function","name":"tg"});
    let history = vec![
        json!({"type":"tool_search_call","call_id":"old","execution":"client","arguments":{"query":"old"}}),
        json!({"type":"tool_search_output","call_id":"old","execution":"client","tools":[core.clone()]}),
    ];
    let point = CachePoint::committed(
        history.clone(),
        vec![core.clone(), search.clone()],
        Protocol::Functions,
    )
    .unwrap();
    let blocks = || vec![Block::Text("go".into())];
    let [sys, slow, fast, plain] = [
        Ring::System,
        Ring::Supervisor,
        Ring::Reactor,
        Ring::Supervisor,
    ]
    .into_iter()
    .enumerate()
    .map(|(i, r)| {
        k.register_in_ring(r, i, Rights::ALL, rule(Source::External))
            .unwrap()
    })
    .collect::<Vec<_>>()
    .try_into()
    .unwrap();
    assert!(k.bind_prompt(sys, point.clone(), blocks()));
    assert!(k.bind_search_prompt(slow, point.clone(), blocks()));
    assert!(k.bind_prompt(fast, point.clone(), blocks()));
    assert!(k.bind_prompt(plain, point, blocks()));
    for h in [sys, slow, fast, plain] {
        let turn = k.trigger(h, Event::External, 1, || true).unwrap();
        let expected = h == sys || h == slow;
        assert_eq!(k.can_search_tools(&turn), expected);
        let req = k
            .responses_request(
                &turn,
                1,
                hyperreactor_kernel::timing::Window::new(1).snapshot(),
                |_| panic!(),
            )
            .unwrap();
        assert_eq!(req["input"].as_array().unwrap()[..history.len()], history);
        if h == sys {
            assert_eq!(req["tools"][0], core);
        } else {
            assert_eq!(req["tools"][0]["name"], "tg");
            assert_eq!(
                req["tools"][0]["parameters"]["properties"]["cmd"]["enum"],
                json!(["+"])
            );
        }
        assert_eq!(req["tools"].as_array().unwrap().contains(&search), expected);
        k.finish(turn, Decision::Renew);
    }
}
