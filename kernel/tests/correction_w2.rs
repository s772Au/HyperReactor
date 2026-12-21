//! W2 acceptance: field matrix, transactions, lifecycle, targeted revocation,
//! three-Ring menus and history tools.

use hyperreactor_kernel::contract::{
    Actor, ConfigStore, ConfigVersion, Status, TriggerConfig, World, apply,
    config::{
        BlockKind, BlockSpec, ConditionSpec, EditOp, Edge, ExternalSpec, FeedSpec, FeedWindow, FrameChangeSpec,
        GuardKind, GuardSpec, LatestWindow, Missed, Output, Policy, ProgramRef, RewindGate, Roi,
        RpmClass, Ring, SignalSpec, SourceKind, TargetConfig, TargetKind, Tools, Validity, MacroRef,
    },
    field::{self, ChangeClass, FieldPath, FieldType, FIELDS, Index, Segment},
    manage::Host as ManageHost,
    perm::{Level, PermStore, Principal, Right, Rings, Seed, Verb},
    tg::{self, Anchor, ErrorCode, TgError},
};
use hyperreactor_kernel::change::NoiseFilter;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const NOW: u64 = 1_000_000;

struct TestHost {
    next: u64,
    rings: BTreeMap<String, Ring>,
}

impl Rings for TestHost {
    fn ring(&self, trigger: &str) -> Option<Ring> {
        self.rings.get(trigger).copied()
    }
}

impl ManageHost for TestHost {
    fn admits(&mut self, _config: &TriggerConfig) -> bool {
        true
    }
    fn resolve_anchor(&mut self, anchor: &Anchor, _operator: &str) -> Option<String> {
        Some(match anchor {
            Anchor::Base => "base".to_owned(),
            Anchor::SelfAnchor => "self".to_owned(),
            Anchor::Trigger(id) => id.clone(),
            Anchor::Checkpoint(id) => format!("C{id}"),
            Anchor::Node(id) => format!("node:{id}"),
        })
    }
    fn allocate_id(&mut self) -> Option<String> {
        self.next += 1;
        Some(format!("T{}", self.next))
    }
}

struct Fx {
    host: TestHost,
    perms: PermStore,
    configs: BTreeMap<String, ConfigStore>,
    states: BTreeMap<String, hyperreactor_kernel::contract::StateParts>,
    clock: u64,
}

impl Fx {
    fn new() -> Self {
        Self {
            host: TestHost {
                next: 3,
                rings: BTreeMap::new(),
            },
            perms: PermStore::new(),
            configs: BTreeMap::new(),
            states: BTreeMap::new(),
            clock: NOW,
        }
    }
    fn add_config(&mut self, id: &str, ring: Ring, config: TriggerConfig) {
        self.host.rings.insert(id.to_owned(), ring);
        let (store, _, _) = ConfigStore::create(config, self.clock, Actor::Host)
            .unwrap_or_else(|violations| panic!("{id}: invalid base config: {violations:?}"));
        self.configs.insert(id.to_owned(), store);
        self.states.insert(id.to_owned(), Default::default());
    }
    fn root(&mut self, holder: &str, target: &str, right: Right, level: Level) {
        self.perms
            .grant_batch(
                vec![Seed::Root {
                    holder: Principal::trigger(holder),
                    target: target.to_owned(),
                    right,
                    level,
                }],
                self.clock,
            )
            .unwrap_or_else(|denied| panic!("seed refused: {denied:?}"));
    }
    fn tg(
        &mut self,
        operator: &str,
        line: &str,
    ) -> Result<hyperreactor_kernel::contract::Outcome, TgError> {
        let exposure = tg::Exposure::complete(Ring::System);
        let command = tg::parse(line, exposure)?;
        let Fx {
            host,
            perms,
            configs,
            states,
            clock,
        } = self;
        let mut world = World {
            perms,
            configs,
            states,
            host,
            now_us: *clock,
        };
        apply(&mut world, operator, exposure, &command)
    }
    fn value(&self, target: &str) -> Value {
        self.configs[target].config().to_value()
    }
    fn version(&self, target: &str) -> u64 {
        self.configs[target].version().get()
    }
}

fn base_config_for(path: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.identity.id = "T1".to_owned();
    c.identity.ring = Ring::System;
    c.identity.owner = "host".to_owned();
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: "target".to_owned(),
    });
    c.limits.max_fires = Some(30);
    c.limits.expires_at_us = Some(3_600_000_000);
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "x".to_owned(),
        ..Default::default()
    }];
    c.input.tools = Tools {
        core: true,
        tail: vec!["click".to_owned()],
    };
    c.capture.feeds = vec![
        FeedSpec {
            id: 7,
            roi: Some(Roi { x: 0, y: 0, w: 10, h: 10 }),
            window: FeedWindow {
                latest: Some(LatestWindow {
                    count: 2,
                    max_age_ms: 1000,
                }),
                ..Default::default()
            },
            formats: vec!["raw".to_owned()],
            quality: 90,
            ..Default::default()
        },
        FeedSpec {
            id: 8,
            window: FeedWindow {
                latest: Some(LatestWindow::default()),
                ..Default::default()
            },
            ..Default::default()
        },
    ];
    c.context.edit = vec![EditOp::Keep(1)];
    c.output = Output {
        actions: vec!["click".to_owned()],
        macros: vec!["m".to_owned()],
        lifecycle: vec!["fire".to_owned()],
        free_text: true,
        max_actions: 128,
    };
    c.validity = Validity {
        max_age_ms: Some(500),
        skip_after_newer_success: false,
        guards: vec![GuardSpec {
            kind: GuardKind::Builtin,
            entry: "click".to_owned(),
            params: [("target_visible".to_owned(), json!(true))]
                .into_iter()
                .collect(),
        }],
    };

    if path.starts_with("input.blocks") {
        let leaf = path.rsplit('.').next().unwrap_or("");
        if !matches!(leaf, "kind" | "text" | "enabled") {
            c.input.blocks = vec![BlockSpec {
                kind: BlockKind::Video,
                source: Some("feed:7".to_owned()),
                ..Default::default()
            }];
        }
    }
    if path.starts_with("source.") {
        match path {
            "source.condition.ref" | "source.condition.edge" | "source.condition.cooldown_ms" => {
                c.source.kind = SourceKind::Condition;
                c.source.external = None;
                c.source.condition = Some(ConditionSpec {
                    r#ref: "sql:orders".to_owned(),
                    edge: Edge::Rising,
                    cooldown_ms: 0,
                });
            }
            "source.signal.name" | "source.call_only" => {
                c.source.kind = SourceKind::Signal;
                c.source.external = None;
                c.source.signal = Some(SignalSpec {
                    name: "*".to_owned(),
                });
                c.source.call_only = Some(false);
            }
            p if p.starts_with("source.frame_change.") => {
                c.source.kind = SourceKind::FrameChange;
                c.source.external = None;
                c.source.frame_change = Some(FrameChangeSpec {
                    feed: 7,
                    settle_ms: 150,
                    max_wait_ms: 600,
                    cooldown_ms: 100,
                    noise_filter: NoiseFilter::Standard,
                });
            }
            "source.at_ms" => {
                c.source.kind = SourceKind::Once;
                c.source.external = None;
                c.source.at_ms = Some(1000);
                c.limits.max_fires = Some(1);
            }
            "source.first_ms" | "source.period_ms" | "source.jitter_ms" => {
                c.source.kind = SourceKind::Periodic;
                c.source.external = None;
                c.source.first_ms = Some(0);
                c.source.period_ms = Some(100);
                c.source.jitter_ms = Some(10);
                c.limits.budget.rpm_class = RpmClass::Reserved;
            }
            _ => {}
        }
    }
    if path.starts_with("capture.feeds") {
        if path.ends_with("window.at_ms") {
            c.capture.feeds[0].window = FeedWindow {
                at_ms: Some(1000),
                ..Default::default()
            };
        } else if path.ends_with("window.range_ms") || path.ends_with("window.fps") {
            c.capture.feeds[0].window = FeedWindow {
                range_ms: Some([0, 1000]),
                fps: Some(10.0),
                ..Default::default()
            };
        } else if path.ends_with("window.preroll_ms") {
            c.capture.feeds[0].window = FeedWindow {
                preroll_ms: Some(1000),
                fps: Some(10.0),
                ..Default::default()
            };
        }
    }
    match path {
        "context.rewind_after" => c.context.rewind_after = Some(5),
        "context.rewind_gate.tokens" | "context.rewind_gate.bytes" | "context.rewind_gate.turns" => {
            c.context.rewind_gate = RewindGate {
                tokens: None,
                bytes: None,
                turns: None,
            };
        }
        "schedule.max_catch_up" => {
            c.schedule.missed = Missed::CatchUp;
            c.schedule.max_catch_up = Some(2);
        }
        "limits.budget.burst_ttl_ms" => {
            c.limits.budget.burst = Some(10);
            c.limits.budget.burst_ttl_ms = Some(1000);
        }
        p if p.starts_with("target.macro") => {
            c.target.kind = TargetKind::Macro;
            c.target.r#macro = Some(MacroRef {
                id: 5,
                version: Some(1),
            });
            c.limits.budget.rpm_class = RpmClass::Shared;
        }
        p if p.starts_with("target.program")
            || p == "target.policy"
            || p == "target.exclusive_instance"
            || p == "target.kind" =>
        {
            c.target = TargetConfig {
                kind: TargetKind::Program,
                program: Some(ProgramRef {
                    id: 17,
                    version: Some(1),
                    function: "predict".to_owned(),
                }),
                policy: Policy::Ordered,
                exclusive_instance: false,
                r#macro: None,
            };
            c.limits.budget.rpm_class = RpmClass::Shared;
        }
        "validity.guards[*].kind" => {
            c.validity.guards = vec![GuardSpec {
                kind: GuardKind::Program,
                entry: "click".to_owned(),
                params: [("program".to_owned(), json!("17.predict"))]
                    .into_iter()
                    .collect(),
            }];
        }
        _ => {}
    }
    c
}

fn concrete(spec_path: &str) -> String {
    spec_path.replace("[*]", "[0]")
}

fn leaf_value(value: &Value, path: &str) -> Option<Value> {
    let p = FieldPath::parse(path).ok()?;
    p.get(value).cloned()
}

fn build_patch(segments: &[Segment], value: Value) -> Value {
    match segments {
        [] => value,
        [Segment::Name(name), rest @ ..] => {
            let mut m = Map::new();
            m.insert(name.clone(), build_patch(rest, value));
            Value::Object(m)
        }
        [Segment::Index(Index::At(index)), rest @ ..] => {
            let mut items = Vec::new();
            for _ in 0..*index {
                items.push(Value::Object(Map::new()));
            }
            items.push(build_patch(rest, value));
            Value::Array(items)
        }
        [Segment::Index(Index::Any), ..] => unreachable!(),
    }
}

fn patch_for(path: &str, value: Value) -> Value {
    let p = FieldPath::parse(&concrete(path)).unwrap();
    build_patch(p.segments(), value)
}

fn alternate(spec: &field::FieldSpec, base_value: &Value) -> Option<Value> {
    match spec.path {
        "context.anchor" => Some(json!("self")),
        "source.condition.ref" => Some(json!("T9")),
        "source.condition.edge" => Some(json!("falling")),
        "source.signal.name" => Some(json!("predict")),
        "source.call_only" => Some(json!(true)),
        "capture.feeds[*].window.fps" => Some(json!(20.0)),
        "capture.feeds[*].formats" => Some(json!(["raw", "flow"])),
        "capture.feeds[*].id" => Some(json!(9)),
        "input.blocks[*].source" => Some(json!("feed:8")),
        "input.blocks[*].sample_at" => Some(json!("event")),
        "input.tools.tail" => Some(json!(["click", "speak"])),
        "output.actions" => Some(json!(["click", "speak"])),
        "output.macros" => Some(json!(["m", "m2"])),
        "output.lifecycle" => Some(json!(["fire", "renew"])),
        "validity.guards[*].entry" => Some(json!("*")),
        "validity.guards[*].params" => Some(json!({"foreground_window": "unchanged"})),
        "context.edit" => Some(json!([{"Delete": 1}])),
        "schedule.missed" => Some(json!("coalesce")),
        "limits.budget.rpm_class" => Some(json!("voice")),
        "inference.protocol" => Some(json!("compact")),
        "inference.tool_search" => Some(json!("on")),
        "lifecycle.enabled" => Some(json!(false)),
        "lifecycle.renew_mode" => Some(json!("auto")),
        "source.jitter_ms" => Some(json!(20)),
        "source.frame_change.feed" => Some(json!(8)),
        "source.frame_change.settle_ms" => Some(json!(300)),
        "source.frame_change.max_wait_ms" => Some(json!(800)),
        "source.frame_change.cooldown_ms" => Some(json!(200)),
        "source.frame_change.noise_filter" => Some(json!("strict")),
        "capture.feeds[*].window.latest.count" => Some(json!(3)),
        "capture.feeds[*].window.latest.max_age_ms" => Some(json!(2000)),
        "capture.feeds[*].window.at_ms" => Some(json!(2000)),
        "capture.feeds[*].window.range_ms" => Some(json!([0, 2000])),
        "capture.feeds[*].window.preroll_ms" => Some(json!(2000)),
        "target.program.id" => Some(json!(18)),
        "target.program.function" => Some(json!("predict2")),
        "target.program.version" => Some(json!(2)),
        "target.macro.id" => Some(json!(6)),
        "target.macro.version" => Some(json!(2)),
        "identity.group" => Some(json!("group-2")),
        _ => match spec.ty {
            FieldType::Bool => base_value.as_bool().map(|b| json!(!b)),
            FieldType::Uint => Some({
                let n = base_value.as_u64().unwrap_or(0);
                if spec.path.ends_with(".version") || spec.path == "target.program.id" {
                    json!(n + 1)
                } else if spec.path.ends_with(".id") {
                    json!(n + 2)
                } else if spec.path == "capture.feeds[*].quality" {
                    json!(80)
                } else if n == 0 {
                    json!(1)
                } else {
                    json!(n + 1)
                }
            }),
            FieldType::Int => base_value.as_i64().map(|n| json!(n + 1)),
            FieldType::Float => base_value.as_f64().map(|f| json!((f * 2.0).max(0.2))),
            FieldType::Enum(values) => {
                let current = base_value.as_str().unwrap_or("");
                values
                    .iter()
                    .find(|v| **v != current)
                    .map(|v| json!(v))
            }
            FieldType::NameList => Some(json!([base_value
                .as_array()
                .and_then(|items| items.first())
                .and_then(Value::as_str)
                .unwrap_or("x")])),
            FieldType::IntPair => Some(json!([100, 2000])),
            FieldType::Edits => Some(json!([{"Delete": 1}])),
            FieldType::Object => Some(json!({"target_visible": true})),
            FieldType::Str | FieldType::Name => {
                let current = base_value.as_str().unwrap_or("");
                if current == "predict" {
                    Some(json!("predict2"))
                } else if current.is_empty() {
                    Some(json!("next"))
                } else {
                    Some(json!("next-value"))
                }
            }
        },
    }
}

#[test]
fn w2_1_field_matrix_governs_every_leaf() {
    let total = FIELDS.len();
    assert_eq!(total, 103, "CONTRACT.md lists 103 leaves");
    let mut rows = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for spec in FIELDS {
        let concrete_path = concrete(spec.path);
        let base = base_config_for(spec.path);
        let base_value = base.to_value();
        let Some(current) = leaf_value(&base_value, &concrete_path) else {
            failures.push(format!("{}: no leaf in its base config: {}", spec.path, base_value));
            continue;
        };
        let mut fx = Fx::new();
        fx.add_config("T1", Ring::System, base.clone());
        let mut op = base_config_for("identity.group");
        op.identity.id = "T2".into();
        fx.add_config("T2", Ring::System, op);
        let mut third = base_config_for("identity.group");
        third.identity.id = "T3".into();
        fx.add_config("T3", Ring::System, third);

        let read_right = Right::read(FieldPath::parse(spec.path).unwrap());
        let write_right = Right::write(FieldPath::parse(spec.path).unwrap());
        let before = fx.value("T1");
        let version = fx.version("T1");

        let unauthorized_read = fx.tg("T2", &format!("get T1 {concrete_path}"));
        assert_eq!(
            unauthorized_read.as_ref().err().map(|e| e.code()),
            Some(ErrorCode::Permission),
            "{} get without read: {unauthorized_read:?}",
            spec.path
        );
        let alt = alternate(spec, &current).unwrap_or_else(|| {
            failures.push(format!("{}: no alternate value", spec.path));
            current.clone()
        });
        let patch = patch_for(spec.path, alt.clone());
        let line = format!("set T1 {}", serde_json::to_string(&patch).unwrap());
        let unauthorized_set = fx.tg("T2", &line);
        assert_eq!(
            unauthorized_set.as_ref().err().map(|e| e.code()),
            Some(ErrorCode::Permission),
            "{} set without write: {unauthorized_set:?}",
            spec.path
        );
        assert_eq!(fx.value("T1"), before, "{} unauthorized set changed config", spec.path);
        assert_eq!(fx.version("T1"), version, "{} unauthorized set bumped version", spec.path);
        let unauthorized_grant = fx.tg("T2", &format!("grant T3 T1 read:{}", spec.path));
        assert_eq!(
            unauthorized_grant.as_ref().err().map(|e| e.code()),
            Some(ErrorCode::Permission),
            "{} grant without manage: {unauthorized_grant:?}",
            spec.path
        );
        assert!(fx.perms.check(&Principal::trigger("T3"), "T1", &read_right).is_none());

        // Read permission.
        fx.root("T2", "T1", read_right.clone(), Level::Use);
        let got = fx
            .tg("T2", &format!("get T1 {concrete_path}"))
            .unwrap_or_else(|e| panic!("{} get with read: {e:?}", spec.path));
        assert_eq!(
            leaf_value(&got.receipt.json["config"], &concrete_path),
            Some(current.clone()),
            "{} read value: {:?}",
            spec.path,
            got.receipt.json
        );
        assert!(
            !got.receipt.json["hidden"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hidden| hidden == &json!(concrete_path)),
            "{} readable leaf listed as hidden",
            spec.path
        );

        // Transfer.
        fx.root("T2", "T1", read_right.clone(), Level::Manage);
        let transferred = fx.tg("T2", &format!("grant T3 T1 read:{}", spec.path));
        assert!(transferred.is_ok(), "{} transfer with manage: {transferred:?}", spec.path);
        assert!(fx.perms.check(&Principal::trigger("T3"), "T1", &read_right).is_some());
        let revoked = fx.tg("T2", &format!("revoke T3 T1 read:{}", spec.path));
        assert!(revoked.is_ok(), "{} revoke own grant: {revoked:?}", spec.path);
        assert!(fx.perms.check(&Principal::trigger("T3"), "T1", &read_right).is_none());

        // Write permission and change class.
        fx.root("T2", "T1", write_right.clone(), Level::Use);
        let editable = matches!(spec.change, ChangeClass::Hot | ChangeClass::Drain);
        let status = match fx.tg("T2", &line) {
            Ok(_) if editable => {
                let after = fx.value("T1");
                assert_eq!(leaf_value(&after, &concrete_path), Some(alt.clone()), "{} write not applied", spec.path);
                assert_eq!(fx.version("T1"), version + 1, "{} version", spec.path);
                "written".to_owned()
            }
            Ok(_) => {
                failures.push(format!("{}: read-only class {:?} accepted a write", spec.path, spec.change));
                "unexpected".to_owned()
            }
            Err(error) if !editable => {
                assert_eq!(
                    error.code(),
                    ErrorCode::Immutable,
                    "{} read-only refusal: {error:?}",
                    spec.path
                );
                assert_eq!(fx.value("T1"), before, "{} refused write changed config", spec.path);
                assert_eq!(fx.version("T1"), version, "{} refused write bumped version", spec.path);
                format!("refused:{}", spec.change.as_str())
            }
            Err(error) if editable && error.code() == ErrorCode::Invalid => {
                "coupled".to_owned()
            }
            Err(error) => {
                failures.push(format!("{}: editable write refused: {error:?}", spec.path));
                "failed".to_owned()
            }
        };
        rows.push(format!(
            "{},{},{},permission,ok,permission,permission,ok,{}",
            spec.path,
            spec.change.as_str(),
            spec.ty.label(),
            status
        ));
    }
    assert!(failures.is_empty(), "field matrix failures:\n{}", failures.join("\n"));
    let mut coupled: Vec<&str> = rows
        .iter()
        .filter(|row| row.ends_with(",coupled"))
        .map(|row| row.split(',').next().unwrap())
        .collect();
    coupled.sort();
    let mut expected_coupled = vec![
        "source.kind",
        "input.blocks[*].kind",
        "validity.guards[*].kind",
        "target.kind",
        "view.modes",
    ];
    expected_coupled.sort();
    assert_eq!(
        coupled,
        expected_coupled,
        "coupled kinds are handled by multi-leaf switches below"
    );
    // Coupled source kind switch: a valid multi-leaf patch with a write grant
    // on every leaf it names.
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("source.kind"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    for leaf in [
        "source.kind",
        "source.external",
        "source.period_ms",
        "source.first_ms",
        "source.jitter_ms",
        "limits.budget.rpm_class",
    ] {
        fx.root("T2", "T1", Right::write(FieldPath::parse(leaf).unwrap()), Level::Use);
    }
    let patch = json!({
        "source": {
            "kind": "external",
            "period_ms": null,
            "first_ms": null,
            "jitter_ms": null,
            "external": {"channel": "switched"}
        },
        "limits": {"budget": {"rpm_class": "shared"}}
    });
    let line = format!("set T1 {}", serde_json::to_string(&patch).unwrap());
    let outcome = fx.tg("T2", &line);
    assert!(outcome.is_ok(), "coupled source switch: {outcome:?}");
    assert_eq!(fx.value("T1")["source"]["kind"], json!("external"));
    assert_eq!(fx.value("T1")["source"]["external"]["channel"], json!("switched"));
    // Coupled input block kind switch: text -> video names its source too.
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("identity.group"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    for leaf in [
        "input.blocks[*].kind",
        "input.blocks[*].source",
        "input.blocks[*].text",
    ] {
        fx.root("T2", "T1", Right::write(FieldPath::parse(leaf).unwrap()), Level::Use);
    }
    let patch = json!({"input":{"blocks":[{"kind":"video","source":"feed:7","text":""}]}});
    let line = format!("set T1 {}", serde_json::to_string(&patch).unwrap());
    let outcome = fx.tg("T2", &line);
    assert!(outcome.is_ok(), "coupled block kind switch: {outcome:?}");
    assert_eq!(fx.value("T1")["input"]["blocks"][0]["kind"], json!("video"));
    // Coupled guard kind switch: builtin -> program names its program.
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("identity.group"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    for leaf in ["validity.guards[*].kind", "validity.guards[*].params"] {
        fx.root("T2", "T1", Right::write(FieldPath::parse(leaf).unwrap()), Level::Use);
    }
    let patch = json!({"validity":{"guards":[{"kind":"program","params":{"program":"17.predict"}}]}});
    let line = format!("set T1 {}", serde_json::to_string(&patch).unwrap());
    let outcome = fx.tg("T2", &line);
    assert!(outcome.is_ok(), "coupled guard kind switch: {outcome:?}");
    assert_eq!(fx.value("T1")["validity"]["guards"][0]["kind"], json!("program"));
    // Coupled target kind switch: program -> llm clears the program object.
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("target.kind"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    for leaf in ["target.kind", "target.program", "target.policy", "target.exclusive_instance", "limits.budget.rpm_class"] {
        fx.root("T2", "T1", Right::write(FieldPath::parse(leaf).unwrap()), Level::Use);
    }
    let patch = json!({"target":{"kind":"llm","program":null,"policy":"inherit"},"limits":{"budget":{"rpm_class":"shared"}}});
    let line = format!("set T1 {}", serde_json::to_string(&patch).unwrap());
    let outcome = fx.tg("T2", &line);
    assert!(outcome.is_ok(), "coupled target switch: {outcome:?}");
    assert_eq!(fx.value("T1")["target"]["kind"], json!("llm"));

    // Coverage record.
    let dir = std::env::var("W2_EVIDENCE_DIR")
        .unwrap_or_else(|_| "target/test-evidence/fields".to_owned());
    let _ = std::fs::create_dir_all(&dir);
    let mut table = String::from("path,class,type,get_unauth,get_auth,set_unauth,grant_unauth,grant_auth,write\n");
    for row in &rows {
        table.push_str(row);
        table.push('\n');
    }
    std::fs::write(format!("{dir}/field-coverage.csv"), table).unwrap();
    assert_eq!(rows.len(), total);
}

#[test]
fn w2_1_read_only_fields_have_their_generation_reason() {
    for (path, expected) in [
        ("identity.id", "runtime"),
        ("lifecycle.grace", "immutable"),
        ("identity.ring", "new_generation"),
        ("identity.owner", "new_generation"),
        ("identity.scope", "new_generation"),
    ] {
        let spec = field::spec(path).unwrap();
        assert_eq!(spec.change.as_str(), expected, "{path}");
        let mut fx = Fx::new();
        fx.add_config("T1", Ring::System, base_config_for(path));
        let mut op = base_config_for("identity.group");
        op.identity.id = "T2".into();
        fx.add_config("T2", Ring::System, op);
        fx.root("T2", "T1", Right::write(FieldPath::parse(path).unwrap()), Level::Use);
        let before = fx.value("T1");
        let alt = match path {
            "identity.id" => json!("T9"),
            "lifecycle.grace" => json!(true),
            "identity.ring" => json!("reactor"),
            "identity.owner" => json!("T2"),
            _ => json!("private"),
        };
        let patch = patch_for(path, alt);
        let line = format!("set T1 {}", serde_json::to_string(&patch).unwrap());
        let err = fx.tg("T2", &line).unwrap_err();
        assert_eq!(err.code(), ErrorCode::Immutable, "{path}: {err:?}");
        assert_eq!(fx.value("T1"), before, "{path} changed");
        assert_eq!(fx.version("T1"), 1, "{path} bumped version");
    }
    // A new generation sets the identity fields; the new identity is not the
    // old one.
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("identity.group"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    for right in [
        Right::whole(Verb::Read),
        Right::whole(Verb::New),
        Right::whole(Verb::Copy),
        Right::whole(Verb::Reincarnate),
    ] {
        fx.root("T2", "T1", right, Level::Use);
    }
    let patch = json!({"identity":{"owner":"T2","scope":"private","ring":"system"}});
    let line = format!("copy T1 {}", serde_json::to_string(&patch).unwrap());
    let out = fx.tg("T2", &line).unwrap();
    let id = out.receipt.json["id"].as_str().unwrap().to_owned();
    assert_ne!(id, "T1");
    assert!(fx.configs.contains_key("T1"));
    let new = fx.value(&id);
    assert_eq!(new["identity"]["id"], json!(id));
    assert_eq!(new["identity"]["owner"], json!("T2"));
    assert_eq!(new["identity"]["scope"], json!("private"));
    assert!(fx.perms.list(&Principal::trigger("T3"), &id).is_empty());
    assert!(fx.perms.list(&Principal::trigger("T1"), &id).is_empty());
}

#[test]
fn w2_1_copy_strips_grants_capacity_inflight_and_identity() {
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("identity.group"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    let mut third = base_config_for("identity.group");
    third.identity.id = "T3".into();
    fx.add_config("T3", Ring::System, third);
    fx.root("T3", "T1", Right::whole(Verb::Read), Level::Use);
    for right in [
        Right::whole(Verb::Read),
        Right::whole(Verb::New),
        Right::whole(Verb::Copy),
    ] {
        fx.root("T2", "T1", right, Level::Use);
    }
    let mut state: hyperreactor_kernel::contract::StateParts = Default::default();
    state.fires = 7;
    state.inflight = 1;
    state.version = ConfigVersion::new(3).unwrap();
    state.status = Status::Running;
    fx.states.insert("T1".into(), state);
    let before = fx.value("T1");
    let out = fx.tg("T2", "copy T1").unwrap();
    let id = out.receipt.json["id"].as_str().unwrap().to_owned();
    assert_ne!(id, "T1");
    let new = fx.value(&id);
    let mut differences = Vec::new();
    for spec in FIELDS {
        let p = concrete(spec.path);
        if leaf_value(&before, &p) != leaf_value(&new, &p) {
            differences.push(p);
        }
    }
    differences.sort();
    let mut expected = vec!["identity.id".to_owned(), "identity.owner".to_owned()];
    expected.sort();
    assert_eq!(differences, expected);
    let copied_state = &fx.states[id.as_str()];
    assert_eq!(copied_state.fires, 0, "consumed rounds copied");
    assert_eq!(copied_state.inflight, 0, "in-flight rounds copied");
    assert_eq!(copied_state.version.get(), 1, "version copied");
    assert!(fx.perms.list(&Principal::trigger("T3"), &id).is_empty());
    // The creator's own use grants are mirrored as derived grants; other
    // holders' grants on the source are not copied.
    assert!(fx.perms.check(&Principal::trigger("T2"), &id, &Right::whole(Verb::Copy)).is_some());
    assert!(fx.perms.check(&Principal::trigger("T2"), &id, &Right::whole(Verb::Read)).is_some());
    assert!(fx.perms.check(&Principal::trigger(id.as_str()), &id, &Right::whole(Verb::Fire)).is_some());
    assert!(fx.perms.check(&Principal::trigger("T1"), &id, &Right::whole(Verb::Read)).is_none());
}

// ---------------------------------------------------------------------------
// W2.2 transactions and target switches
// ---------------------------------------------------------------------------

#[test]
fn w2_2_same_version_succeeds_once_and_mixed_patch_rolls_back() {
    let mut fx = Fx::new();
    fx.add_config("T1", Ring::System, base_config_for("identity.group"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx.add_config("T2", Ring::System, op);
    let mut peer = base_config_for("identity.group");
    peer.identity.id = "T3".into();
    fx.add_config("T3", Ring::System, peer);
    for who in ["T2", "T3"] {
        for leaf in ["identity.group", "inference.effort", "lifecycle.grace", "source.period_ms"] {
            fx.root(who, "T1", Right::write(FieldPath::parse(leaf).unwrap()), Level::Use);
        }
    }
    let first = fx
        .tg("T2", r#"set T1 {"v":1,"identity":{"group":"one"}}"#)
        .unwrap();
    assert_eq!(first.receipt.json["version"], json!(2));
    let second = fx.tg("T3", r#"set T1 {"v":1,"identity":{"group":"two"}}"#);
    assert_eq!(second.as_ref().err().map(|e| e.code()), Some(ErrorCode::VersionConflict));
    assert_eq!(fx.value("T1")["identity"]["group"], json!("one"));
    assert_eq!(fx.version("T1"), 2);
    // Mixed legal + illegal field: whole patch rolls back.
    let mixed = fx.tg(
        "T2",
        r#"set T1 {"inference":{"effort":"high"},"lifecycle":{"grace":true}}"#,
    );
    assert_eq!(mixed.as_ref().err().map(|e| e.code()), Some(ErrorCode::Immutable));
    assert_eq!(fx.value("T1")["inference"]["effort"], json!("none"));
    assert_eq!(fx.version("T1"), 2);
    let mixed_validation = fx.tg(
        "T2",
        r#"set T1 {"inference":{"effort":"high"},"source":{"period_ms":0}}"#,
    );
    assert_eq!(mixed_validation.as_ref().err().map(|e| e.code()), Some(ErrorCode::Invalid));
    assert_eq!(fx.value("T1")["inference"]["effort"], json!("none"));
    assert_eq!(fx.version("T1"), 2);
    // Mixed legal + unauthorized field: whole patch refused, no side effect.
    let mut fx2 = Fx::new();
    fx2.add_config("T1", Ring::System, base_config_for("identity.group"));
    let mut op = base_config_for("identity.group");
    op.identity.id = "T2".into();
    fx2.add_config("T2", Ring::System, op);
    fx2.root("T2", "T1", Right::write(FieldPath::parse("identity.group").unwrap()), Level::Use);
    let before = fx2.value("T1");
    let denied = fx2.tg("T2", r#"set T1 {"identity":{"group":"x"},"inference":{"effort":"high"}}"#);
    assert_eq!(denied.as_ref().err().map(|e| e.code()), Some(ErrorCode::Permission));
    assert_eq!(fx2.value("T1"), before);
    assert_eq!(fx2.version("T1"), 1);
}

/// Start a round of an external contract instance on its own channel.
fn fire_k(k: &mut hyperreactor_kernel::Kernel, h: hyperreactor_kernel::Handle, channel: &str, now: u64)
    -> hyperreactor_kernel::Turn
{
    k.trigger(
        h,
        hyperreactor_kernel::triggers::Event::ExternalChannel {
            channel: channel.to_owned(),
        },
        now,
        || true,
    )
    .expect("the round starts")
}

/// Run one management line in its own round of the manager and end that round.
fn manage(
    h: &mut hyperreactor_kernel::harness::Harness,
    manager: hyperreactor_kernel::Handle,
    channel: &str,
    line: &str,
    now: u64,
) -> Result<serde_json::Value, hyperreactor_kernel::harness::Error> {
    let mut t = h
        .kernel_mut()
        .trigger(
            manager,
            hyperreactor_kernel::triggers::Event::ExternalChannel {
                channel: channel.to_owned(),
            },
            now,
            || true,
        )
        .expect("a manager round");
    let out = h.tg(&mut t, line, now);
    h.kernel_mut().fail(t);
    out
}

#[test]
fn w2_2_target_switches_drain_and_program_revocation_stops_old_target() {
    use hyperreactor_kernel::{
        Kernel, Rights,
        contract::{
            TriggerConfig,
            config::{ExternalSpec, KERNEL_PROGRAM_ID, Policy, ProgramRef, RpmClass, SourceKind, TargetKind},
            perm::Verb,
        },
        entries::{Access, Builtin, Entry},
        harness::{Harness, schema},
        inference::Protocol,
        programs,
        prompt::{Block, CachePoint, Offer},
        triggers::{Event, Target},
    };
    use serde_json::json;
    use std::sync::Arc;

    fn install_program(k: &mut Kernel, id: u64) {
        assert!(k.install_program(
            id,
            programs::Limits {
                concurrency: 4.try_into().unwrap(),
                pending_per_trigger: 8.try_into().unwrap(),
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            }
        ));
        for name in ["predict", "reset"] {
            assert!(
                k.export(
                    id,
                    name,
                    Entry {
                        access: if name == "predict" {
                            Access::Concurrent(2.try_into().unwrap())
                        } else {
                            Access::Exclusive
                        },
                        default: programs::Policy::Ordered,
                        rights: Rights::ALL,
                    },
                )
                .is_some()
            );
        }
    }
    fn config(channel: &str) -> TriggerConfig {
        let mut c = base_config_for("identity.group");
        c.identity.id.clear();
        c.identity.owner = "host".into();
        c.source.kind = SourceKind::External;
        c.source.external = Some(ExternalSpec {
            channel: channel.into(),
        });
        c.limits.budget.rpm_class = RpmClass::Shared;
        c.limits.max_fires = Some(50);
        c.limits.expires_at_us = Some(3_600_000_000);
        c.input.blocks = vec![BlockSpec {
            kind: BlockKind::Text,
            text: channel.into(),
            ..Default::default()
        }];
        c.input.tools.core = true;
        c
    }
    fn point() -> Arc<CachePoint> {
        CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap()
    }
    let mut k = Kernel::new(8);
    install_program(&mut k, 17);
    k.define_tool("click", Offer::Direct(Builtin::Click));
    let manager_cfg = Arc::new(config("host"));
    let manager = k
        .register_config(0, hyperreactor_kernel::Ring::System, Rights::ALL, manager_cfg, 0)
        .unwrap();
    assert!(k.bind_config_prompt(manager, point()));
    let target_cfg = Arc::new(config("target"));
    // Real model registration rights: no RUN bit for a model target.
    let target = k
        .register_config(
            1,
            hyperreactor_kernel::Ring::System,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::HID,
            target_cfg,
            0,
        )
        .unwrap();
    assert!(k.bind_config_prompt(target, point()));
    let mut h = Harness::new(k);
    for op in [
        "read",
        "write:target",
        "stop",
        "run",
        "revoke",
        "fire",
        "renew",
        "commit",
        "new",
        "copy",
    ] {
        h.allow(manager, target, op).unwrap();
    }
    assert!(!h.kernel().permits(target, Rights::RUN));

    // A model round is in flight under the original configuration.
    let old = fire_k(h.kernel_mut(), target, "target", 10);
    assert_eq!(old.target(), Target::Llm);
    assert_eq!(h.kernel().state(target).unwrap().status(), Status::Running);
    // Switch the running model Trigger to a program function.
    let switched = manage(
        &mut h,
        manager,
        "host",
        r#"set T2 {"target":{"kind":"program","program":{"id":17,"version":null,"function":"predict"},"policy":"ordered"}}"#,
        11,
    );
    assert_eq!(switched, Ok(json!(true)), "model -> program switch: {switched:?}");
    // Contract store already holds the new generation's config; the kernel
    // slot keeps the old effective config until the old round drains.
    assert_eq!(h.kernel().state(target).unwrap().status(), Status::Draining);
    assert_eq!(h.kernel().config(target).unwrap().target.kind, TargetKind::Llm);
    assert_eq!(old.target(), Target::Llm, "the in-flight round keeps its target");
    // No new round starts for the drained slot.
    assert!(
        h.kernel_mut()
            .trigger(target, Event::ExternalChannel { channel: "target".into() }, 12, || true)
            .is_none(),
        "new target must wait for the drain"
    );
    // The old round fails; the parked program target installs and has RUN.
    h.kernel_mut().fail(old);
    assert_eq!(h.kernel().config(target).unwrap().target.kind, TargetKind::Program);
    assert!(h.kernel().permits(target, Rights::RUN));
    assert_eq!(h.kernel().state(target).unwrap().status(), Status::Running);
    let now_prog = fire_k(h.kernel_mut(), target, "target", 13);
    assert_eq!(h.kernel().entry_name(now_prog.target()), Some("predict"));
    assert_eq!(now_prog.target().program_id(), Some(17));
    // Function switch while running: old round keeps predict, new one reset.
    let switch_fn = manage(
        &mut h,
        manager,
        "host",
        r#"set T2 {"target":{"program":{"function":"reset"}}}"#,
        14,
    );
    assert_eq!(switch_fn, Ok(json!(true)), "function switch: {switch_fn:?}");
    assert_eq!(h.kernel().entry_name(now_prog.target()), Some("predict"));
    assert!(
        h.kernel_mut()
            .trigger(target, Event::ExternalChannel { channel: "target".into() }, 15, || true)
            .is_none(),
        "function switch must drain first"
    );
    h.kernel_mut().fail(now_prog);
    let after_fn = fire_k(h.kernel_mut(), target, "target", 16);
    assert_eq!(h.kernel().entry_name(after_fn.target()), Some("reset"));
    // Builtin Kernel Program entry switch, then revoke RUN while draining:
    // the old target cannot restart and the parked replacement is dropped.
    assert!(
        h.allow(manager, target, "hid").is_ok()
            || h.kernel().permits(target, Rights::HID)
    );
    let to_builtin = manage(
        &mut h,
        manager,
        "host",
        r#"set T2 {"target":{"program":{"id":18446744073709551615,"function":"click"}}}"#,
        17,
    );
    // A program instance whose rights do not include HID cannot bind click;
    // with HID granted at registration (or added) it parks here.
    match to_builtin {
        Ok(json!(true)) => {
            assert_eq!(h.kernel().entry_name(after_fn.target()), Some("reset"));
            let revoked = manage(&mut h, manager, "host", "revoke T2 run", 18);
            assert_eq!(revoked, Ok(json!({"ok": true, "id": "T2", "scope": "all"})), "revoke RUN while draining: {revoked:?}");
            assert!(matches!(
                h.kernel_mut().finish(after_fn, hyperreactor_kernel::Decision::Silent),
                hyperreactor_kernel::Outcome::Stale | hyperreactor_kernel::Outcome::Stopped
            ));
            assert!(h.kernel_mut().trigger(
                target,
                Event::ExternalChannel { channel: "target".into() },
                19,
                || true
            ).is_none());
            assert!(h.resolve("T2").is_err(), "full revocation invalidates old handles");
        }
        other => panic!("builtin entry switch failed: {other:?}"),
    }
    let _ = (KERNEL_PROGRAM_ID, Policy::Inherit, ProgramRef { id: 0, version: None, function: String::new() }, Block::Text(String::new()), KERNEL_PROGRAM_ID, Verb::Run);
}

#[test]
fn w2_2_revocation_during_drain_converts_to_stop_all_for_program_target() {
    use hyperreactor_kernel::{
        Kernel, Rights,
        contract::config::{ExternalSpec, Policy, ProgramRef, TargetKind},
        entries::{Access, Builtin, Entry},
        harness::{Harness, schema},
        inference::Protocol,
        programs,
        contract::Status,
        prompt::{CachePoint, Offer},
        triggers::Event,
    };
    use serde_json::json;
    use std::sync::Arc;
    let mut k = Kernel::new(6);
    assert!(k.install_program(
        17,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    for name in ["predict", "reset"] {
        assert!(k.export(17, name, Entry { access: Access::Concurrent(2.try_into().unwrap()), default: programs::Policy::Ordered, rights: Rights::ALL }).is_some());
    }
    k.define_tool("click", Offer::Direct(Builtin::Click));
    let point = CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
    let mut mgr = base_config_for("identity.group");
    mgr.identity.id = "T1".into();
    mgr.source.external = Some(ExternalSpec { channel: "host".into() });
    let mut prog = base_config_for("identity.group");
    prog.identity.id = "T2".into();
    prog.source.external = Some(ExternalSpec { channel: "prog".into() });
    prog.target.kind = TargetKind::Program;
    prog.target.program = Some(ProgramRef { id: 17, version: None, function: "predict".into() });
    prog.target.policy = Policy::Ordered;
    let manager = k.register_config(0, hyperreactor_kernel::Ring::System, Rights::ALL, Arc::new(mgr), 0).unwrap();
    assert!(k.bind_config_prompt(manager, point));
    let target = k.register_config(1, hyperreactor_kernel::Ring::System, Rights::ALL, Arc::new(prog), 0).unwrap();
    let mut h = Harness::new(k);
    for op in ["read", "write:target", "stop", "run", "revoke", "fire", "renew", "commit"] {
        h.allow(manager, target, op).unwrap();
    }
    let old = fire_k(h.kernel_mut(), target, "prog", 10);
    assert_eq!(old.target().program_id(), Some(17));
    // Switch function while old program round is in flight.
    let switched = manage(
        &mut h,
        manager,
        "host",
        r#"set T2 {"target":{"program":{"function":"reset"}}}"#,
        11,
    );
    assert_eq!(switched, Ok(json!(true)), "switch: {switched:?}");
    assert_eq!(h.kernel().state(target).unwrap().status(), Status::Draining);
    // Revoke RUN while draining: the kernel slot is still a program, so this
    // is stop all; the old round is cancelled and the parked target is gone.
    let revoked = manage(&mut h, manager, "host", "revoke T2 run", 12);
    assert_eq!(revoked, Ok(json!({"ok": true, "id": "T2", "scope": "all"})));
    assert_eq!(h.resolve("T2"), Err(hyperreactor_kernel::harness::Error::Denied));
    assert!(!h.kernel().permits(target, Rights::FIRE));
    assert!(h.has(manager, target, "stop") == false, "grants on the destroyed target are gone");
    // The old turn cannot resurrect the old target.
    assert!(matches!(
        h.kernel_mut().finish(old, hyperreactor_kernel::Decision::Silent),
        hyperreactor_kernel::Outcome::Stale | hyperreactor_kernel::Outcome::Stopped
    ));
    assert!(
        h.kernel_mut()
            .trigger(target, Event::ExternalChannel { channel: "prog".into() }, 13, || true)
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// W2.3 lifecycle: explicit Grace, renewal, auto, once, expiry, exhaustion
// ---------------------------------------------------------------------------

#[test]
fn w2_3_explicit_grace_renewal_and_modes() {
    use hyperreactor_kernel::{
        Decision, Kernel, Outcome, Rights, Ring,
        contract::{
            ConfigEventKind, Status, TriggerConfig,
            config::{ExternalSpec, RenewMode, SourceKind},
        },
        harness::{Harness, schema},
        inference::Protocol,
        prompt::CachePoint,
        triggers::Event,
    };
    use std::sync::Arc;
    fn config(channel: &str) -> TriggerConfig {
        let mut c = TriggerConfig::default();
        c.identity.ring = hyperreactor_kernel::contract::config::Ring::System;
        c.source.kind = SourceKind::External;
        c.source.external = Some(ExternalSpec { channel: channel.into() });
        c.target.kind = TargetKind::Llm;
        c.limits.max_fires = Some(10);
        c.limits.expires_at_us = Some(10_000_000);
        c
    }
    let point = || CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
    // explicit: one click-only round schedules exactly one Grace; silence in
    // Grace ends the instance; a '+' in Grace keeps it alive without adding
    // fires or lifetime.
    let mut h = Harness::new(Kernel::new(4));
    let target = h
        .kernel_mut()
        .register_config(0, Ring::Reactor, Rights::ALL, Arc::new(config("a")), 10)
        .unwrap();
    assert!(h.kernel_mut().bind_config_prompt(target, point()));
    let normal = h
        .kernel_mut()
        .trigger(target, Event::ExternalChannel { channel: "a".into() }, 10, || true)
        .unwrap();
    assert_eq!(h.kernel_mut().finish(normal, Decision::Silent), Outcome::ScheduleGrace);
    assert_eq!(h.kernel().state(target).unwrap().status(), Status::PendingGrace);
    assert_eq!(h.kernel().state(target).unwrap().fires(), 1);
    // Only one Grace round may ever be scheduled, and it consumes no fire.
    let mut grace = h
        .kernel_mut()
        .trigger(target, Event::Grace, 10, || true)
        .unwrap();
    assert!(grace.is_grace());
    assert!(h.kernel_mut().trigger(target, Event::Grace, 10, || true).is_none());
    assert_eq!(h.kernel().state(target).unwrap().fires(), 1);
    let expires_before = h.kernel().config(target).unwrap().limits.expires_at_us;
    // '+' inside Grace goes through the harness and marks the turn renewed.
    let receipt = h.tg(&mut grace, "+", 11).unwrap();
    assert_eq!(receipt, serde_json::json!(true));
    assert_eq!(h.finish(grace), Outcome::Continued);
    let st = h.kernel().state(target).unwrap();
    assert_eq!(st.status(), Status::Running);
    assert_eq!(st.fires(), 1, "grace renewal consumes no fire");
    assert_eq!(st.remaining_fires(), Some(9));
    assert_eq!(h.kernel().config(target).unwrap().limits.expires_at_us, expires_before);
    // The next normal round consumes one fire; another Grace silent ends it.
    let next = h
        .kernel_mut()
        .trigger(target, Event::ExternalChannel { channel: "a".into() }, 20, || true)
        .unwrap();
    assert_eq!(h.kernel().state(target).unwrap().fires(), 2);
    assert_eq!(h.kernel_mut().finish(next, Decision::Silent), Outcome::ScheduleGrace);
    let g2 = h
        .kernel_mut()
        .trigger(target, Event::Grace, 20, || true)
        .unwrap();
    assert_eq!(h.kernel_mut().finish(g2, Decision::Silent), Outcome::Stopped);
    assert!(
        h.kernel_mut()
            .trigger(target, Event::ExternalChannel { channel: "a".into() }, 21, || true)
            .is_none()
    );
    assert!(h.kernel_mut().trigger(target, Event::Grace, 21, || true).is_none());
    // A collision with the helper name above: keep the explicit path local.
    // auto: normal silence keeps running; once: ends after one round.
    let mut k = Kernel::new(4);
    let mut auto = config("auto");
    auto.lifecycle.renew_mode = RenewMode::Auto;
    let ha = k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(auto), 0).unwrap();
    let t = k.trigger(ha, Event::ExternalChannel { channel: "auto".into() }, 1, || true).unwrap();
    assert_eq!(k.finish(t, Decision::Silent), Outcome::Continued);
    assert_eq!(k.state(ha).unwrap().status(), Status::Running);
    let t = k.trigger(ha, Event::ExternalChannel { channel: "auto".into() }, 2, || true).unwrap();
    assert_eq!(k.state(ha).unwrap().fires(), 2);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    let mut k = Kernel::new(4);
    let mut once = config("once");
    once.lifecycle.renew_mode = RenewMode::Once;
    let ho = k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(once), 0).unwrap();
    let t = k.trigger(ho, Event::ExternalChannel { channel: "once".into() }, 1, || true).unwrap();
    assert!(k.trigger(ho, Event::ExternalChannel { channel: "once".into() }, 2, || true).is_none());
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert!(k.trigger(ho, Event::ExternalChannel { channel: "once".into() }, 3, || true).is_none());
    // expiry and exhaustion have their own terminal states and events.
    let mut k = Kernel::new(4);
    let mut exp = config("exp");
    exp.limits.expires_at_us = Some(100);
    let he = k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(exp), 0).unwrap();
    let t = k.trigger(he, Event::ExternalChannel { channel: "exp".into() }, 50, || true).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    k.expire(100);
    assert!(k.trigger(he, Event::ExternalChannel { channel: "exp".into() }, 101, || true).is_none());
    let kinds: Vec<_> = k.drain_events().into_iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&ConfigEventKind::Expired), "{kinds:?}");
    let mut k = Kernel::new(4);
    let mut lim = config("lim");
    lim.limits.max_fires = Some(1);
    let hl = k.register_config(0, Ring::Reactor, Rights::ALL, Arc::new(lim), 0).unwrap();
    let t = k.trigger(hl, Event::ExternalChannel { channel: "lim".into() }, 1, || true).unwrap();
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert!(k.trigger(hl, Event::ExternalChannel { channel: "lim".into() }, 2, || true).is_none());
    let kinds: Vec<_> = k.drain_events().into_iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&ConfigEventKind::Exhausted), "{kinds:?}");
    // An older generation's round cannot revive after reincarnation.
    let mut k = Kernel::new(4);
    let c1 = Arc::new(config("old"));
    let old = k.register_config(0, Ring::System, Rights::ALL, c1, 0).unwrap();
    assert!(k.bind_config_prompt(old, point()));
    let mut h = Harness::new(k);
    h.allow(old, old, "reincarnate").unwrap();
    h.allow(old, old, "write:lifecycle.renew_mode").unwrap();
    let mut old_turn = h
        .kernel_mut()
        .trigger(old, Event::ExternalChannel { channel: "old".into() }, 1, || true)
        .unwrap();
    let receipt = h
        .tg(&mut old_turn, r#"reincarnate T1 {"lifecycle":{"renew_mode":"auto"}}"#, 2)
        .unwrap();
    let new_id = receipt.as_str().expect("new generation id").to_owned();
    let new = h.resolve(&new_id).unwrap();
    assert_ne!(old, new);
    assert_eq!(h.finish(old_turn), Outcome::Stale);
    assert_eq!(h.kernel().state(new).unwrap().fires(), 0);
    assert_eq!(h.kernel().state(new).unwrap().status(), Status::Running);
}

// ---------------------------------------------------------------------------
// W2.4 targeted revocation
// ---------------------------------------------------------------------------

#[test]
fn w2_4_targeted_stop_fire_stop_all_pause_resume_and_cascade() {
    use hyperreactor_kernel::{
        Decision, Kernel, Outcome, Rights, Ring,
        contract::{
            Status,
            config::{ExternalSpec, SourceKind, TargetKind},
        },
        harness::{Error as HError, Harness},
        triggers::Event,
    };
    use serde_json::json;
    use std::sync::Arc;
    fn config(channel: &str) -> hyperreactor_kernel::contract::TriggerConfig {
        let mut c = base_config_for("identity.group");
        c.identity.id.clear();
        c.source.kind = SourceKind::External;
        c.source.external = Some(ExternalSpec { channel: channel.into() });
        c.target.kind = TargetKind::Llm;
        c.limits.max_fires = Some(10);
        c.limits.expires_at_us = Some(10_000_000);
        c
    }
    let mut k = Kernel::new(8);
    let a = k.register_config(0, Ring::System, Rights::ALL, Arc::new(config("a")), 0).unwrap();
    let b = k.register_config(1, Ring::System, Rights::ALL, Arc::new(config("b")), 0).unwrap();
    let c = k.register_config(2, Ring::System, Rights::ALL, Arc::new(config("c")), 0).unwrap();
    let mut h = Harness::new(k);
    h.allow(a, b, "pause").unwrap();
    h.allow(a, b, "resume").unwrap();
    h.allow(a, b, "stop").unwrap();
    h.allow(a, b, "@stop").unwrap();
    let receipt = manage(&mut h, a, "a", "grant T3 T2 stop", 1);
    assert_eq!(receipt, Ok(json!(true)), "A delegates stop on B to C: {receipt:?}");
    assert!(h.has(c, b, "stop"));
    // Unauthorized target C: every attempt is refused and leaves C alive.
    for line in ["pause T3", "resume T3", "stop T3 fire", "stop T3 all"] {
        assert_eq!(manage(&mut h, a, "a", line, 2), Err(HError::Denied), "{line}");
    }
    let ct = h
        .kernel_mut()
        .trigger(c, Event::ExternalChannel { channel: "c".into() }, 3, || true)
        .unwrap();
    h.kernel_mut().fail(ct);
    // Pause is reversible on the authorized target only.
    assert_eq!(manage(&mut h, a, "a", "pause T2", 4), Ok(json!(true)));
    assert_eq!(h.kernel().state(b).unwrap().status(), Status::Paused);
    assert!(
        h.kernel_mut()
            .trigger(b, Event::ExternalChannel { channel: "b".into() }, 5, || true)
            .is_none()
    );
    assert_eq!(h.kernel().state(c).unwrap().status(), Status::Running);
    assert_eq!(manage(&mut h, a, "a", "resume T2", 6), Ok(json!(true)));
    assert_eq!(h.kernel().state(b).unwrap().status(), Status::Running);
    // A round of B is in flight when stop fire arrives: B keeps its handle,
    // stops emitting, and the in-flight round finishes under its old snapshot.
    let b_round = h
        .kernel_mut()
        .trigger(b, Event::ExternalChannel { channel: "b".into() }, 7, || true)
        .unwrap();
    assert_eq!(manage(&mut h, a, "a", "stop T2 fire", 8), Ok(json!(true)));
    assert!(h.kernel().is_stopped(b));
    assert!(h.kernel().permits(b, Rights::HID), "stop fire keeps other rights");
    assert!(!h.kernel().permits(b, Rights::FIRE));
    assert!(h.resolve("T2").is_ok(), "stop fire keeps the generation addressable");
    assert!(
        h.kernel_mut()
            .trigger(b, Event::ExternalChannel { channel: "b".into() }, 9, || true)
            .is_none()
    );
    assert_eq!(h.kernel_mut().finish(b_round, Decision::Silent), Outcome::Continued);
    // Cascade: withdrawing A's manage grant on B invalidates the grant A
    // issued to C; A's own use grant on B survives.
    h.withdraw(a, b, "@stop");
    assert!(!h.has(c, b, "stop"), "downstream grant must die with its upstream");
    assert!(h.has(a, b, "stop"), "A keeps its separate use grant");
    // C can no longer stop B (its only grant is gone), A still can.
    assert_eq!(manage(&mut h, c, "c", "stop T2 all", 10), Err(HError::Denied));
    // C stays untouched throughout; B's full revocation invalidates old handles.
    let old_b = b;
    assert_eq!(manage(&mut h, a, "a", "stop T2 all", 11), Ok(json!(true)));
    assert!(h.resolve("T2").is_err(), "old handle invalid after full revocation");
    assert!(!h.has(a, old_b, "stop"), "grants on the destroyed target are gone");
    assert!(
        h.kernel_mut()
            .trigger(old_b, Event::ExternalChannel { channel: "b".into() }, 12, || true)
            .is_none()
    );
    assert!(h.kernel().state(c).is_some(), "C must keep running");
    assert!(!h.has(a, c, "stop"));
}


// ---------------------------------------------------------------------------
// W2.5 three-Ring menus and parser/executor agreement
// ---------------------------------------------------------------------------

fn test_policy() -> hyperreactor_kernel::security::Policy {
    use hyperreactor_kernel::security::{Mode, Policy, Rule};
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

fn menu_config(label: &str, ring: Ring) -> hyperreactor_kernel::contract::TriggerConfig {
    use hyperreactor_kernel::contract::config::{
        BlockKind, BlockSpec, ExternalSpec, SourceKind, TargetKind,
    };
    let mut config = hyperreactor_kernel::contract::TriggerConfig::default();
    config.identity.ring = ring;
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "*".into() });
    config.target.kind = TargetKind::Llm;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: label.into(),
        ..Default::default()
    }];
    config.input.tools.core = true;
    config.input.tools.tail = vec!["click".into(), "speak".into()];
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(20_000_000);
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    config
}

fn menu_host(enable: &[&str], tools_enabled: bool) -> (
    hyperreactor_kernel::host::Host,
    hyperreactor_kernel::transport::testing::ScriptedTransport,
) {
    use hyperreactor_kernel::{
        Ring as RtRing, Rights,
        host::{
            Host, HostDeps, ManualClock,
            config::HostConfig,
            testing::{RecordingDevice, RecordingOutput},
        },
        obs::EventBus,
        transport::testing::{ScriptedTransport, Step},
    };
    use std::sync::Arc;
    let mut config = HostConfig::default();
    config.concurrency.slots = if tools_enabled { 16 } else { 6 };
    config.tools.enabled = tools_enabled;
    config.security.policy = test_policy();
    let device = Arc::new(RecordingDevice::default());
    let output = Arc::new(RecordingOutput::new());
    let transport = ScriptedTransport::repeating(vec![Step::Block]);
    let mut host = Host::new(
        config,
        HostDeps {
            device,
            output,
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    if !enable.is_empty() {
        host.enable_core_tools(enable.iter().copied());
    }
    use hyperreactor_kernel::contract::config::Ring as CRing;
    for (slot, (runtime, contract, label)) in [
        (RtRing::System, CRing::System, "ring-system"),
        (RtRing::Supervisor, CRing::Supervisor, "ring-supervisor"),
        (RtRing::Reactor, CRing::Reactor, "ring-reactor"),
    ]
    .into_iter()
    .enumerate()
    {
        let config = menu_config(label, contract);
        host.register(slot, runtime, Rights::ALL, Arc::new(config), NOW)
            .unwrap_or_else(|e| panic!("register {label}: {e:?}"));
    }
    (host, transport)
}

fn request_for<'a>(
    requests: &'a [hyperreactor_kernel::transport::ModelRequest],
    label: &str,
) -> &'a hyperreactor_kernel::transport::ModelRequest {
    requests
        .iter()
        .find(|request| {
            request
                .input
                .iter()
                .any(|item| item.to_string().contains(label))
        })
        .unwrap_or_else(|| panic!("no request for {label}; got {}", requests.len()))
}

fn tool_names(request: &hyperreactor_kernel::transport::ModelRequest) -> Vec<String> {
    request
        .tools
        .as_ref()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn tg_tool(request: &hyperreactor_kernel::transport::ModelRequest) -> serde_json::Value {
    request
        .tools
        .as_ref()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "tg")
        .cloned()
        .expect("a tg tool")
}

#[test]
fn w2_5_three_ring_menus_follow_exposure_and_current_handlers() {
    use hyperreactor_kernel::{
        Ring as RtRing, Rights,
        contract::{
            config::{BlockKind, BlockSpec, ExternalSpec, SourceKind, TargetKind},
            tg::Exposure,
        },
        host::{
            Host, HostDeps, ManualClock,
            config::HostConfig,
            testing::{RecordingDevice, RecordingOutput},
        },
        obs::EventBus,
        transport::{
            TransportEvent,
            testing::{ScriptedTransport, Step},
        },
        triggers::Event,
    };
    use serde_json::json;
    use std::sync::Arc;
    use hyperreactor_kernel::contract::config::Ring as CRing;
    let (mut host, transport) = menu_host(&[], true);
    host.deliver(Event::External, NOW);
    for _ in 0..2000 {
        if transport.requests().len() >= 3 {
            break;
        }
        host.step(NOW);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 3, "one request per Ring");
    let sys = request_for(&requests, "ring-system");
    let sup = request_for(&requests, "ring-supervisor");
    let react = request_for(&requests, "ring-reactor");

    // Current handlers only: the unified host installs the real macro handler,
    // so Ring 0/1 may see `define` (Ring 2 is never a publisher) and a
    // granted Trigger may see `macro` (no grant exists here). `drag` has no
    // executable single-endpoint shape and is not declared. The W6 archive is
    // wired into this host, so edit and sql are real handlers.
    for request in [sys, sup, react] {
        let names = tool_names(request);
        for expected in [
            "tg", "click", "speak", "signal", "call", "reply", "text", "wait",
            "end", "renew", "any", "track", "program",
        ] {
            assert!(names.contains(&expected.to_owned()), "missing {expected}: {names:?}");
        }
        #[cfg(feature = "sqlite")] {
            for expected in ["edit", "sql"] {
                assert!(names.contains(&expected.to_owned()), "missing W6 archive handler {expected}: {names:?}");
            }
        }
        #[cfg(not(feature = "sqlite"))] {
            for absent in ["edit", "sql"] {
                assert!(!names.contains(&absent.to_owned()), "unwired archive handler declared: {names:?}");
            }
        }
        for absent in [
            "dblclick", "move", "scroll", "hover", "fill", "press", "key_down",
            "key_up", "hold_key", "hold_button", "focus", "virtual_click",
            "display", "announce", "capture", "drag", "macro",
            "tool_search",
        ] {
            assert!(!names.contains(&absent.to_owned()), "unhandled {absent} declared: {names:?}");
        }
        // The suffix keeps the configured order and the authorized Actions menu.
        assert_eq!(request.input.len(), 1, "only the round suffix, no history yet");
        let content = request.input[0]["content"].as_array().unwrap();
        // P01 appends the volatile clock notice as a separate outbound item; it
        // is not a committed message and is the only additional content part.
        assert_eq!(content.len(), 3, "configured text + Actions menu + volatile clock notice: {content:?}");
        assert_eq!(content[1]["text"], json!("Actions: [click, speak]"));
        assert!(content[2]["text"].as_str().is_some_and(|text| text.starts_with("[HR_CLOCK] now_ms=")), "unexpected third content item: {content:?}");
    }
    // The publisher entry is a Ring 0/1 tool: both see `define`, Ring 2 does
    // not. Without a live use grant none sees the `macro` invoker.
    for adm in [sys, sup] {
        assert!(tool_names(adm).contains(&"define".to_owned()), "publisher Ring missing define: {:?}", tool_names(adm));
    }
    assert!(!tool_names(react).contains(&"define".to_owned()), "Ring 2 offered define: {:?}", tool_names(react));
    // Ring 0 advertises the complete grammar.
    let sys_tg = tg_tool(sys);
    let full_grammar = Exposure::complete(CRing::System).grammar();
    assert!(
        sys_tg["description"].as_str().unwrap().contains(full_grammar),
        "Ring0 tg: {sys_tg}"
    );
    assert!(sys_tg["parameters"]["properties"]["cmd"].get("enum").is_none());
    // Ring 1 advertises its default management subset, not only '+'.
    let sup_tg = tg_tool(sup);
    let default_grammar = Exposure::for_ring(CRing::Supervisor).grammar();
    assert_eq!(default_grammar, "+ Tn+ list get set pause resume renew stop");
    let sup_desc = sup_tg["description"].as_str().unwrap();
    assert!(sup_desc.contains(default_grammar), "Ring1 tg: {sup_tg}");
    for forbidden in [
        "new <anchor>", "copy Tn", "delete Tn", "extend Tn", "reincarnate Tn",
        "grant <who>", "revoke <who>", "perms [Tn]",
    ] {
        assert!(!sup_desc.contains(forbidden), "Ring1 offers {forbidden}: {sup_tg}");
    }
    assert!(sup_tg["parameters"]["properties"]["cmd"].get("enum").is_none());
    // Ring 2 has no extra tool-selection step and only renews.
    let react_tg = tg_tool(react);
    assert_eq!(
        react_tg["parameters"]["properties"]["cmd"]["enum"],
        json!(["+"])
    );
    let mut base_without_publish = tool_names(sys);
    base_without_publish.retain(|name| name != "define");
    assert_eq!(tool_names(react), base_without_publish, "Ring2 core menu is the base menu without the publisher tool");

    // A subsystem that actually wires a handler can declare it before
    // registration; the menu then includes it without hardcoded removal.
    // A host that declares handlers offers them in the final request.
    let (mut host2, transport2) = menu_host(&["macro", "define", "edit", "sql"], true);
    host2.deliver(Event::External, NOW);
    for _ in 0..2000 {
        if transport2.requests().len() >= 3 {
            break;
        }
        host2.step(NOW);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let req2 = transport2.requests();
    let enabled_names = tool_names(request_for(&req2, "ring-system"));
    for name in ["define", "edit", "sql"] {
        assert!(enabled_names.contains(&name.to_owned()), "enabled capability missing: {name} in {enabled_names:?}");
    }
    assert!(!enabled_names.contains(&"macro".to_owned()), "macro advertised without a live use grant: {enabled_names:?}");

    // With tools disabled there is no any/track trigger or tool program, so
    // those names are not advertised either.
    let (mut host3, tx3) = menu_host(&[], false);
    host3.deliver(Event::External, NOW);
    for _ in 0..2000 {
        if tx3.requests().len() >= 3 {
            break;
        }
        host3.step(NOW);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let reqs = tx3.requests();
    let sys3 = request_for(&reqs, "ring-system");
    let names3 = tool_names(sys3);
    for absent in ["any", "track", "program", "macro"] {
        assert!(!names3.contains(&absent.to_owned()), "{absent} declared without handler: {names3:?}");
    }
    assert!(names3.contains(&"define".to_owned()), "Ring 1 publisher entry exists with tools disabled: {names3:?}");
    #[cfg(feature = "sqlite")]
    for present in ["edit", "sql"] {
        assert!(names3.contains(&present.to_owned()), "W6 archive handler missing: {present} in {names3:?}");
    }
    #[cfg(not(feature = "sqlite"))]
    for absent in ["edit", "sql"] {
        assert!(!names3.contains(&absent.to_owned()), "unwired archive handler declared: {names3:?}");
    }
    let _ = (BlockKind::Text, BlockSpec::default(), ExternalSpec { channel: String::new() }, SourceKind::External, TargetKind::Llm, TransportEvent::Completed { usage: None });
}

#[test]
fn w2_5_three_rings_same_grants_parse_and_execute_their_own_menu() {
    use hyperreactor_kernel::{
        Kernel, Rights, Ring,
        contract::{
            Status, TriggerConfig,
            config::{ExternalSpec, SourceKind, TargetKind},
        },
        harness::{Error as HError, Harness, schema},
        inference::Protocol,
        prompt::CachePoint,
        triggers::Event,
    };
    use serde_json::{Value, json};
    use std::sync::Arc;
    fn config(channel: &str) -> TriggerConfig {
        let mut c = base_config_for("identity.group");
        c.identity.id.clear();
        c.source.kind = SourceKind::External;
        c.source.external = Some(ExternalSpec { channel: channel.into() });
        c.target.kind = TargetKind::Llm;
        c.limits.max_fires = Some(20);
        c.limits.expires_at_us = Some(20_000_000);
        c
    }
    let mut k = Kernel::new(16);
    let a = k.register_config(0, Ring::System, Rights::ALL, Arc::new(config("ra")), 0).unwrap();
    let b = k.register_config(1, Ring::Supervisor, Rights::ALL, Arc::new(config("rb")), 0).unwrap();
    let c = k.register_config(2, Ring::Reactor, Rights::ALL, Arc::new(config("rc")), 0).unwrap();
    let ta = k.register_config(3, Ring::Reactor, Rights::ALL, Arc::new(config("ta")), 0).unwrap();
    let tb = k.register_config(4, Ring::Reactor, Rights::ALL, Arc::new(config("tb")), 0).unwrap();
    let tc = k.register_config(5, Ring::Reactor, Rights::ALL, Arc::new(config("tc")), 0).unwrap();
    let point = || CachePoint::committed(vec![], vec![schema()], Protocol::Functions).unwrap();
    for target in [ta, tb, tc] {
        assert!(k.bind_config_prompt(target, point()));
    }
    let mut h = Harness::new(k);
    // Same grant set for every Ring on its own target.
    let rights = [
        "read",
        "write:inference.effort",
        "write:limits",
        "pause",
        "resume",
        "stop",
        "delete",
        "copy",
        "new",
        "reincarnate",
        "@read",
    ];
    for (ring, target) in [(a, ta), (b, tb), (c, tc)] {
        for right in rights {
            h.allow(ring, target, right)
                .unwrap_or_else(|e| panic!("allow {right}: {e:?}"));
        }
    }
    fn run(
        h: &mut Harness,
        ring: hyperreactor_kernel::Handle,
        channel: &str,
        line: &str,
        now: u64,
    ) -> Result<Value, HError> {
        let mut t = h
            .kernel_mut()
            .trigger(
                ring,
                Event::ExternalChannel { channel: channel.into() },
                now,
                || true,
            )
            .unwrap();
        let out = h.tg(&mut t, line, now);
        h.kernel_mut().fail(t);
        out
    }
    // Ring 2: only '+' / 'Tn+', despite the same grants.
    let mut t = h
        .kernel_mut()
        .trigger(c, Event::ExternalChannel { channel: "rc".into() }, 1, || true)
        .unwrap();
    assert_eq!(h.tg(&mut t, "+", 1), Ok(json!(true)));
    assert_eq!(h.finish(t), hyperreactor_kernel::Outcome::Continued);
    let mut t = h
        .kernel_mut()
        .trigger(c, Event::ExternalChannel { channel: "rc".into() }, 2, || true)
        .unwrap();
    assert_eq!(h.tg(&mut t, "T3+", 2), Ok(json!(true)));
    assert_eq!(h.finish(t), hyperreactor_kernel::Outcome::Continued);
    let tc_round = h
        .kernel_mut()
        .trigger(tc, Event::ExternalChannel { channel: "tc".into() }, 2, || true)
        .unwrap();
    let tc_before = h.kernel().config(tc).unwrap().clone();
    for line in [
        "list",
        "get T6",
        "set T6 {\"inference\":{\"effort\":\"high\"}}",
        "pause T6",
        "resume T6",
        "stop T6 fire",
        "stop T6 all",
        "delete T6",
        "copy T6",
        "extend T6 {\"limits\":{\"max_fires\":5}}",
        "new base {\"source\":{\"kind\":\"external\"}}",
        "grant T1 T6 read",
        "reincarnate T6 {}",
        "perms",
    ] {
        assert_eq!(run(&mut h, c, "rc", line, 3), Err(HError::Denied), "Ring2 {line}");
    }
    assert_eq!(h.kernel().config(tc).unwrap().inference.effort, tc_before.inference.effort);
    assert_eq!(h.kernel().state(tc).unwrap().status(), Status::Running);
    assert_eq!(h.kernel_mut().finish(tc_round, hyperreactor_kernel::Decision::Renew), hyperreactor_kernel::Outcome::Continued);
    // Ring 1: default subset succeeds; commands outside the subset are refused
    // with the same grants present.
    let mut t = h
        .kernel_mut()
        .trigger(b, Event::ExternalChannel { channel: "rb".into() }, 4, || true)
        .unwrap();
    assert_eq!(h.tg(&mut t, "+", 4), Ok(json!(true)));
    h.kernel_mut().fail(t);
    assert!(run(&mut h, b, "rb", "list", 5).is_ok());
    assert!(run(&mut h, b, "rb", "get T5", 5).is_ok());
    assert_eq!(run(&mut h, b, "rb", "set T5 {\"inference\":{\"effort\":\"high\"}}", 5), Ok(json!(true)));
    assert_eq!(format!("{:?}", h.kernel().config(tb).unwrap().inference.effort), "High");
    assert_eq!(run(&mut h, b, "rb", "pause T5", 6), Ok(json!(true)));
    assert_eq!(h.kernel().state(tb).unwrap().status(), Status::Paused);
    assert_eq!(run(&mut h, b, "rb", "resume T5", 7), Ok(json!(true)));
    assert_eq!(h.kernel().state(tb).unwrap().status(), Status::Running);
    for line in [
        "delete T5",
        "copy T5",
        "extend T5 {\"limits\":{\"max_fires\":5}}",
        "new base {\"source\":{\"kind\":\"external\"}}",
        "grant T1 T5 read",
        "reincarnate T5 {}",
        "perms",
    ] {
        assert_eq!(run(&mut h, b, "rb", line, 8), Err(HError::Denied), "Ring1 {line}");
    }
    assert!(h.kernel().state(tb).is_some());
    assert_eq!(run(&mut h, b, "rb", "stop T5 fire", 9), Ok(json!(true)));
    assert!(h.kernel().is_stopped(tb));
    assert!(h.resolve("T5").is_ok());
    // Ring 0: the complete grammar works with the same grants.
    let mut t = h
        .kernel_mut()
        .trigger(a, Event::ExternalChannel { channel: "ra".into() }, 10, || true)
        .unwrap();
    assert_eq!(h.tg(&mut t, "+", 10), Ok(json!(true)));
    h.kernel_mut().fail(t);
    assert!(run(&mut h, a, "ra", "list", 11).is_ok());
    assert!(run(&mut h, a, "ra", "get T4", 11).is_ok());
    assert_eq!(run(&mut h, a, "ra", "set T4 {\"inference\":{\"effort\":\"high\"}}", 11), Ok(json!(true)));
    assert_eq!(format!("{:?}", h.kernel().config(ta).unwrap().inference.effort), "High");
    assert_eq!(run(&mut h, a, "ra", "extend T4 {\"limits\":{\"max_fires\":5}}", 12), Ok(json!(true)));
    let copied = run(&mut h, a, "ra", "copy T4", 13).unwrap();
    let copied_id = copied.as_str().expect("copy id").to_owned();
    assert_eq!(run(&mut h, a, "ra", "delete T7", 14), Ok(json!(true)));
    assert!(h.resolve(&copied_id).is_err());
    assert_eq!(run(&mut h, a, "ra", "grant T2 T4 read", 15), Ok(json!(true)));
    assert!(h.has(b, ta, "read"));
    assert_eq!(run(&mut h, a, "ra", "stop T4 fire", 16), Ok(json!(true)));
    assert!(h.kernel().is_stopped(ta));
    assert!(h.resolve("T4").is_ok());
    // Ring 2 never gained management through the same grants.
    assert_eq!(run(&mut h, c, "rc", "list", 17), Err(HError::Denied));
}

// ---------------------------------------------------------------------------
// W2.6 history tool definitions do not grant new rights
// ---------------------------------------------------------------------------

#[test]
fn w2_6_old_history_tools_neither_reauthorize_nor_add_model_calls() {
    use hyperreactor_kernel::{
        Rights, Ring as RtRing,
        contract::{
            ConfigVersion, TriggerConfig,
            config::{BlockKind, BlockSpec, ExternalSpec, SourceKind, TargetKind},
        },
        host::{
            Host, HostDeps, ManualClock,
            assembly,
            config::HostConfig,
            testing::{RecordingDevice, RecordingOutput},
        },
        obs::EventBus,
        prompt::CachePoint,
        transport::{
            TransportEvent,
            testing::{ScriptedTransport, Step},
        },
        triggers::Event,
    };
    use serde_json::json;
    use std::sync::Arc;
    let transport = ScriptedTransport::new(vec![vec![
        // Three attempts from the old history vocabulary: renew, a full
        // grammar command and a macro tool definition from an old search.
        Step::Event(TransportEvent::FunctionArgsDone {
            call_id: "c1".into(),
            name: "tg".into(),
            arguments: r#"{"cmd":"+"}"#.into(),
        }),
        Step::Event(TransportEvent::FunctionArgsDone {
            call_id: "c2".into(),
            name: "tg".into(),
            arguments: r#"{"cmd":"list"}"#.into(),
        }),
        Step::Event(TransportEvent::FunctionArgsDone {
            call_id: "c3".into(),
            name: "macro".into(),
            arguments: r#"{"id":"A"}"#.into(),
        }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]);
    let mut hc = HostConfig::default();
    hc.concurrency.slots = 2;
    hc.tools.enabled = false;
    hc.security.policy = test_policy();
    let mut host = Host::new(
        hc,
        HostDeps {
            device: Arc::new(RecordingDevice::default()),
            output: Arc::new(RecordingOutput::new()),
            model: Some(Arc::new(transport.clone())),
            bus: EventBus::default(),
            programs: Default::default(),
            runners: Vec::new(),
            clock: Arc::new(ManualClock::new(NOW)),
        },
    );
    let mut config = TriggerConfig::default();
    config.identity.ring = hyperreactor_kernel::contract::config::Ring::Reactor;
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec { channel: "*".into() });
    config.target.kind = TargetKind::Llm;
    config.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: "go".into(),
        ..Default::default()
    }];
    config.input.tools.core = true;
    config.limits.max_fires = Some(10);
    config.limits.expires_at_us = Some(20_000_000);
    config.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    let handle = host
        .register(0, RtRing::Reactor, Rights::ALL, Arc::new(config.clone()), NOW)
        .unwrap();
    // Revoke the call/renew right of this generation before the round.
    assert!(host
        .kernel_mut()
        .revoke(None, handle, Rights::RENEW, |_, _, _| true));
    // An old prefix carries history bytes with old tool definitions and an old
    // full core catalog; the current host only has handlers for its base set
    // plus the W6 edit/sql archive handlers, never macro/define/drag.
    let history = vec![
        json!({"role": "system", "content": "old system"}),
        json!({"type": "function_call", "name": "tg", "call_id": "old", "arguments": "{\"cmd\":\"list\"}"}),
        json!({"type": "function_call_output", "call_id": "old", "output": "ok"}),
        json!({"type": "tool_search_output", "tools": [
            {"type": "function", "name": "macro", "parameters": {}},
            {"type": "function", "name": "tg", "parameters": {"type": "object"}}
        ]}),
    ];
    let old_point = CachePoint::committed(
        history.clone(),
        assembly::core_tools(),
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    assert!(host.kernel_mut().retarget_prompt_from(handle, old_point, None));
    host.deliver(Event::External, NOW);
    let mut now = NOW;
    for _ in 0..2000 {
        host.step(now);
        now += 1_000;
        if transport.requests().len() >= 1
            && host.rounds().is_empty()
            && host.llm_rounds().is_empty()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "checking history made no extra model call");
    let request = &requests[0];
    assert_eq!(request.input[..history.len()], history[..], "history bytes preserved");
    let tools = request.tools.as_ref().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for gone in ["macro", "define", "drag"] {
        assert!(!names.contains(&gone), "old tool {gone} is current: {names:?}");
    }
    #[cfg(feature = "sqlite")]
    for present in ["edit", "sql"] {
        assert!(names.contains(&present), "wired archive handler missing: {present} in {names:?}");
    }
    #[cfg(not(feature = "sqlite"))]
    for gone in ["edit", "sql"] {
        assert!(!names.contains(&gone), "unwired archive handler declared: {names:?}");
    }
    let tg_tool = tools.iter().find(|tool| tool["name"] == "tg").unwrap();
    assert_eq!(
        tg_tool["parameters"]["properties"]["cmd"]["enum"],
        json!(["+"])
    );
    // The old history positions stay in the prefix; the new suffix follows.
    assert!(request.input.last().unwrap()["content"][0]["text"] == json!("go"));
    // None of the attempts took effect: no version change, still running and
    // its renew bit is still gone.
    let state = host.kernel().state(handle).expect("still alive");
    assert_eq!(state.version(), ConfigVersion::FIRST);
    assert_eq!(state.status(), hyperreactor_kernel::contract::Status::Running);
    assert!(!host.kernel().permits(handle, Rights::RENEW));
    let refused: Vec<_> = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|event| {
            event.kind == hyperreactor_kernel::obs::EventKind::Other("intent.refused".into())
        })
        .collect();
    assert!(
        refused.len() >= 3,
        "the rejected old-vocabulary calls are reported: {refused:?}"
    );
    let _ = (BlockKind::Text, BlockSpec::default(), ExternalSpec { channel: String::new() }, SourceKind::External, TargetKind::Llm);
}
