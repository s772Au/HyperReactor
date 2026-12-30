use super::*;

#[test]
fn action_names_and_entry_filters_agree_for_each_alias() {
    for &entry in Builtin::ALL {
        for &name in builtin_core_names(entry) {
            assert!(
                action_entries(name).contains(&entry),
                "missing {entry:?} for {name}"
            );
        }
    }
    for tool in crate::host::assembly::core_tools() {
        let Some(name) = tool["name"].as_str() else {
            continue;
        };
        for &entry in action_entries(name) {
            assert!(
                builtin_core_names(entry).contains(&name),
                "missing {name} for {entry:?}"
            );
        }
    }
}

#[test]
fn projected_catalog_preserves_order_duplicates_and_original_grammar() {
    let full = json!({"type":"function","name":"tg","description":"original"});
    let search = json!({"type":"tool_search"});
    let click = json!({"type":"function","name":"click"});
    let hidden = json!({"type":"function","name":"old_handler"});
    let core = vec![
        hidden,
        json!({"type":"function","name":"drag","parameters":{
            "properties":{"x":{"type":"integer"},"y":{"type":"integer"},"id":{"type":"integer"}}
        }}),
        full.clone(),
        search.clone(),
        click.clone(),
        full.clone(),
    ];
    let point = CachePoint::committed(vec![], core.clone(), Protocol::Functions).unwrap();
    let mut recipe = Recipe {
        routes: vec![],
        advanced_tg: false,
        macro_only: false,
        tg_grammar: TgGrammar::RenewOnly,
        tg_base: TgGrammar::RenewOnly,
        point,
        search_enabled: false,
        blocks: vec![],
        core_tools: true,
        core_allowed: Some(Arc::new(BTreeSet::from([
            "tg".into(),
            "click".into(),
            "drag".into(),
        ]))),
        track_algorithms: None,
        menu_actions: vec!["drag".into()],
        anchor_node: None,
        pending_anchor: None,
    };
    let reduced = recipe.request_tools(false);
    assert_eq!(reduced.len(), 2);
    assert_eq!(reduced[0], reduced[1]);
    assert_eq!(
        reduced[0]["parameters"]["properties"]["cmd"]["enum"],
        json!(["+"])
    );
    recipe.tg_grammar = TgGrammar::RingDefault;
    let supervisor = crate::harness::schema_for(Exposure::for_ring(
        crate::contract::config::Ring::Supervisor,
    ));
    assert_eq!(
        recipe.request_tools(false),
        [supervisor.clone(), supervisor]
    );
    recipe.menu_actions.push("click".into());
    recipe.tg_grammar = TgGrammar::Full;
    assert_eq!(
        recipe.request_tools(true),
        [full.clone(), search, click, full]
    );
    assert_eq!(*recipe.point.core, core);
    recipe.core_tools = false;
    assert!(recipe.request_tools(true).is_empty());
}
