use super::*;
use crate::{Carried, State, Target, Turn};
use std::sync::Arc;

fn test_recipe(point: Arc<CachePoint>) -> Arc<Recipe> {
    Arc::new(Recipe {
        routes: vec![],
        advanced_tg: false,
        macro_only: false,
        tg_grammar: TgGrammar::RenewOnly,
        tg_base: TgGrammar::RenewOnly,
        point,
        search_enabled: false,
        blocks: vec![],
        core_tools: true,
        core_allowed: None,
        track_algorithms: None,
        menu_actions: vec![],
        anchor_node: None,
        pending_anchor: None,
    })
}

fn staged_fixture(sleep: bool) -> (Kernel, Handle, u64, Turn, Arc<CachePoint>, Arc<CachePoint>) {
    let mut k = Kernel::new(4);
    let parent = k.register(0, Rights::ALL).expect("parent slot");
    let child = k.register(1, Rights::ALL).expect("child slot");
    let old = CachePoint::committed(
        vec![json!({"role":"user","content":"seed"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    let parent_recipe = test_recipe(old.clone());
    let child_recipe = test_recipe(old.clone());
    let sequence = 42;
    let turn = Turn {
        fired_us: 0,
        opportunity_us: 0,
        evidence_us: None,
        evidence_deadline_us: None,
        evidence_generation: None,
        recipe: Some(Arc::clone(&parent_recipe)),
        renew_requested: false,
        collected: true,
        staged: true,
        macro_sent: false,
        source: parent,
        ring: Ring::Reactor,
        sequence,
        grace: false,
        target: Target::Llm,
        depth: 0,
        grant: None,
        signal: None,
        cancellation: None,
        carried: Arc::new(Carried {
            inference: Default::default(),
            config: None,
            caller: None,
        }),
    };
    k.slots[parent.slot].active = 1;
    k.slots[parent.slot].recipe = Some(parent_recipe);
    if sleep {
        // `sleep` stopped the parent's FIRE but retains COMMIT; only that
        // combination may activate an awaiting_commit_only child.
        k.slots[parent.slot].stopped = true;
        k.slots[parent.slot].rights.0 &= !Rights::FIRE.0;
    }
    k.slots[child.slot].state = State::Running;
    k.slots[child.slot].awaiting = Some((parent, sequence));
    k.slots[child.slot].awaiting_commit_only = sleep;
    k.slots[child.slot].recipe = Some(child_recipe);
    k.inflight.insert((parent, sequence), 0);
    let handle = k.slots[child.slot].recipe.as_ref().unwrap().point.clone();
    (k, parent, sequence, turn, old, handle)
}

#[test]
fn staged_children_stay_awaiting_until_the_branch_is_accepted_and_retire_on_handoff_failure() {
    for sleep in [false, true] {
        let (mut k, parent, _sequence, mut turn, old, _) = staged_fixture(sleep);
        let child = Handle {
            kernel: parent.kernel,
            slot: 1,
            generation: k.slots[1].generation,
        };
        let point = k
            .commit_branch_deferred_shared(
                &mut turn,
                vec![Arc::new(json!({"role":"assistant","content":"unarchived"}))],
            )
            .expect("branch point");
        assert!(
            turn.staged,
            "staged remains true until host acceptance (sleep={sleep})"
        );
        assert!(
            !turn.collected,
            "branch construction consumed the collected suffix (sleep={sleep})"
        );
        let s = &k.slots[child.slot];
        assert!(
            s.state == State::Running,
            "child still Running before acceptance (sleep={sleep})"
        );
        assert_eq!(
            s.awaiting,
            Some((parent, 42)),
            "child is still owned by the unaccepted parent turn"
        );
        assert_eq!(s.awaiting_commit_only, sleep);
        assert!(
            Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &old),
            "child must not point at the unarchived new point"
        );
        assert!(!Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &point));
        // Err-B path: handoff failed, so activate_staged_children is not called;
        // the ordinary failed-turn path retires still-staged children.
        k.fail(turn);
        assert_eq!(
            k.slots[parent.slot].active, 0,
            "parent in-flight slot released (sleep={sleep})"
        );
        let s = &k.slots[child.slot];
        assert!(
            s.state == State::Vacant,
            "unaccepted child retired (sleep={sleep})"
        );
        assert!(s.awaiting.is_none());
        assert!(!s.rights.contains(Rights::FIRE));
        assert!(
            Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &old),
            "retired child never adopted the unarchived point"
        );
        assert!(!Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &point));
    }
}

#[test]
fn accepted_branch_activates_new_and_sleep_children_on_the_new_point() {
    for sleep in [false, true] {
        let (mut k, parent, _sequence, mut turn, old, _) = staged_fixture(sleep);
        let child = Handle {
            kernel: parent.kernel,
            slot: 1,
            generation: k.slots[1].generation,
        };
        let point = k
            .commit_branch_deferred_shared(
                &mut turn,
                vec![Arc::new(json!({"role":"assistant","content":"accepted"}))],
            )
            .expect("branch point");
        k.activate_staged_children(&mut turn, &point);
        assert!(
            !turn.staged,
            "accepted commit clears staged (sleep={sleep})"
        );
        let s = &k.slots[child.slot];
        assert!(
            s.state == State::Running,
            "eligible child remains Running (sleep={sleep})"
        );
        assert!(s.awaiting.is_none());
        assert!(!s.awaiting_commit_only);
        assert!(s.rights.contains(Rights::FIRE));
        assert!(
            Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &point),
            "child binds only to the accepted point (sleep={sleep})"
        );
        assert!(!Arc::ptr_eq(&s.recipe.as_ref().unwrap().point, &old));
    }
}

#[test]
fn unchanged_menu_and_core_allowed_updates_do_not_clone_shared_recipes() {
    let mut k = Kernel::new(2);
    let h = k.register(0, Rights::ALL).expect("slot");
    let point = CachePoint::committed(
        vec![json!({"role":"user","content":"seed"})],
        vec![],
        Protocol::Functions,
    )
    .unwrap();
    let initial_allowed: Arc<BTreeSet<String>> = Arc::new(
        ["renew".to_owned(), "view".to_owned()]
            .into_iter()
            .collect(),
    );
    let recipe = Arc::new(Recipe {
        routes: vec![("macro_a@1".to_owned(), h)],
        advanced_tg: false,
        macro_only: true,
        tg_grammar: TgGrammar::RenewOnly,
        tg_base: TgGrammar::RenewOnly,
        point,
        search_enabled: false,
        blocks: vec![],
        core_tools: true,
        core_allowed: Some(Arc::clone(&initial_allowed)),
        track_algorithms: Some(Arc::new(vec!["yolo".to_owned()])),
        menu_actions: vec![],
        anchor_node: None,
        pending_anchor: None,
    });
    k.slots[h.slot].ring = Ring::Reactor;
    k.slots[h.slot].recipe = Some(Arc::clone(&recipe));

    // Simulate an in-flight turn holding a shared Arc<Recipe> clone.
    let mut inflight_turn = Turn {
        fired_us: 0,
        opportunity_us: 0,
        evidence_us: None,
        evidence_deadline_us: None,
        evidence_generation: None,
        recipe: Some(Arc::clone(&recipe)),
        renew_requested: false,
        collected: false,
        staged: false,
        macro_sent: false,
        source: h,
        ring: Ring::Reactor,
        sequence: 1,
        grace: false,
        target: Target::Llm,
        depth: 0,
        grant: None,
        signal: None,
        cancellation: None,
        carried: Arc::new(Carried {
            inference: Default::default(),
            config: None,
            caller: None,
        }),
    };

    // Equivalent sets/ops/tracks must preserve Arc::ptr_eq without COW cloning.
    let same_allowed = Arc::new(
        ["renew".to_owned(), "view".to_owned()]
            .into_iter()
            .collect(),
    );
    assert!(k.set_core_allowed(h, same_allowed));
    assert!(k.set_macro_selector_ops(h, &["macro_a@1".to_owned()]));
    assert!(!k.set_symbol_macro_offers(h, vec![]));
    k.refresh_turn_track_algorithms(&mut inflight_turn, Some(Arc::new(vec!["yolo".to_owned()])));
    let slot_recipe = k.slots[h.slot].recipe.as_ref().unwrap();
    assert!(Arc::ptr_eq(slot_recipe, &recipe));
    assert!(Arc::ptr_eq(
        slot_recipe.core_allowed.as_ref().unwrap(),
        &initial_allowed
    ));
    assert!(Arc::ptr_eq(inflight_turn.recipe.as_ref().unwrap(), &recipe));

    // Same invariant for Symbols macro offers on a second slot.
    let sym_h = k.register(1, Rights::ALL).expect("symbols slot");
    let sym_point = CachePoint::committed(
        vec![json!({"role":"user","content":"seed"})],
        vec![],
        Protocol::Symbols,
    )
    .unwrap();
    let offer = Offer::SymbolMacro {
        code: 'a',
        id: "tap".to_owned(),
        version: 1,
        label: "tap".to_owned(),
        rights: Rights::FIRE,
    };
    let sym_recipe = Arc::new(Recipe {
        routes: vec![],
        advanced_tg: false,
        macro_only: false,
        tg_grammar: TgGrammar::RenewOnly,
        tg_base: TgGrammar::RenewOnly,
        point: sym_point,
        search_enabled: false,
        blocks: vec![Block::Tools(vec![offer.clone()])],
        core_tools: true,
        core_allowed: None,
        track_algorithms: None,
        menu_actions: vec![],
        anchor_node: None,
        pending_anchor: None,
    });
    k.slots[sym_h.slot].recipe = Some(Arc::clone(&sym_recipe));
    assert!(k.set_symbol_macro_offers(sym_h, vec![offer]));
    assert!(Arc::ptr_eq(
        k.slots[sym_h.slot].recipe.as_ref().unwrap(),
        &sym_recipe
    ));
    assert!(k.set_symbol_macro_offers(sym_h, vec![]));
    assert!(!Arc::ptr_eq(
        k.slots[sym_h.slot].recipe.as_ref().unwrap(),
        &sym_recipe
    ));

    // An actual change COW-forks only the slot recipe, keeping the in-flight snapshot isolated.
    let changed_allowed = Arc::new(["renew".to_owned()].into_iter().collect());
    assert!(k.set_core_allowed(h, changed_allowed));
    let updated_recipe = k.slots[h.slot].recipe.as_ref().unwrap();
    assert!(!Arc::ptr_eq(updated_recipe, &recipe));
    assert!(Arc::ptr_eq(inflight_turn.recipe.as_ref().unwrap(), &recipe));
}
