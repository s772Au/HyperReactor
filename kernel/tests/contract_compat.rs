//! Conversions from the legacy trigger and from the browser host's route.

use hyperreactor_kernel::Kernel;
use hyperreactor_kernel::contract::compat::{Unmapped, from_legacy_trigger};
use hyperreactor_kernel::contract::config::{
    Edge, KERNEL_PROGRAM_ID, Policy, RpmClass, SourceKind, TargetKind, TriggerConfig,
};
use hyperreactor_kernel::contract::validate::validate;
use hyperreactor_kernel::entries::{Access, Builtin, Entry};
use hyperreactor_kernel::programs::{Limits as ProgramLimits, Policy as LegacyPolicy};
use hyperreactor_kernel::triggers::{Source, Target, Trigger};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

fn trigger(source: Source, target: Target) -> Trigger {
    Trigger {
        target,
        source,
        expires_us: 60_000_000,
        max_fires: NonZeroU32::new(30).expect("non-zero"),
        policy: None,
    }
}

fn periodic_source() -> Source {
    Source::Periodic {
        first_us: 2_000_000,
        period_us: NonZeroU64::new(100_000).expect("non-zero"),
    }
}

fn lost(fields: &[Unmapped], field: &str) -> bool {
    fields.iter().any(|u| u.field == field)
}

fn exported_function() -> Target {
    let mut kernel = Kernel::new(4);
    assert!(kernel.install_program(
        17,
        ProgramLimits {
            concurrency: NonZeroUsize::new(4).expect("non-zero"),
            pending_per_trigger: NonZeroUsize::new(8).expect("non-zero"),
            default: LegacyPolicy::Parallel,
            rights: hyperreactor_kernel::Rights::ALL,
        }
    ));
    kernel
        .export(
            17,
            "predict",
            Entry {
                access: Access::Concurrent(NonZeroUsize::new(4).expect("non-zero")),
                default: LegacyPolicy::Parallel,
                rights: hyperreactor_kernel::Rights::ALL,
            },
        )
        .expect("exported")
}

#[test]
fn the_five_legacy_sources_map_to_the_five_kinds() {
    // once
    let (config, lost_fields) = from_legacy_trigger(&trigger(
        Source::Once { at_us: 1_500_000 },
        Target::Llm,
    ));
    assert_eq!(config.source.kind, SourceKind::Once);
    assert_eq!(config.source.at_ms, Some(1_500));
    assert!(!lost(&lost_fields, "source.at_ms"), "exact milliseconds are not lossy");
    assert_eq!(validate(&config), Ok(()));

    // once with a sub-millisecond remainder
    let (config, lost_fields) = from_legacy_trigger(&trigger(
        Source::Once { at_us: 1_500_500 },
        Target::Llm,
    ));
    assert_eq!(config.source.at_ms, Some(1_500));
    assert!(lost(&lost_fields, "source.at_ms"));

    // periodic
    let (config, lost_fields) = from_legacy_trigger(&trigger(periodic_source(), Target::Llm));
    assert_eq!(config.source.kind, SourceKind::Periodic);
    assert_eq!(config.source.first_ms, Some(2_000));
    assert_eq!(config.source.period_ms, Some(100));
    assert_eq!(config.limits.budget.rpm_class, RpmClass::Reserved);
    assert!(!lost(&lost_fields, "source.period_ms"));
    assert!(!lost(&lost_fields, "source.first_ms"));
    assert_eq!(validate(&config), Ok(()));

    // periodic shorter than a millisecond is rounded up, never down
    let (config, lost_fields) = from_legacy_trigger(&trigger(
        Source::Periodic {
            first_us: 0,
            period_us: NonZeroU64::new(500).expect("non-zero"),
        },
        Target::Llm,
    ));
    assert_eq!(config.source.period_ms, Some(1));
    assert!(lost(&lost_fields, "source.period_ms"));

    // condition
    let (config, lost_fields) = from_legacy_trigger(&trigger(
        Source::Condition { cooldown_us: 250_000 },
        Target::Llm,
    ));
    assert_eq!(config.source.kind, SourceKind::Condition);
    let condition = config.source.condition.as_ref().expect("condition object");
    assert_eq!(condition.r#ref, "");
    assert_eq!(condition.edge, Edge::Rising);
    assert_eq!(condition.cooldown_ms, 250);
    assert!(lost(&lost_fields, "source.condition.ref"));
    assert!(validate(&config).is_err(), "the host must name the condition");

    // signal
    let (config, lost_fields) = from_legacy_trigger(&trigger(Source::Signal, Target::Llm));
    assert_eq!(config.source.kind, SourceKind::Signal);
    assert_eq!(config.source.signal.as_ref().expect("signal object").name, "");
    assert!(lost(&lost_fields, "source.signal.name"));
    assert!(validate(&config).is_err(), "the host must name the signal");

    // external
    let (config, lost_fields) = from_legacy_trigger(&trigger(Source::External, Target::Llm));
    assert_eq!(config.source.kind, SourceKind::External);
    assert_eq!(
        config.source.external.as_ref().expect("external object").channel,
        ""
    );
    assert!(lost(&lost_fields, "source.external.channel"));
    assert!(validate(&config).is_err(), "the host must name the channel");
}

#[test]
fn the_four_legacy_targets_map_to_the_target_tree() {
    // llm
    let (config, lost_fields) = from_legacy_trigger(&trigger(periodic_source(), Target::Llm));
    assert_eq!(config.target.kind, TargetKind::Llm);
    assert!(config.target.program.is_none());
    assert!(config.target.r#macro.is_none());
    assert_eq!(config.target.policy, Policy::Inherit);
    assert!(!lost(&lost_fields, "target.program.function"));

    // program id without a function
    let (config, lost_fields) =
        from_legacy_trigger(&trigger(periodic_source(), Target::Program(17)));
    assert_eq!(config.target.kind, TargetKind::Program);
    let program = config.target.program.as_ref().expect("program object");
    assert_eq!(program.id, 17);
    assert_eq!(program.version, None);
    assert_eq!(program.function, "");
    assert!(lost(&lost_fields, "target.program.function"));
    assert!(validate(&config).is_err(), "the host must name the function");
    // A program round draws no model quota.
    assert_eq!(config.limits.budget.rpm_class, RpmClass::Shared);

    // named function of a program
    let function = exported_function();
    assert!(matches!(function, Target::Function(_)));
    let (config, lost_fields) = from_legacy_trigger(&trigger(periodic_source(), function));
    assert_eq!(config.target.kind, TargetKind::Program);
    let program = config.target.program.as_ref().expect("program object");
    assert_eq!(program.id, 17);
    assert_eq!(program.function, "");
    assert!(lost(&lost_fields, "target.program.function"));

    // Kernel Program
    let (config, lost_fields) =
        from_legacy_trigger(&trigger(periodic_source(), Target::Kernel(Builtin::Click)));
    assert_eq!(config.target.kind, TargetKind::Program);
    let program = config.target.program.as_ref().expect("program object");
    assert_eq!(program.id, KERNEL_PROGRAM_ID);
    assert_eq!(program.id, u64::MAX);
    assert_eq!(program.function, "click");
    assert!(!lost(&lost_fields, "target.program.function"));
}

#[test]
fn policy_expiry_and_fire_count_map_exactly() {
    for (legacy, expected) in [
        (None, Policy::Inherit),
        (Some(LegacyPolicy::Ordered), Policy::Ordered),
        (Some(LegacyPolicy::Latest), Policy::Latest),
        (Some(LegacyPolicy::Parallel), Policy::Parallel),
    ] {
        let mut t = trigger(periodic_source(), Target::Program(17));
        t.policy = legacy;
        let (config, _) = from_legacy_trigger(&t);
        assert_eq!(config.target.policy, expected);
    }

    let (config, _) = from_legacy_trigger(&trigger(periodic_source(), Target::Llm));
    assert_eq!(config.limits.max_fires, Some(30));
    assert_eq!(config.limits.expires_at_us, Some(60_000_000));
    assert!(config.is_bounded());

    // The browser host used u64::MAX for "never expires".
    let mut t = trigger(periodic_source(), Target::Llm);
    t.expires_us = u64::MAX;
    t.max_fires = NonZeroU32::new(1).expect("non-zero");
    let (config, _) = from_legacy_trigger(&t);
    assert_eq!(config.limits.expires_at_us, None);
    assert_eq!(config.limits.max_fires, Some(1));
    assert_eq!(validate(&config), Ok(()));
}

#[test]
fn what_the_legacy_trigger_does_not_carry_is_listed() {
    let (config, lost_fields) = from_legacy_trigger(&trigger(periodic_source(), Target::Llm));
    for field in ["context.anchor", "input.blocks", "capture.feeds", "inference"] {
        assert!(lost(&lost_fields, field), "{field} is not listed");
    }
    assert_eq!(lost_fields.len(), 4, "a periodic model trigger loses nothing else");
    // Everything else stays at the registry defaults.
    assert_eq!(config, {
        let mut expected = TriggerConfig::default();
        expected.source.kind = SourceKind::Periodic;
        expected.source.first_ms = Some(2_000);
        expected.source.period_ms = Some(100);
        expected.limits.max_fires = Some(30);
        expected.limits.expires_at_us = Some(60_000_000);
        expected.limits.budget.rpm_class = RpmClass::Reserved;
        expected
    });
    for u in &lost_fields {
        assert!(!u.reason.is_empty());
    }
}

#[cfg(feature = "browser-host")]
mod route {
    use hyperreactor_kernel::contract::compat::CompatError;
    use hyperreactor_kernel::contract::compat::route::{BrowserRoute, from_browser_route};
    use hyperreactor_kernel::contract::config::{
        BlockKind, Effort, Ring, RpmClass, SourceKind, TargetKind, TriggerConfig,
    };
    use hyperreactor_kernel::inference::Effort as LegacyEffort;
    use serde_json::{Value, json};

    const FULL: &str = r#"{
        "kind": "query",
        "program": true,
        "macro_only": true,
        "actions": ["select", "track"],
        "ring": 1,
        "query": "SELECT cp,pos,body FROM items LIMIT 3",
        "source": 0,
        "period_ms": 100,
        "pre_ms": 1000,
        "frames": 4,
        "ttl_ms": 30000,
        "rewind_after": 3,
        "effort": "low",
        "follow": true
    }"#;

    fn full() -> BrowserRoute {
        BrowserRoute::from_json(FULL).expect("the full route parses")
    }

    fn has(fields: &[hyperreactor_kernel::contract::compat::Unmapped], field: &str) -> bool {
        fields.iter().any(|u| u.field == field)
    }

    #[test]
    fn the_mirror_matches_the_private_struct_in_browser_rs() {
        // `browser::Route` is private, so the conversion works on a structural
        // mirror. This test fails as soon as the real struct, or its serde
        // attributes, change.
        let source = include_str!("../src/browser.rs");
        let start = source.find("struct Route {").expect("browser.rs has struct Route");

        let mut struct_attrs = Vec::new();
        for line in source[..start].lines().rev() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some(inner) = serde_inner(line) else {
                break;
            };
            struct_attrs.push(inner.to_string());
        }
        struct_attrs.reverse();
        assert_eq!(struct_attrs, [BrowserRoute::SERDE_ATTRS.to_string()]);

        let body = &source[start..];
        let end = body.find("\n}").expect("the struct is closed");
        let mut real = Vec::new();
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        for line in body[..end].lines().skip(1) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(inner) = serde_inner(line) {
                pending.push(inner.to_string());
                continue;
            }
            let (name, ty) = line
                .trim_end_matches(',')
                .split_once(':')
                .expect("a field line");
            let name = name.trim().to_string();
            for attr in pending.drain(..) {
                attrs.push((name.clone(), attr));
            }
            real.push((name, ty.trim().rsplit("::").next().expect("a type").to_string()));
        }
        assert!(pending.is_empty(), "an attribute without a field");
        let mirror: Vec<(String, String)> = BrowserRoute::FIELDS
            .iter()
            .map(|(name, ty)| (name.to_string(), ty.to_string()))
            .collect();
        assert_eq!(real, mirror);
        assert_eq!(real.len(), 14);
        let mirror_attrs: Vec<(String, String)> = BrowserRoute::FIELD_ATTRS
            .iter()
            .map(|(name, attr)| (name.to_string(), attr.to_string()))
            .collect();
        assert_eq!(attrs, mirror_attrs);

        // Same serde contract: `program` and `macro_only` default to false,
        // everything else is required and unknown fields are refused.
        let minimal = BrowserRoute::from_json(
            r#"{"kind":"event","ring":2,"pre_ms":0,"frames":1,"ttl_ms":1,"effort":"none","follow":false}"#,
        )
        .expect("minimal route");
        assert!(!minimal.program);
        assert!(!minimal.macro_only);
        assert!(minimal.actions.is_none());
        assert!(BrowserRoute::from_json(r#"{"kind":"event"}"#).is_err());
        assert!(
            BrowserRoute::from_json(
                r#"{"kind":"event","ring":2,"pre_ms":0,"frames":1,"ttl_ms":1,"effort":"none","follow":false,"nope":1}"#
            )
            .is_err()
        );
    }

    /// The inside of a `#[serde(..)]` line.
    fn serde_inner(line: &str) -> Option<&str> {
        line.strip_prefix("#[serde(")?.strip_suffix(")]")
    }

    #[test]
    fn every_route_field_is_mapped_or_listed() {
        let route = full();
        let (config, lost) = from_browser_route(&route).expect("converts");

        // kind + query + source -> condition and an SQL input block
        assert_eq!(config.source.kind, SourceKind::Condition);
        assert_eq!(config.source.condition.as_ref().expect("condition").r#ref, "sql");
        let sql = config
            .input
            .blocks
            .iter()
            .find(|b| b.kind == BlockKind::Sql)
            .expect("sql block");
        assert_eq!(sql.source.as_deref(), Some("sql:query"));
        assert_eq!(sql.params["query"], json!(route.query.clone().expect("query")));
        assert_eq!(sql.params["from"], json!(0));

        // ring -> identity.ring
        assert_eq!(config.identity.ring, Ring::Supervisor);

        // pre_ms -> the frame block's preroll, frames -> the feed window
        let frames_block = config
            .input
            .blocks
            .iter()
            .find(|b| b.kind == BlockKind::Video)
            .expect("frame block");
        assert_eq!(frames_block.preroll_ms, 1000);
        assert_eq!(frames_block.source.as_deref(), Some("feed:2"));
        assert_eq!(config.capture.feeds.len(), 1);
        let window = config.capture.feeds[0].window.latest.expect("latest window");
        assert_eq!(window.count, 4);
        assert_eq!(window.max_age_ms, 1000);
        assert_eq!(config.capture.feeds[0].id, 2);

        // ttl_ms -> action age limit
        assert_eq!(config.validity.max_age_ms, Some(30_000));

        // rewind_after, follow -> context
        assert_eq!(config.context.rewind_after, Some(3));
        assert!(config.context.follow);

        // effort -> inference
        assert_eq!(config.inference.effort, Effort::Low);

        // actions -> output, with the loss of the grant meaning listed
        assert_eq!(config.output.actions, vec!["select".to_string(), "track".to_string()]);
        assert!(has(&lost, "output.actions"));

        // program -> target: the route still registered an LLM target
        assert_eq!(config.target.kind, TargetKind::Llm);
        assert!(has(&lost, "target.kind"));

        // macro_only -> output: only a Ring 2 marker in the old host
        assert!(has(&lost, "output"));

        // The old text feed and the trial-wide fire budget are listed too.
        assert!(has(&lost, "input.blocks"));
        assert!(has(&lost, "validity.max_age_ms"));
        assert!(has(&lost, "limits"));

        // period_ms belongs to the periodic kind only; a query route drops it
        // and says so.
        assert_eq!(config.source.period_ms, None);
        assert!(has(&lost, "Route.period_ms"));

        // The legacy recipe order is kept: text slot, timing, frames.
        let kinds: Vec<BlockKind> = config.input.blocks[..3].iter().map(|b| b.kind).collect();
        assert_eq!(kinds, [BlockKind::Text, BlockKind::Timing, BlockKind::Video]);
        for field in &lost {
            assert!(!field.reason.is_empty());
        }

        // Every field of the mirror, the same list the drift test compares
        // with `browser.rs`, is either mapped above or named in the list.
        let mapped = [
            "kind",
            "query",
            "source",
            "ring",
            "pre_ms",
            "frames",
            "ttl_ms",
            "rewind_after",
            "follow",
            "effort",
            "actions",
        ];
        let listed = [
            ("program", "target.kind"),
            ("macro_only", "output"),
            ("period_ms", "Route.period_ms"),
        ];
        let mut covered: Vec<&str> = mapped.to_vec();
        for (name, label) in listed {
            assert!(has(&lost, label), "{name} is not listed as {label}");
            covered.push(name);
        }
        covered.sort_unstable();
        let mut all: Vec<&str> = BrowserRoute::FIELDS.iter().map(|(name, _)| *name).collect();
        all.sort_unstable();
        assert_eq!(covered, all);
    }

    #[test]
    fn fields_the_kind_does_not_use_are_listed() {
        let edit = |kind: &str, source: Value, period: Value| {
            let mut value: Value = serde_json::from_str(FULL).expect("json");
            value["kind"] = json!(kind);
            value["query"] = Value::Null;
            value["source"] = source;
            value["period_ms"] = period;
            let route = BrowserRoute::from_json(&value.to_string()).expect("route");
            from_browser_route(&route).expect("converts")
        };

        // A periodic route uses the period and drops the source lane.
        let (config, lost) = edit("periodic", json!(2), json!(100));
        assert_eq!(config.source.period_ms, Some(100));
        assert!(has(&lost, "Route.source"));
        assert!(!has(&lost, "Route.period_ms"));

        // An event route drops both.
        let (config, lost) = edit("event", json!(2), json!(100));
        assert_eq!(config.source.period_ms, None);
        assert!(has(&lost, "Route.source"));
        assert!(has(&lost, "Route.period_ms"));

        // Nothing to drop is nothing to list.
        let (_, lost) = edit("event", Value::Null, Value::Null);
        assert!(!has(&lost, "Route.source"));
        assert!(!has(&lost, "Route.period_ms"));
    }

    #[test]
    fn the_seven_route_kinds_map_to_sources() {
        let base = |kind: &str| {
            let mut value: Value = serde_json::from_str(FULL).expect("json");
            value["kind"] = json!(kind);
            value["program"] = json!(false);
            value["macro_only"] = json!(false);
            value["actions"] = Value::Null;
            value["query"] = Value::Null;
            value["source"] = Value::Null;
            BrowserRoute::from_json(&value.to_string()).expect("route")
        };
        let convert = |kind: &str| from_browser_route(&base(kind)).expect("converts");

        let (periodic, lost) = convert("periodic");
        assert_eq!(periodic.source.kind, SourceKind::Periodic);
        assert_eq!(periodic.source.period_ms, Some(100));
        assert_eq!(periodic.source.first_ms, Some(0));
        assert_eq!(periodic.limits.budget.rpm_class, RpmClass::Reserved);
        // What a plain periodic route loses: the host text feed, the meaning
        // of ttl_ms and the trial-wide fire budget.
        let mut fields: Vec<&str> = lost.iter().map(|u| u.field.as_str()).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["input.blocks", "limits", "validity.max_age_ms"]);
        // Only the trial-wide fire budget is missing from the tree.
        assert_eq!(periodic.input.blocks.len(), 3);

        let (signal, lost) = convert("signal");
        assert_eq!(signal.source.kind, SourceKind::Signal);
        assert_eq!(signal.source.signal.as_ref().expect("signal").name, "");
        assert!(has(&lost, "source.signal.name"));

        let (change, lost) = convert("change");
        assert_eq!(change.source.kind, SourceKind::Condition);
        assert_eq!(change.source.condition.as_ref().expect("condition").r#ref, "");
        assert!(has(&lost, "source.condition.ref"));

        let (event, _) = convert("event");
        assert_eq!(event.source.kind, SourceKind::External);
        assert_eq!(event.source.external.as_ref().expect("external").channel, "event");
        assert_eq!(event.limits.budget.rpm_class, RpmClass::Shared);

        let (voice, _) = convert("voice");
        assert_eq!(voice.source.kind, SourceKind::External);
        assert_eq!(voice.source.external.as_ref().expect("external").channel, "voice");
        assert_eq!(voice.limits.budget.rpm_class, RpmClass::Voice);

        let (bridge, _) = convert("bridge");
        assert_eq!(bridge.source.external.as_ref().expect("external").channel, "bridge");
    }

    #[test]
    fn a_signal_route_names_its_source_lane() {
        let mut value: Value = serde_json::from_str(FULL).expect("json");
        value["kind"] = json!("signal");
        value["query"] = Value::Null;
        value["source"] = json!(2);
        let route = BrowserRoute::from_json(&value.to_string()).expect("route");
        let (config, lost) = from_browser_route(&route).expect("converts");
        assert_eq!(config.source.signal.as_ref().expect("signal").name, "lane:2");
        assert!(has(&lost, "source.signal.name"));
    }

    #[test]
    fn a_query_route_needs_its_query_and_source() {
        let mut value: Value = serde_json::from_str(FULL).expect("json");
        value["query"] = Value::Null;
        let route = BrowserRoute::from_json(&value.to_string()).expect("route");
        assert_eq!(
            from_browser_route(&route),
            Err(CompatError::MissingValue("query"))
        );

        let mut value: Value = serde_json::from_str(FULL).expect("json");
        value["source"] = Value::Null;
        let route = BrowserRoute::from_json(&value.to_string()).expect("route");
        let (config, lost) = from_browser_route(&route).expect("converts");
        let sql = config
            .input
            .blocks
            .iter()
            .find(|b| b.kind == BlockKind::Sql)
            .expect("sql block");
        assert!(sql.params.get("from").is_none());
        assert!(has(&lost, "input.blocks[*].params.from"));
    }

    #[test]
    fn invalid_routes_are_refused() {
        let edit = |name: &str, value: Value| {
            let mut route: Value = serde_json::from_str(FULL).expect("json");
            route[name] = value;
            let route = BrowserRoute::from_json(&route.to_string()).expect("route");
            from_browser_route(&route)
        };
        assert_eq!(edit("kind", json!("timer")), Err(CompatError::UnknownKind("timer".into())));
        assert_eq!(edit("ring", json!(3)), Err(CompatError::UnknownRing(3)));
        assert!(matches!(
            edit("frames", json!(0)),
            Err(CompatError::InvalidValue { field: "frames", .. })
        ));
        assert!(matches!(
            edit("frames", json!(9)),
            Err(CompatError::InvalidValue { field: "frames", .. })
        ));
        assert!(matches!(
            edit("pre_ms", json!(20_000)),
            Err(CompatError::InvalidValue { field: "pre_ms", .. })
        ));
        assert!(matches!(
            edit("ttl_ms", json!(0)),
            Err(CompatError::InvalidValue { field: "ttl_ms", .. })
        ));
        assert!(matches!(
            edit("rewind_after", json!(0)),
            Err(CompatError::InvalidValue { field: "rewind_after", .. })
        ));
        assert!(matches!(
            edit("rewind_after", json!(101)),
            Err(CompatError::InvalidValue { field: "rewind_after", .. })
        ));

        let mut value: Value = serde_json::from_str(FULL).expect("json");
        value["kind"] = json!("periodic");
        value["period_ms"] = Value::Null;
        let route = BrowserRoute::from_json(&value.to_string()).expect("route");
        assert_eq!(
            from_browser_route(&route),
            Err(CompatError::MissingValue("period_ms"))
        );
        value["period_ms"] = json!(0);
        let route = BrowserRoute::from_json(&value.to_string()).expect("route");
        assert!(matches!(
            from_browser_route(&route),
            Err(CompatError::InvalidValue { field: "period_ms", .. })
        ));
    }

    #[test]
    fn a_converted_periodic_route_validates_once_the_budget_is_given() {
        let mut value: Value = serde_json::from_str(FULL).expect("json");
        value["kind"] = json!("periodic");
        value["program"] = json!(false);
        value["macro_only"] = json!(false);
        value["actions"] = Value::Null;
        value["query"] = Value::Null;
        value["source"] = Value::Null;
        let route = BrowserRoute::from_json(&value.to_string()).expect("route");
        let (mut config, lost) = from_browser_route(&route).expect("converts");
        let mut fields: Vec<&str> = lost.iter().map(|u| u.field.as_str()).collect();
        fields.sort_unstable();
        assert_eq!(fields, ["input.blocks", "limits", "validity.max_age_ms"]);
        // The route itself carries no fire budget.
        assert!(!config.is_bounded());
        config.limits.max_fires = Some(100);
        assert_eq!(
            hyperreactor_kernel::contract::validate::validate(&config),
            Ok(())
        );
        assert_eq!(config.inference.effort, Effort::Low);
        assert_eq!(config.identity.ring, Ring::Supervisor);
        assert_eq!(config, {
            let mut expected = TriggerConfig::default();
            expected.identity.ring = Ring::Supervisor;
            expected.source.kind = SourceKind::Periodic;
            expected.source.first_ms = Some(0);
            expected.source.period_ms = Some(100);
            expected.limits.max_fires = Some(100);
            expected.limits.budget.rpm_class = RpmClass::Reserved;
            expected.context.follow = true;
            expected.context.rewind_after = Some(3);
            expected.inference.effort = Effort::Low;
            expected.validity.max_age_ms = Some(30_000);
            expected.input.blocks = config.input.blocks.clone();
            expected.capture.feeds = config.capture.feeds.clone();
            expected
        });
        assert_eq!(route.effort, LegacyEffort::Low);
    }
}
