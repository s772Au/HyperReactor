//! The field registry and the configuration tree agree in both directions.

use hyperreactor_kernel::contract::config::{
    BlockKind, BlockSpec, ConditionSpec, Detail, Edge, EditOp, Effort, ExternalSpec, FeedSpec,
    FeedWindow, FrameChangeSpec, GuardKind, GuardSpec, LatestWindow, MacroRef, Missed, Policy, ProgramRef, Protocol,
    RenewMode, Ring, Roi, RpmClass, SampleAt, Scale, Scope, SignalSpec, SourceKind, TargetKind,
    ToolSearch, TriggerConfig,
};
use hyperreactor_kernel::change::NoiseFilter;
use hyperreactor_kernel::contract::delta::leaves_of;
use hyperreactor_kernel::contract::field::{
    ALIASES, BudgetImpact, ChangeClass, FIELDS, FieldPath, FieldType, Index, NodeKind,
    OPTIONAL_NODES, Segment, aliases_covering, classify, covers, default_node, default_value,
    is_optional_node, leaves_under, lookup, resolve_alias, spec,
};
use hyperreactor_kernel::contract::validate::validate;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// An all-defaults tree: every list holds one default element and every
/// optional object is present with its own defaults.
fn all_defaults() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.condition = Some(ConditionSpec::default());
    config.source.signal = Some(SignalSpec::default());
    config.source.external = Some(ExternalSpec::default());
    config.source.frame_change = Some(FrameChangeSpec::default());
    config.target.program = Some(ProgramRef::default());
    config.target.r#macro = Some(MacroRef::default());
    config.input.blocks.push(BlockSpec::default());
    config.capture.feeds.push(FeedSpec {
        roi: Some(Roi::default()),
        window: FeedWindow {
            latest: Some(LatestWindow::default()),
            ..Default::default()
        },
        ..Default::default()
    });
    config.validity.guards.push(GuardSpec::default());
    config
}

fn tree_leaves() -> Vec<(FieldPath, Value)> {
    leaves_of(&all_defaults().to_value())
}

fn tree_paths() -> BTreeSet<String> {
    tree_leaves()
        .into_iter()
        .map(|(path, _)| path.wildcard().to_string())
        .collect()
}

fn registry_paths() -> BTreeSet<String> {
    FIELDS.iter().map(|spec| spec.path.to_string()).collect()
}

#[test]
fn registry_paths_are_canonical_and_unique() {
    let mut seen = BTreeSet::new();
    for spec in FIELDS {
        let path = FieldPath::parse(spec.path).expect("registry path parses");
        assert_eq!(path.to_string(), spec.path, "path is not canonical");
        assert!(seen.insert(spec.path), "duplicate registry path {}", spec.path);
        assert_eq!(
            lookup(&path).map(|s| s.path),
            Some(spec.path),
            "lookup of {} fails",
            spec.path
        );
    }
}

#[test]
fn every_tree_leaf_is_in_the_registry() {
    let registry = registry_paths();
    for (path, _) in tree_leaves() {
        let canonical = path.wildcard().to_string();
        assert!(
            registry.contains(&canonical),
            "tree leaf {path} ({canonical}) has no registry entry"
        );
        assert!(
            matches!(classify(&path), NodeKind::Leaf(_)),
            "{path} is not classified as a leaf"
        );
    }
}

#[test]
fn every_registry_entry_is_a_tree_leaf() {
    let tree = tree_paths();
    for spec in FIELDS {
        assert!(
            tree.contains(spec.path),
            "registry entry {} is not a leaf of the configuration tree",
            spec.path
        );
    }
}

#[test]
fn registry_and_tree_have_the_same_leaves() {
    assert_eq!(tree_paths(), registry_paths());
    // 98 leaves: the 91 previously registered (87 listed in
    // `docs/ARCHITECTURE.md` section 3 plus `input.blocks[*].text`,
    // `limits.budget.burst_ttl_ms`, `validity.guards[*].entry` and
    // `source.call_only`), plus the seven `view.*` policy fields of G-17.
    // 103 leaves: the 98 before P07 plus five source.frame_change.* leaves.
    assert_eq!(FIELDS.len(), 103);
}

#[test]
fn every_capped_list_is_a_node_of_the_tree() {
    use hyperreactor_kernel::contract::validate::LIST_CAPS;
    let expected = [
        ("input.blocks", 32),
        ("capture.feeds", 8),
        ("identity.labels", 32),
        ("input.tools.tail", 64),
        ("output.actions", 64),
        ("output.macros", 64),
        ("output.lifecycle", 64),
        ("capture.feeds[*].formats", 9),
        ("context.edit", 64),
        ("validity.guards", 16),
    ];
    assert_eq!(LIST_CAPS, expected);
    for (path, _) in LIST_CAPS {
        let parsed = FieldPath::parse(path).expect("parses");
        let kind = classify(&parsed);
        let is_list = matches!(kind, NodeKind::StructList)
            || matches!(kind, NodeKind::Leaf(spec) if matches!(spec.ty, FieldType::NameList | FieldType::Edits));
        assert!(is_list, "{path} is not a list of the tree");
    }
}

#[test]
fn the_change_classes_follow_the_revised_contract() {
    let class = |path: &str| spec(path).expect("registered").change;
    for path in ["identity.ring", "identity.owner", "identity.scope"] {
        assert_eq!(class(path), ChangeClass::NewGeneration, "{path}");
        assert!(spec(path).expect("registered").verbs.write, "{path}");
    }
    assert_eq!(class("lifecycle.grace"), ChangeClass::Immutable);
    assert_eq!(class("identity.id"), ChangeClass::Runtime);
    for path in ["source.kind", "target.kind"] {
        assert_eq!(class(path), ChangeClass::Drain, "{path}");
        assert!(class(path).editable_in_delta(), "{path}");
    }
    // The output protocol is bound to the immutable prefix and recipe: a set
    // delta cannot switch it; a different protocol needs a new binding.
    assert_eq!(class("inference.protocol"), ChangeClass::Immutable);
    assert!(!class("inference.protocol").editable_in_delta());
    assert!(!spec("inference.protocol").expect("registered").verbs.write);
    assert!(!ChangeClass::NewGeneration.editable_in_delta());
    assert!(!ChangeClass::Immutable.editable_in_delta());
    assert!(!ChangeClass::Runtime.editable_in_delta());
}

#[test]
fn optional_leaves_and_nodes_are_exactly_the_nullable_ones() {
    for spec in FIELDS {
        assert_eq!(spec.optional(), spec.default == "null", "{}", spec.path);
    }
    for path in [
        "identity.group",
        "source.period_ms",
        "limits.budget.burst",
        "limits.budget.burst_ttl_ms",
        "inference.model",
        "capture.feeds[*].window.fps",
    ] {
        assert!(spec(path).expect("registered").optional(), "{path}");
    }
    for path in [
        "identity.owner",
        "source.kind",
        "limits.budget.rpm_class",
        "capture.feeds[*].formats",
        "validity.guards[*].entry",
        "context.anchor",
    ] {
        assert!(!spec(path).expect("registered").optional(), "{path}");
    }

    // The optional object nodes are exactly the object nodes that are null in
    // a default tree.
    fn null_objects(prefix: FieldPath, value: &Value, out: &mut BTreeSet<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    let path = prefix.join_name(key);
                    if child.is_null() && matches!(classify(&path), NodeKind::Struct) {
                        out.insert(path.wildcard().to_string());
                    } else {
                        null_objects(path, child, out);
                    }
                }
            }
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    null_objects(prefix.join_index(i as u64), item, out);
                }
            }
            _ => {}
        }
    }
    let mut sample = TriggerConfig::default();
    sample.capture.feeds.push(FeedSpec::default());
    let mut found = BTreeSet::new();
    null_objects(FieldPath::root(), &sample.to_value(), &mut found);
    let declared: BTreeSet<String> = OPTIONAL_NODES.iter().map(|s| s.to_string()).collect();
    assert_eq!(found, declared);

    let p = |s: &str| FieldPath::parse(s).expect("parses");
    assert!(is_optional_node(&p("source.condition")));
    assert!(is_optional_node(&p("capture.feeds[2].roi")));
    assert!(is_optional_node(&p("capture.feeds[0].window.latest")));
    assert!(!is_optional_node(&p("source")));
    assert!(!is_optional_node(&p("context.rewind_gate")));
    assert!(!is_optional_node(&p("input.blocks")));
}

#[test]
fn top_level_sections_match_the_architecture() {
    let value = TriggerConfig::default().to_value();
    let keys: BTreeSet<&str> = value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "identity",
            "source",
            "schedule",
            "limits",
            "target",
            "inference",
            "context",
            "input",
            "capture",
            "view",
            "output",
            "validity",
            "lifecycle"
        ])
    );
}

#[test]
fn defaults_match_the_all_defaults_tree() {
    for (path, value) in tree_leaves() {
        let spec = lookup(&path).expect("leaf has a registry entry");
        assert_eq!(
            &value,
            &default_value(spec),
            "default of {} does not match the tree",
            spec.path
        );
        // A non-null default must have the declared type.
        if !default_value(spec).is_null() {
            assert!(
                spec.ty.accepts(&default_value(spec)),
                "default of {} is not a {}",
                spec.path,
                spec.ty.label()
            );
        }
    }
}

#[test]
fn every_field_has_a_source() {
    for spec in FIELDS {
        let text = spec.source.to_string();
        assert!(
            text.starts_with("用户原话 U")
                || text.starts_with("助手提议 A")
                || text.starts_with("助手提议 DESIGN.md:")
                || text.starts_with("早期提议 P")
                || text.starts_with("实现需要："),
            "{} has an unusable source: {text}",
            spec.path
        );
        if let hyperreactor_kernel::contract::field::Source::Implementation { reason } = spec.source
        {
            assert!(reason.len() >= 10, "{} needs a real reason", spec.path);
        }
        assert!(!spec.doc.is_empty(), "{} has no description", spec.path);
        assert!(!spec.rule.is_empty(), "{} has no validation rule", spec.path);
    }
}

#[test]
fn every_change_class_is_present_and_consistent() {
    for class in [
        ChangeClass::Immutable,
        ChangeClass::NewGeneration,
        ChangeClass::Drain,
        ChangeClass::Hot,
        ChangeClass::Runtime,
    ] {
        let count = FIELDS.iter().filter(|spec| spec.change == class).count();
        assert!(count > 0, "no field of class {class}");
    }
    for spec in FIELDS {
        assert_eq!(
            spec.change.editable_in_delta(),
            matches!(spec.change, ChangeClass::Drain | ChangeClass::Hot),
            "{}",
            spec.path
        );
        assert_eq!(
            spec.verbs.write,
            matches!(
                spec.change,
                ChangeClass::NewGeneration | ChangeClass::Drain | ChangeClass::Hot
            ),
            "{}",
            spec.path
        );
        assert!(spec.verbs.read, "{}", spec.path);
    }
}

#[test]
fn budget_impact_covers_period_count_source_target_and_quota() {
    let re_admit: BTreeSet<&str> = FIELDS
        .iter()
        .filter(|spec| spec.budget == BudgetImpact::ReAdmit)
        .map(|spec| spec.path)
        .collect();
    let expected: BTreeSet<&str> = [
        "source.kind",
        "source.first_ms",
        "source.period_ms",
        "source.jitter_ms",
        "schedule.missed",
        "schedule.max_catch_up",
        "limits.max_fires",
        "limits.budget.rpm_class",
        "limits.budget.burst",
        "limits.budget.burst_ttl_ms",
        "target.kind",
    ]
    .into_iter()
    .collect();
    assert_eq!(re_admit, expected);
}

fn check_enum<T>(values: &'static [&'static str])
where
    T: serde::Serialize + serde::de::DeserializeOwned + Default + PartialEq + std::fmt::Debug,
{
    let default = serde_json::to_value(T::default()).expect("serializes");
    let default = default.as_str().expect("an enum is a string").to_string();
    assert!(values.contains(&default.as_str()), "default {default} is not listed");
    for text in values {
        let parsed: T = serde_json::from_value(json!(text)).expect("listed value parses");
        assert_eq!(
            serde_json::to_value(parsed).expect("serializes"),
            json!(text),
            "serde name differs from the registry name"
        );
    }
    let unknown: Result<T, _> = serde_json::from_value(json!("__not_a_variant__"));
    assert!(unknown.is_err(), "an unlisted value must not parse");
}

#[test]
fn enum_values_round_trip_through_serde() {
    check_enum::<Ring>(Ring::VALUES);
    check_enum::<Scope>(Scope::VALUES);
    check_enum::<SourceKind>(SourceKind::VALUES);
    check_enum::<Edge>(Edge::VALUES);
    check_enum::<Missed>(Missed::VALUES);
    check_enum::<RpmClass>(RpmClass::VALUES);
    check_enum::<TargetKind>(TargetKind::VALUES);
    check_enum::<Policy>(Policy::VALUES);
    check_enum::<Effort>(Effort::VALUES);
    check_enum::<Protocol>(Protocol::VALUES);
    check_enum::<ToolSearch>(ToolSearch::VALUES);
    check_enum::<BlockKind>(BlockKind::VALUES);
    check_enum::<SampleAt>(SampleAt::VALUES);
    check_enum::<Scale>(Scale::VALUES);
    check_enum::<Detail>(Detail::VALUES);
    check_enum::<GuardKind>(GuardKind::VALUES);
    check_enum::<RenewMode>(RenewMode::VALUES);
    check_enum::<NoiseFilter>(NoiseFilter::VALUES);

    // The registry borrows each of these slices exactly once.
    let known: [&'static [&'static str]; 18] = [
        Ring::VALUES,
        Scope::VALUES,
        SourceKind::VALUES,
        Edge::VALUES,
        Missed::VALUES,
        RpmClass::VALUES,
        TargetKind::VALUES,
        Policy::VALUES,
        Effort::VALUES,
        Protocol::VALUES,
        ToolSearch::VALUES,
        BlockKind::VALUES,
        SampleAt::VALUES,
        Scale::VALUES,
        Detail::VALUES,
        GuardKind::VALUES,
        RenewMode::VALUES,
        NoiseFilter::VALUES,
    ];
    let mut counts = [0usize; 18];
    for spec in FIELDS {
        if let FieldType::Enum(values) = spec.ty {
            let index = known
                .iter()
                .position(|slice| *slice == values)
                .unwrap_or_else(|| panic!("{} lists an unknown enum", spec.path));
            counts[index] += 1;
        }
    }
    for (slice, count) in known.into_iter().zip(counts) {
        assert_eq!(
            count, 1,
            "enum slice {slice:?} must be registered exactly once"
        );
    }
}

#[test]
fn edit_operations_keep_the_archive_json_shape() {
    let ops: Vec<EditOp> = serde_json::from_value(json!([
        {"Keep": 1},
        {"Delete": 2},
        {"Edit": [4, "已核验，等待确认"]}
    ]))
    .expect("archive shape parses");
    assert_eq!(ops[0].count(), 1);
    assert_eq!(ops[1].count(), 2);
    assert_eq!(ops[2].count(), 4);
    assert_eq!(
        serde_json::to_value(&ops).expect("serializes"),
        json!([{"Keep": 1}, {"Delete": 2}, {"Edit": [4, "已核验，等待确认"]}])
    );
}

#[test]
fn paths_parse_and_normalize() {
    let path = FieldPath::parse("  input.blocks[ 007 ].text ").expect("parses");
    assert_eq!(path.to_string(), "input.blocks[7].text");
    assert_eq!(path.len(), 4);
    assert_eq!(
        path.segments(),
        [
            Segment::Name("input".into()),
            Segment::Name("blocks".into()),
            Segment::Index(Index::At(7)),
            Segment::Name("text".into())
        ]
    );
    assert_eq!(
        FieldPath::parse("capture.feeds[1].formats")
            .expect("parses")
            .to_string(),
        "capture.feeds[1].formats"
    );
    assert_eq!(
        FieldPath::parse("source.period_ms")
            .expect("parses")
            .wildcard()
            .to_string(),
        "source.period_ms"
    );
    assert_eq!(
        FieldPath::parse("input.blocks[*].text")
            .expect("parses")
            .wildcard()
            .to_string(),
        "input.blocks[*].text"
    );
}

#[test]
fn malformed_paths_are_rejected() {
    for bad in [
        "",
        "   ",
        ".source",
        "source.",
        "source..period_ms",
        "Source.period_ms",
        "source.period-ms",
        "source.period ms",
        "source.0",
        "0source",
        "[0].text",
        "input.blocks.[0].text",
        "input.blocks[]",
        "input.blocks[-1]",
        "input.blocks[1.5]",
        "input.blocks[1",
        "input.blocks[99999999999999999999999]",
        "input.blocks[0]text",
        "input.blocks[0].text.",
        "source.*",
    ] {
        assert!(
            FieldPath::parse(bad).is_err(),
            "`{bad}` must not parse"
        );
    }
    assert!(FieldPath::parse(&"a.".repeat(40)).is_err(), "too deep");
    let long = format!("a.{}", "b".repeat(300));
    assert!(FieldPath::parse(&long).is_err(), "too long");
}

#[test]
fn a_prefix_covers_its_sub_paths() {
    let p = |s: &str| FieldPath::parse(s).expect("parses");
    assert!(covers(&p("source"), &p("source.period_ms")));
    assert!(covers(&p("source.period_ms"), &p("source.period_ms")));
    assert!(covers(&p("input.blocks[0]"), &p("input.blocks[0].text")));
    assert!(covers(
        &p("input.blocks[*].text"),
        &p("input.blocks[3].text")
    ));
    assert!(covers(&p("input.blocks"), &p("input.blocks[0].text")));
    assert!(covers(&p("capture"), &p("capture.feeds[1].formats")));
    assert!(covers(&p("context.anchor"), &p("context.anchor")));

    assert!(!covers(&p("source.period_ms"), &p("source")));
    assert!(!covers(&p("source.period_ms"), &p("source.first_ms")));
    assert!(!covers(&p("input.blocks[1]"), &p("input.blocks[0].text")));
    assert!(!covers(&p("input.blocks[0].text"), &p("input.blocks[0]")));
    assert!(!covers(
        &p("input.blocks[0].text"),
        &p("input.blocks[0].source")
    ));
    assert!(!covers(&p("input.text"), &p("input.blocks[0].text")));
    assert!(!covers(&p("capture.feeds[*]"), &p("capture.feeds")));
    assert!(!covers(&p("capture.feeds[*].id"), &p("capture.feeds[0]")));
}

#[test]
fn aliases_resolve_and_cover() {
    let expected = [
        ("text", "input.blocks[*].text"),
        ("ms", "source.period_ms"),
        ("effort", "inference.effort"),
        ("capture", "capture"),
        ("tools", "input.tools"),
        ("tg", "target"),
        ("ctx", "context"),
        ("fresh", "validity"),
    ];
    assert_eq!(ALIASES.len(), expected.len());
    for (name, prefix) in expected {
        let path = resolve_alias(name).unwrap_or_else(|| panic!("alias {name} resolves"));
        assert_eq!(path.to_string(), prefix);
        assert!(resolve_alias("nope").is_none());
    }
    let p = |s: &str| FieldPath::parse(s).expect("parses");
    assert!(resolve_alias("text").expect("alias").covers(&p("input.blocks[2].text")));
    assert!(!resolve_alias("text").expect("alias").covers(&p("input.blocks[2].source")));
    assert!(resolve_alias("ms").expect("alias").covers(&p("source.period_ms")));
    assert!(!resolve_alias("ms").expect("alias").covers(&p("source.first_ms")));
    assert!(resolve_alias("capture").expect("alias").covers(&p("capture.feeds[0].roi.w")));
    assert!(resolve_alias("tg").expect("alias").covers(&p("target.program.function")));
    assert!(resolve_alias("ctx").expect("alias").covers(&p("context.rewind_gate.tokens")));
    assert!(resolve_alias("fresh").expect("alias").covers(&p("validity.guards[0].kind")));
    assert!(resolve_alias("tools").expect("alias").covers(&p("input.tools.tail")));

    let names = |path: &str| -> Vec<&'static str> {
        aliases_covering(&p(path)).map(|a| a.name).collect()
    };
    assert_eq!(names("input.blocks[0].text"), ["text"]);
    assert_eq!(names("source.period_ms"), ["ms"]);
    assert_eq!(names("inference.effort"), ["effort"]);
    assert_eq!(names("capture.feeds[0].formats"), ["capture"]);
    assert_eq!(names("input.tools.core"), ["tools"]);
    assert_eq!(names("target.policy"), ["tg"]);
    assert_eq!(names("context.follow"), ["ctx"]);
    assert_eq!(names("validity.max_age_ms"), ["fresh"]);
    assert!(names("source.at_ms").is_empty());
}

#[test]
fn nodes_are_classified_by_the_registry() {
    let p = |s: &str| FieldPath::parse(s).expect("parses");
    assert!(matches!(classify(&p("source.period_ms")), NodeKind::Leaf(_)));
    assert!(matches!(classify(&p("source")), NodeKind::Struct));
    assert!(matches!(classify(&p("source.condition")), NodeKind::Struct));
    assert!(matches!(classify(&p("input.blocks")), NodeKind::StructList));
    assert!(matches!(classify(&p("input.blocks[4]")), NodeKind::Struct));
    assert!(matches!(classify(&p("input.blocks[4].text")), NodeKind::Leaf(_)));
    assert!(matches!(
        classify(&p("capture.feeds[1].formats")),
        NodeKind::Leaf(_)
    ));
    assert!(matches!(
        classify(&p("capture.feeds[1].window.latest.count")),
        NodeKind::Leaf(_)
    ));
    assert_eq!(classify(&p("source.temperature")), NodeKind::Unknown);
    assert_eq!(classify(&p("nope")), NodeKind::Unknown);
    assert_eq!(classify(&FieldPath::root()), NodeKind::Struct);
    assert_eq!(spec("limits.budget.burst").map(|s| s.path), Some("limits.budget.burst"));
    assert_eq!(
        spec("input.blocks[3].text").map(|s| s.path),
        Some("input.blocks[*].text")
    );
    assert_eq!(
        spec("capture.feeds[*].formats").map(|s| s.path),
        Some("capture.feeds[*].formats")
    );
    assert!(spec("limits.budget.nope").is_none());
    assert!(spec("not a path").is_none());
    assert!(spec("").is_none());
}

#[test]
fn every_list_node_has_a_default_element() {
    let mut lists = BTreeSet::new();
    for spec in FIELDS {
        let path = FieldPath::parse(spec.path).expect("parses");
        for (k, segment) in path.segments().iter().enumerate() {
            if matches!(segment, Segment::Index(_)) {
                lists.insert(FieldPath::from_segments(path.segments()[..k].to_vec()).to_string());
            }
        }
    }
    assert_eq!(
        lists,
        BTreeSet::from([
            "capture.feeds".to_string(),
            "input.blocks".to_string(),
            "validity.guards".to_string()
        ])
    );
    for list in &lists {
        let path = FieldPath::parse(list).expect("parses");
        let element = TriggerConfig::default_list_element(&path).expect("default element");
        let mut leaves = Vec::new();
        hyperreactor_kernel::contract::delta::walk(&path.join_index(0), &element, &mut leaves);
        assert!(!leaves.is_empty(), "{list} default element has leaves");
        for (leaf, value) in leaves {
            let spec = lookup(&leaf).expect("leaf is registered");
            assert_eq!(value, default_value(spec), "{leaf}");
        }
    }
    assert!(TriggerConfig::default_list_element(&FieldPath::parse("source").expect("parses")).is_none());
}

#[test]
fn the_all_defaults_tree_is_internally_consistent() {
    // Optional objects are present, so the tree is not a valid configuration
    // (for example `source.condition` exists next to kind=once), but every
    // leaf must still be reachable through the typed accessors.
    let config = all_defaults();
    let value = config.to_value();
    for spec in FIELDS {
        let path = FieldPath::parse(spec.path).expect("parses");
        let concrete = FieldPath::from_segments(
            path.segments()
                .iter()
                .map(|s| match s {
                    Segment::Index(_) => Segment::Index(Index::At(0)),
                    other => other.clone(),
                })
                .collect(),
        );
        assert_eq!(
            config.leaf(&concrete).as_ref(),
            concrete.get(&value),
            "{}",
            spec.path
        );
    }
    // A default configuration is a skeleton: it does not validate.
    assert!(validate(&TriggerConfig::default()).is_err());
}

#[test]
fn path_parse_boundaries_follow_the_limits() {
    let depth_ok = vec!["a"; FieldPath::MAX_DEPTH].join(".");
    let parsed = FieldPath::parse(&depth_ok).expect("maximum depth parses");
    assert_eq!(parsed.len(), FieldPath::MAX_DEPTH);
    let depth_bad = vec!["a"; FieldPath::MAX_DEPTH + 1].join(".");
    assert_eq!(
        FieldPath::parse(&depth_bad)
            .expect_err("too deep")
            .to_string(),
        "field path is too deep"
    );

    let longest = "a".repeat(FieldPath::MAX_LEN);
    let parsed = FieldPath::parse(&longest).expect("maximum length parses");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed.segments()[0], Segment::Name(longest));
    let too_long = "a".repeat(FieldPath::MAX_LEN + 1);
    assert_eq!(
        FieldPath::parse(&too_long)
            .expect_err("too long")
            .to_string(),
        "field path is too long"
    );

    let max_index = format!("input.blocks[{}]", u64::MAX);
    assert_eq!(
        FieldPath::parse(&max_index)
            .expect("max index parses")
            .to_string(),
        max_index
    );
    for bad in [
        "input.blocks[18446744073709551616]",
        "input.blocks[ ]",
        "input.blocks[+]",
    ] {
        assert!(FieldPath::parse(bad).is_err(), "`{bad}` must not parse");
    }
    assert_eq!(
        FieldPath::parse("capture.feeds[ 0042 ].formats")
            .expect("parses")
            .to_string(),
        "capture.feeds[42].formats"
    );
}

#[test]
fn field_type_labels_and_shape_checks() {
    assert_eq!(FieldType::Str.label(), "string");
    assert_eq!(FieldType::Name.label(), "name");
    assert_eq!(FieldType::Enum(&["a", "b"]).label(), "enum(a|b)");
    assert_eq!(FieldType::Uint.label(), "uint");
    assert_eq!(FieldType::Int.label(), "int");
    assert_eq!(FieldType::Bool.label(), "bool");
    assert_eq!(FieldType::Float.label(), "float");
    assert_eq!(FieldType::NameList.label(), "name[]");
    assert_eq!(FieldType::IntPair.label(), "int[2]");
    assert_eq!(FieldType::Object.label(), "object");
    assert_eq!(FieldType::Edits.label(), "edit[]");

    for ty in [FieldType::Str, FieldType::Name] {
        assert!(ty.accepts(&json!("source.period_ms")));
        assert!(ty.accepts(&json!("")));
        assert!(!ty.accepts(&json!(1)));
        assert!(!ty.accepts(&json!(null)));
        assert!(!ty.accepts(&json!(["text"])));
    }

    const CHOICES: &[&str] = &["off", "standard", "strict"];
    let choice = FieldType::Enum(CHOICES);
    assert!(choice.accepts(&json!("standard")));
    assert!(!choice.accepts(&json!("bogus")));
    assert!(!choice.accepts(&json!(1)));
    assert!(!choice.accepts(&json!(null)));

    assert!(FieldType::Uint.accepts(&json!(0)));
    assert!(FieldType::Uint.accepts(&json!(u64::MAX)));
    assert!(!FieldType::Uint.accepts(&json!(-1)));
    assert!(!FieldType::Uint.accepts(&json!(1.5)));
    assert!(!FieldType::Uint.accepts(&json!("1")));

    assert!(FieldType::Int.accepts(&json!(i64::MIN)));
    assert!(FieldType::Int.accepts(&json!(i64::MAX)));
    assert!(!FieldType::Int.accepts(&json!(u64::MAX)));
    assert!(!FieldType::Int.accepts(&json!(-1.5)));
    assert!(!FieldType::Int.accepts(&json!("-1")));

    assert!(FieldType::Bool.accepts(&json!(true)));
    assert!(FieldType::Bool.accepts(&json!(false)));
    assert!(!FieldType::Bool.accepts(&json!(1)));
    assert!(!FieldType::Bool.accepts(&json!("true")));

    assert!(FieldType::Float.accepts(&json!(0.5)));
    assert!(FieldType::Float.accepts(&json!(-2.5)));
    assert!(FieldType::Float.accepts(&json!(5)));
    assert!(!FieldType::Float.accepts(&json!("0.5")));
    assert!(!FieldType::Float.accepts(&json!(null)));
    assert!(!FieldType::Float.accepts(&json!(true)));

    assert!(FieldType::NameList.accepts(&json!([])));
    assert!(FieldType::NameList.accepts(&json!(["raw", "grid"])));
    assert!(!FieldType::NameList.accepts(&json!([1])));
    assert!(!FieldType::NameList.accepts(&json!("raw")));
    assert!(!FieldType::NameList.accepts(&json!({})));

    assert!(FieldType::IntPair.accepts(&json!([1, 2])));
    assert!(FieldType::IntPair.accepts(&json!([-3, 0])));
    assert!(!FieldType::IntPair.accepts(&json!([1])));
    assert!(!FieldType::IntPair.accepts(&json!([1, 2, 3])));
    assert!(!FieldType::IntPair.accepts(&json!([1, "2"])));
    assert!(!FieldType::IntPair.accepts(&json!([u64::MAX, 0])));

    assert!(FieldType::Object.accepts(&json!({})));
    assert!(FieldType::Object.accepts(&json!({"foreground_window": "unchanged"})));
    assert!(!FieldType::Object.accepts(&json!([])));
    assert!(!FieldType::Object.accepts(&json!(null)));

    assert!(FieldType::Edits.accepts(&json!([])));
    assert!(FieldType::Edits.accepts(&json!([
        {"Keep": 1},
        {"Delete": 2},
        {"Edit": [4, "已核验，等待确认"]}
    ])));
    assert!(!FieldType::Edits.accepts(&json!({"Keep": 1})));
    assert!(!FieldType::Edits.accepts(&json!([{"Keep": 1}, {"Nope": 2}])));
    assert!(!FieldType::Edits.accepts(&json!([{"Delete": "two"}])));
    assert!(!FieldType::Edits.accepts(&json!([{"Edit": [4]}])));
    assert!(!FieldType::Edits.accepts(&json!([{"Edit": [4, 5]}])));
}

#[test]
fn path_join_parent_and_match_helpers() {
    let p = |s: &str| FieldPath::parse(s).expect("parses");
    let root = FieldPath::root();
    assert!(root.is_empty());
    assert_eq!(root.len(), 0);
    assert_eq!(root.to_string(), "");
    assert_eq!(root.parent(), None);
    assert_eq!(root.join_name("source"), p("source"));

    let blocks = p("input.blocks");
    let concrete = blocks.join_index(3);
    assert_eq!(concrete.to_string(), "input.blocks[3]");
    assert_eq!(concrete.parent(), Some(blocks.clone()));
    let wildcard = blocks.join_any();
    assert_eq!(wildcard.to_string(), "input.blocks[*]");
    let leaf = wildcard.join_name("text");
    assert_eq!(leaf.to_string(), "input.blocks[*].text");
    assert_eq!(leaf.parent(), Some(wildcard.clone()));
    assert_eq!(leaf.wildcard(), leaf);

    assert_eq!(
        p("input.blocks[2].text").parent(),
        Some(p("input.blocks[2]"))
    );
    assert_eq!(p("input.blocks[2]").parent(), Some(p("input.blocks")));
    assert_eq!(p("input.blocks").parent(), Some(p("input")));
    assert_eq!(p("input").parent(), Some(FieldPath::root()));
    assert_eq!(FieldPath::root().parent(), None);

    let parsed = p("capture.feeds[7].formats");
    assert_eq!(FieldPath::from_segments(parsed.segments().to_vec()), parsed);
    assert_eq!(blocks.join_index(0).len(), 3);

    assert!(p("input.blocks[*].text").matches(&p("input.blocks[3].text")));
    assert!(p("input.blocks[3].text").matches(&p("input.blocks[*].text")));
    assert!(p("capture.feeds[*].formats").matches(&p("capture.feeds[*].formats")));
    assert!(!p("capture.feeds[0].formats").matches(&p("capture.feeds[1].formats")));
    assert!(!p("input.blocks[3].text").matches(&p("input.blocks[3].source")));
    assert!(!p("input.blocks[3].text").matches(&p("input.blocks[3]")));
    assert!(!p("input.blocks[3]").matches(&p("input.blocks[3].text")));
    assert!(!FieldPath::root().matches(&p("source")));
    assert!(FieldPath::root().matches(&FieldPath::root()));
    let index_as_name = FieldPath::from_segments(vec![
        Segment::Name("input".into()),
        Segment::Name("blocks".into()),
        Segment::Name("3".into()),
    ]);
    assert!(!p("input.blocks[3]").matches(&index_as_name));
    assert!(!index_as_name.matches(&p("input.blocks[3]")));

    assert!(p("input.blocks").compatible_prefix(&p("input.blocks[3].text")));
    assert!(p("input.blocks[3]").compatible_prefix(&p("input.blocks[*].text")));
    assert!(p("input.blocks[3]").compatible_prefix(&p("input.blocks[3]")));
    assert!(!p("input.blocks[3]").compatible_prefix(&p("input.blocks[4]")));
    assert!(!p("source.period_ms").compatible_prefix(&p("source")));
    assert!(!p("source").compatible_prefix(&p("target")));
    assert!(!index_as_name.compatible_prefix(&p("input.blocks[3]")));

    // `covers` is a permission test: a concrete prefix does not cover `[*]`.
    assert!(p("input.blocks[*]").covers(&p("input.blocks[3].text")));
    assert!(!p("input.blocks[3]").covers(&p("input.blocks[*].text")));
    assert!(!p("input.blocks[3].text").covers(&p("input.blocks[*].text")));
    assert!(p("input.blocks[3].text").compatible_prefix(&p("input.blocks[*].text")));
}

#[test]
fn path_get_and_get_mut_follow_concrete_paths_only() {
    let p = |s: &str| FieldPath::parse(s).expect("parses");
    let mut tree = json!({
        "input": {"blocks": [{"text": "first"}, {"text": "second"}]},
        "limits": {"budget": {"rpm_class": "shared", "burst": null}}
    });
    assert_eq!(FieldPath::root().get(&tree), Some(&tree));
    assert_eq!(p("input.blocks[1].text").get(&tree), Some(&json!("second")));
    assert_eq!(
        p("input.blocks").get(&tree),
        Some(&json!([{"text": "first"}, {"text": "second"}]))
    );
    assert_eq!(
        p("limits.budget.rpm_class").get(&tree),
        Some(&json!("shared"))
    );
    assert_eq!(p("limits.budget.burst").get(&tree), Some(&Value::Null));
    assert_eq!(p("limits.budget.nope").get(&tree), None);
    assert_eq!(p("input.blocks[2].text").get(&tree), None);
    assert_eq!(p("input.blocks[0].missing").get(&tree), None);
    assert_eq!(p("limits.budget.rpm_class.deep").get(&tree), None);
    assert_eq!(p("input.blocks[*].text").get(&tree), None);
    assert_eq!(
        p("input.blocks[18446744073709551615].text").get(&tree),
        None
    );

    let slot = p("input.blocks[1].text")
        .get_mut(&mut tree)
        .expect("leaf exists");
    *slot = json!("edited");
    assert_eq!(p("input.blocks[1].text").get(&tree), Some(&json!("edited")));
    assert_eq!(p("input.blocks[0].text").get(&tree), Some(&json!("first")));

    let budget = p("limits.budget")
        .get_mut(&mut tree)
        .expect("object exists");
    *budget = json!({"rpm_class": "reserved"});
    assert_eq!(
        p("limits.budget").get(&tree),
        Some(&json!({"rpm_class": "reserved"}))
    );
    assert!(p("input.blocks[*].text").get_mut(&mut tree).is_none());
    assert!(p("input.blocks[9].text").get_mut(&mut tree).is_none());
    assert!(p("input.blocks[0].missing").get_mut(&mut tree).is_none());
    assert!(p("input.missing").get_mut(&mut tree).is_none());
}

#[test]
fn leaves_under_and_default_node_follow_registry_structure() {
    let p = |s: &str| FieldPath::parse(s).expect("parses");
    let all: Vec<&str> = leaves_under(&FieldPath::root()).map(|s| s.path).collect();
    let registry: Vec<&str> = FIELDS.iter().map(|s| s.path).collect();
    assert_eq!(all, registry);

    let condition: Vec<&str> = leaves_under(&p("source.condition"))
        .map(|s| s.path)
        .collect();
    assert_eq!(
        condition,
        [
            "source.condition.ref",
            "source.condition.edge",
            "source.condition.cooldown_ms"
        ]
    );

    let feed_wild: Vec<&str> = leaves_under(&p("capture.feeds[*]"))
        .map(|s| s.path)
        .collect();
    let feed_concrete: Vec<&str> = leaves_under(&p("capture.feeds[4]"))
        .map(|s| s.path)
        .collect();
    assert_eq!(feed_wild, feed_concrete);
    assert_eq!(feed_wild.len(), 17);
    assert!(feed_wild.contains(&"capture.feeds[*].formats"));
    assert!(feed_wild.contains(&"capture.feeds[*].window.latest.count"));

    assert_eq!(
        leaves_under(&p("source.period_ms"))
            .map(|s| s.path)
            .collect::<Vec<_>>(),
        ["source.period_ms"]
    );
    assert_eq!(leaves_under(&p("source.nope")).count(), 0);
    assert_eq!(leaves_under(&p("source.period_ms.deeper")).count(), 0);

    assert_eq!(
        default_node(&p("limits.budget")),
        Some(json!({
            "rpm_class": "shared",
            "burst": null,
            "burst_ttl_ms": null
        }))
    );
    assert_eq!(
        default_node(&p("context.rewind_gate")),
        Some(json!({"tokens": null, "bytes": null, "turns": null}))
    );
    assert_eq!(
        default_node(&p("source.condition")),
        Some(json!({"ref": "", "edge": "rising", "cooldown_ms": 0}))
    );
    assert_eq!(
        default_node(&p("source")),
        Some(json!({
            "kind": "once",
            "at_ms": null,
            "first_ms": null,
            "period_ms": null,
            "jitter_ms": null,
            "call_only": null
        }))
    );
    assert_eq!(
        default_node(&p("target")),
        Some(json!({
            "kind": "llm",
            "policy": "inherit",
            "exclusive_instance": false
        }))
    );
    let block = json!({
        "kind": "text",
        "text": "",
        "source": null,
        "params": {},
        "preroll_ms": 0,
        "sample_at": "latest",
        "max_age_ms": null,
        "enabled": true
    });
    assert_eq!(default_node(&p("input.blocks[0]")), Some(block.clone()));
    assert_eq!(default_node(&p("input.blocks[*]")), Some(block));
    assert_eq!(
        default_node(&p("capture.feeds[0].window.latest")),
        Some(json!({"count": 2, "max_age_ms": 1000}))
    );
    assert_eq!(
        default_node(&p("capture.feeds[*]")),
        Some(json!({
            "id": 0,
            "scale": "device",
            "window": {
                "at_ms": null,
                "range_ms": null,
                "fps": null,
                "preroll_ms": null
            },
            "formats": ["raw"],
            "quality": 90,
            "detail": "high",
            "max_frames": 64,
            "max_bytes": 201326592
        }))
    );
    assert_eq!(default_node(&FieldPath::root()), None);
    assert_eq!(default_node(&p("input")), None);
    assert_eq!(default_node(&p("capture")), None);
    assert_eq!(default_node(&p("limits.budget.rpm_class")), None);
    assert_eq!(default_node(&p("limits.budget.nope")), None);
}
