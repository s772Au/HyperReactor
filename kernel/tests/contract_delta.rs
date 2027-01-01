//! Atomic deltas and whole-tree validation.

use hyperreactor_kernel::contract::config::{
    BlockKind, BlockSpec, ConditionSpec, EditOp, ExternalSpec, FeedSpec, FeedWindow, GuardKind,
    GuardSpec, LatestWindow, MacroRef, Missed, Policy, ProgramRef, Protocol, Roi, RpmClass,
    SampleAt, SignalSpec, SourceKind, TargetKind, ToolSearch, TriggerConfig, ENCODINGS,
    KERNEL_PROGRAM_ID, LIFECYCLE_VERBS,
};
use hyperreactor_kernel::contract::delta::{
    MAX_APPEND_AHEAD, MAX_CHANGED_LEAVES, MAX_PATCH_BYTES, PatchMode, Reject, apply_delta,
    apply_patch, leaves_of,
};
use hyperreactor_kernel::contract::field::ChangeClass;
use hyperreactor_kernel::contract::validate::{
    LIST_CAPS, MAX_NAME, MAX_TEXT, Violation, array_too_long, validate, validate_at,
};
use serde_json::{Value, json};
use std::time::Instant;

#[path = "test_helpers/path.rs"]
mod test_path;

use test_path::path;

/// A valid 10 Hz model Trigger with thirty rounds.
fn periodic() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.period_ms = Some(100);
    config.limits.max_fires = Some(30);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config
}

fn once() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Once;
    config.source.at_ms = Some(1_000);
    config.limits.max_fires = Some(1);
    config
}

fn program() -> TriggerConfig {
    let mut config = periodic();
    config.target.kind = TargetKind::Program;
    config.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".into(),
    });
    config.target.policy = Policy::Ordered;
    // A program round draws no model quota.
    config.limits.budget.rpm_class = RpmClass::Shared;
    config
}

fn voice() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::External;
    config.source.external = Some(ExternalSpec {
        channel: "voice".into(),
    });
    config.limits.max_fires = Some(100);
    config.limits.budget.rpm_class = RpmClass::Voice;
    config
}

fn change<'a>(changes: &'a [hyperreactor_kernel::contract::FieldChange], p: &str) -> &'a hyperreactor_kernel::contract::FieldChange {
    changes
        .iter()
        .find(|c| c.path == path(p))
        .unwrap_or_else(|| panic!("no change for {p}"))
}

fn rules(config: &TriggerConfig) -> Vec<(&'static str, String)> {
    validate(config)
        .expect_err("configuration must be invalid")
        .iter()
        .map(|v| (v.rule, v.path.clone()))
        .collect()
}

fn expect_rule(config: &TriggerConfig, rule: &str, at: &str) {
    let found = rules(config);
    assert!(
        found
            .iter()
            .any(|(r, p)| *r == rule && p == at),
        "expected rule {rule} at {at}, got {found:?}"
    );
}

fn with(mut config: TriggerConfig, edit: impl FnOnce(&mut TriggerConfig)) -> TriggerConfig {
    edit(&mut config);
    config
}

fn feed_with(window: FeedWindow) -> FeedSpec {
    FeedSpec {
        id: 2,
        window,
        ..Default::default()
    }
}

fn latest(count: u32, max_age_ms: u64) -> FeedWindow {
    FeedWindow {
        latest: Some(LatestWindow { count, max_age_ms }),
        ..Default::default()
    }
}

#[test]
fn the_bases_validate() {
    for config in [periodic(), once(), program(), voice()] {
        assert_eq!(validate(&config), Ok(()));
    }
}

#[test]
fn a_hot_field_is_accepted_and_reported() {
    let base = periodic();
    let (next, changes) = apply_delta(&base, &json!({"inference": {"effort": "high"}}))
        .expect("hot edit applies");
    assert_eq!(next.inference.effort.as_str(), "high");
    assert_eq!(changes.len(), 1);
    let c = change(&changes, "inference.effort");
    assert_eq!(c.before, Some(json!("none")));
    assert_eq!(c.after, json!("high"));
    assert!(c.changed());
    assert_eq!(base.inference.effort.as_str(), "none", "base is untouched");
}

#[test]
fn a_hot_field_with_a_bad_value_is_rejected() {
    let base = periodic();
    let before = base.to_value();
    let err = apply_delta(&base, &json!({"inference": {"effort": "extreme"}}))
        .expect_err("an unlisted enum value is a type mismatch");
    assert_eq!(
        err,
        Reject::TypeMismatch {
            path: "inference.effort".into(),
            expected: "enum(none|low|medium|high|xhigh|max)".into()
        }
    );
    assert_eq!(base.to_value(), before);
}

#[test]
fn a_drain_field_is_accepted() {
    let base = periodic();
    let (next, changes) = apply_delta(
        &base,
        &json!({"validity": {"max_age_ms": 450, "skip_after_newer_success": true}}),
    )
    .expect("drain edit applies");
    assert_eq!(next.validity.max_age_ms, Some(450));
    assert!(next.validity.skip_after_newer_success);
    assert_eq!(changes.len(), 2);
    assert_eq!(change(&changes, "validity.max_age_ms").before, Some(Value::Null));
    assert_eq!(change(&changes, "validity.max_age_ms").after, json!(450));
    assert_eq!(
        change(&changes, "validity.skip_after_newer_success").before,
        Some(json!(false))
    );
}

#[test]
fn a_drain_field_with_a_bad_value_is_rejected() {
    let base = periodic();
    let err = apply_delta(&base, &json!({"validity": {"max_age_ms": 0}}))
        .expect_err("zero is not an age");
    match err {
        Reject::Invalid(violations) => {
            assert_eq!(violations.len(), 1);
            assert_eq!(violations[0].rule, "validity.max_age_ms.positive");
            assert_eq!(violations[0].path, "validity.max_age_ms");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn an_immutable_field_is_accepted_at_creation_and_rejected_in_a_delta() {
    let base = periodic();
    let patch = json!({"lifecycle": {"grace": true}});
    let err = apply_delta(&base, &patch).expect_err("immutable fields are not editable");
    assert_eq!(
        err,
        Reject::ChangeClass {
            path: "lifecycle.grace".into(),
            class: ChangeClass::Immutable
        }
    );
    // Creation may set it.
    let (created, changes) =
        apply_patch(&base, &patch, PatchMode::Create).expect("creation may set an immutable field");
    assert_eq!(changes.len(), 1);
    assert_eq!(change(&changes, "lifecycle.grace").path, path("lifecycle.grace"));
    assert!(created.lifecycle.grace);
    assert_eq!(validate(&created), Ok(()));
}

#[test]
fn a_new_generation_field_is_accepted_at_creation_and_rejected_with_its_own_reason() {
    let base = periodic();
    for (patch, at) in [
        (json!({"identity": {"ring": "system"}}), "identity.ring"),
        (json!({"identity": {"owner": "T2"}}), "identity.owner"),
        (json!({"identity": {"scope": "private"}}), "identity.scope"),
    ] {
        let err = apply_delta(&base, &patch).expect_err("new generation fields are not editable");
        // The refusal has its own reason and points at `reincarnate`.
        assert_eq!(err, Reject::NeedsReincarnate { path: at.into() });
        assert!(err.to_string().contains("reincarnate"), "{err}");
        // Creation, copy and an authorized reincarnate may set them.
        let (created, changes) = apply_patch(&base, &patch, PatchMode::Create)
            .expect("creation may set a new generation field");
        assert_eq!(changes.len(), 1);
        assert_eq!(change(&changes, at).path, path(at));
        assert_eq!(validate(&created), Ok(()), "{at}");
    }
}

#[test]
fn a_drain_kind_switch_is_accepted_in_one_delta() {
    let base = periodic();

    // Source kind: periodic -> condition, clearing the periodic fields. A
    // condition Trigger shares the remainder, so the quota class moves too.
    let (next, changes) = apply_delta(
        &base,
        &json!({
            "source": {
                "kind": "condition",
                "period_ms": null,
                "at_ms": null,
                "first_ms": null,
                "jitter_ms": null,
                "condition": {"ref": "sql:orders", "edge": "rising", "cooldown_ms": 200}
            },
            "limits": {"budget": {"rpm_class": "shared"}}
        }),
    )
    .expect("a source kind switch applies");
    assert_eq!(next.source.kind, SourceKind::Condition);
    assert_eq!(next.limits.budget.rpm_class, RpmClass::Shared);
    assert_eq!(next.source.period_ms, None);
    assert_eq!(next.source.first_ms, None);
    assert_eq!(next.source.jitter_ms, None);
    let condition = next.source.condition.as_ref().expect("condition object");
    assert_eq!(condition.r#ref, "sql:orders");
    assert_eq!(condition.cooldown_ms, 200);
    assert_eq!(validate(&next), Ok(()));
    assert_eq!(change(&changes, "source.kind").before, Some(json!("periodic")));
    assert_eq!(change(&changes, "source.kind").after, json!("condition"));
    assert_eq!(change(&changes, "source.period_ms").before, Some(json!(100)));
    assert_eq!(change(&changes, "source.period_ms").after, Value::Null);
    assert_eq!(change(&changes, "source.condition.ref").before, None);
    assert_eq!(change(&changes, "source.condition.ref").after, json!("sql:orders"));
    assert_eq!(
        change(&changes, "limits.budget.rpm_class").before,
        Some(json!("reserved"))
    );
    assert_eq!(change(&changes, "limits.budget.rpm_class").after, json!("shared"));

    // The same switch without the quota class is refused as a whole: a
    // condition Trigger must share, and the base stays as it was.
    let before = base.to_value();
    let err = apply_delta(
        &base,
        &json!({
            "source": {
                "kind": "condition",
                "period_ms": null,
                "at_ms": null,
                "first_ms": null,
                "jitter_ms": null,
                "condition": {"ref": "sql:orders", "edge": "rising", "cooldown_ms": 200}
            }
        }),
    )
    .expect_err("a condition Trigger must share the remainder");
    match err {
        Reject::Invalid(violations) => {
            assert_eq!(violations.len(), 1);
            assert_eq!(violations[0].rule, "limits.budget.rpm_class.mismatch");
            assert_eq!(violations[0].path, "limits.budget.rpm_class");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(base.to_value(), before);
    assert_eq!(base.source.kind, SourceKind::Periodic);
    assert_eq!(base.source.period_ms, Some(100));
    assert_eq!(base.limits.budget.rpm_class, RpmClass::Reserved);

    // Target kind: model -> program.
    let (next, _) = apply_delta(
        &base,
        &json!({
            "target": {"kind": "program", "program": {"id": 17, "function": "predict"}},
            "limits": {"budget": {"rpm_class": "shared"}}
        }),
    )
    .expect("a target kind switch applies");
    assert_eq!(next.target.kind, TargetKind::Program);
    assert_eq!(validate(&next), Ok(()));

    // Output protocol is immutable: it is bound to the prefix and recipe, so
    // an edit delta cannot switch it in place. Creation may still choose it.
    let err = apply_delta(&base, &json!({"inference": {"protocol": "compact"}}))
        .expect_err("a protocol switch is not an edit");
    assert_eq!(
        err,
        Reject::ChangeClass {
            path: "inference.protocol".into(),
            class: ChangeClass::Immutable
        }
    );
    assert_eq!(base.to_value(), periodic().to_value(), "the refused edit leaves the base unchanged");
    let (created, _) = apply_patch(
        &base,
        &json!({"inference": {"protocol": "compact"}}),
        PatchMode::Create,
    )
    .expect("creation may choose the protocol");
    assert_eq!(created.inference.protocol, Protocol::Compact);
    assert_eq!(validate(&created), Ok(()));

    // A switch that leaves a stale field behind is still refused as a whole.
    let err = apply_delta(&base, &json!({"source": {"kind": "once"}}))
        .expect_err("at_ms is missing");
    assert!(matches!(err, Reject::Invalid(_)));
    // A drain field with a bad value is refused.
    let err = apply_delta(&base, &json!({"source": {"kind": "weekly"}}))
        .expect_err("unknown kind");
    assert!(matches!(err, Reject::TypeMismatch { .. }));
    // A kind field that is new_generation still has its own refusal.
    let err = apply_delta(&base, &json!({"identity": {"ring": "system"}}))
        .expect_err("ring is new_generation");
    assert_eq!(err, Reject::NeedsReincarnate { path: "identity.ring".into() });
}

#[test]
fn a_runtime_field_is_observable_and_rejected_in_a_delta() {
    let mut config = periodic();
    config.identity.id = "T3.2".into();
    assert_eq!(validate(&config), Ok(()));
    assert_eq!(config.leaf(&path("identity.id")), Some(json!("T3.2")));

    let err = apply_delta(&config, &json!({"identity": {"id": "T9"}}))
        .expect_err("the runtime id is not editable");
    assert_eq!(
        err,
        Reject::ChangeClass {
            path: "identity.id".into(),
            class: ChangeClass::Runtime
        }
    );
    let err = apply_patch(&config, &json!({"identity": {"id": "T9"}}), PatchMode::Create)
        .expect_err("creation does not take the id either");
    assert_eq!(
        err,
        Reject::ChangeClass {
            path: "identity.id".into(),
            class: ChangeClass::Runtime
        }
    );
}

#[test]
fn one_bad_leaf_rejects_the_whole_delta() {
    let base = with(periodic(), |c| {
        c.input.blocks.push(BlockSpec {
            text: "观察".into(),
            ..Default::default()
        });
    });
    let before = base.to_value();

    // The first two leaves are fine, the third is not.
    let err = apply_delta(
        &base,
        &json!({
            "inference": {"effort": "low"},
            "input": {"blocks": [{"text": "新的注入文本"}]},
            "source": {"period_ms": "fast"}
        }),
    )
    .expect_err("the delta is refused as a whole");
    assert_eq!(
        err,
        Reject::TypeMismatch {
            path: "source.period_ms".into(),
            expected: "uint".into()
        }
    );
    assert_eq!(base.to_value(), before, "the base is unchanged");
    assert_eq!(base.inference.effort.as_str(), "none");
    assert_eq!(base.input.blocks[0].text, "观察");

    // A leaf that fails validation also leaves nothing behind.
    let err = apply_delta(
        &base,
        &json!({
            "input": {"blocks": [{"text": "新的注入文本"}]},
            "source": {"jitter_ms": 500}
        }),
    )
    .expect_err("the delta is refused as a whole");
    assert!(matches!(err, Reject::Invalid(_)));
    assert_eq!(base.to_value(), before);

    // A new generation leaf among hot leaves.
    let err = apply_delta(
        &base,
        &json!({
            "input": {"blocks": [{"text": "新的注入文本"}]},
            "identity": {"owner": "T2"}
        }),
    )
    .expect_err("the delta is refused as a whole");
    assert!(matches!(err, Reject::NeedsReincarnate { .. }));
    assert_eq!(base.to_value(), before);
}

#[test]
fn unknown_fields_are_rejected() {
    let base = periodic();
    for (patch, at) in [
        (json!({"inference": {"temperature": 1}}), "inference.temperature"),
        (json!({"nope": 1}), "nope"),
        (json!({"source": {"kind": "periodic", "extra": true}}), "source.extra"),
        (json!({"input": {"blocks": [{"text": "x", "color": "red"}]}}), "input.blocks[0].color"),
        (json!({"capture": {"feeds": [{"formats": [], "codec": "h264"}]}}), "capture.feeds[0].codec"),
        (json!({"MS": 100}), "MS"),
        (json!({"v": 1}), "v"),
        (json!({"text": "x"}), "text"),
    ] {
        let err = apply_delta(&base, &patch).expect_err("unknown field");
        assert_eq!(err, Reject::UnknownField { path: at.into() }, "{patch}");
    }
}

#[test]
fn null_on_a_field_that_is_not_optional_is_rejected() {
    let base = periodic();
    for (patch, at) in [
        (json!({"source": null}), "source"),
        (json!({"source": {"kind": null}}), "source.kind"),
        (json!({"identity": {"owner": null}}), "identity.owner"),
        (json!({"lifecycle": {"enabled": null}}), "lifecycle.enabled"),
        (json!({"context": {"anchor": null}}), "context.anchor"),
        (json!({"input": {"blocks": null}}), "input.blocks"),
        (json!({"input": {"blocks": [null]}}), "input.blocks[0]"),
        (json!({"input": {"blocks": [{"text": null}]}}), "input.blocks[0].text"),
        (json!({"capture": {"feeds": [{"formats": null}]}}), "capture.feeds[0].formats"),
        (json!({"validity": {"guards": [{"entry": null}]}}), "validity.guards[0].entry"),
    ] {
        let err = apply_delta(&base, &patch).expect_err("null is refused");
        assert_eq!(err, Reject::Null { path: at.into() }, "{patch}");
    }
}

#[test]
fn null_clears_optional_leaves_and_objects() {
    let base = with(periodic(), |c| {
        c.identity.group = Some("g1".into());
        c.source.first_ms = Some(500);
        c.source.jitter_ms = Some(5);
        c.limits.expires_at_us = Some(9_000_000);
        c.limits.budget.burst = Some(200);
        c.limits.budget.burst_ttl_ms = Some(60_000);
        c.inference.model = Some("minimax-m4".into());
        c.context.rewind_after = Some(4);
        c.validity.max_age_ms = Some(450);
        c.capture.budget.max_images = Some(4);
        c.capture.feeds.push(FeedSpec {
            id: 2,
            roi: Some(Roi {
                x: 0,
                y: 0,
                w: 10,
                h: 10,
            }),
            window: latest(2, 1000),
            ..Default::default()
        });
    });
    assert_eq!(validate(&base), Ok(()));

    let (next, changes) = apply_delta(
        &base,
        &json!({
            "identity": {"group": null},
            "source": {"first_ms": null, "jitter_ms": null},
            "limits": {"expires_at_us": null, "budget": {"burst": null, "burst_ttl_ms": null}},
            "inference": {"model": null},
            "context": {"rewind_after": null},
            "validity": {"max_age_ms": null},
            "capture": {
                "budget": {"max_images": null},
                "feeds": [{"roi": null}]
            }
        }),
    )
    .expect("optional fields clear");
    assert_eq!(next.identity.group, None);
    assert_eq!(next.source.first_ms, None);
    assert_eq!(next.source.jitter_ms, None);
    assert_eq!(next.limits.expires_at_us, None);
    assert_eq!(next.limits.budget.burst, None);
    assert_eq!(next.limits.budget.burst_ttl_ms, None);
    assert_eq!(next.inference.model, None);
    assert_eq!(next.context.rewind_after, None);
    assert_eq!(next.validity.max_age_ms, None);
    assert_eq!(next.capture.budget.max_images, None);
    assert_eq!(next.capture.feeds[0].roi, None);
    assert_eq!(validate(&next), Ok(()));

    // A cleared leaf reports its old value and `null`; a cleared object
    // reports each of its leaves.
    let first = change(&changes, "source.first_ms");
    assert_eq!(first.before, Some(json!(500)));
    assert_eq!(first.after, Value::Null);
    assert!(first.changed());
    let roi = change(&changes, "capture.feeds[0].roi.w");
    assert_eq!(roi.before, Some(json!(10)));
    assert_eq!(roi.after, Value::Null);
    assert_eq!(change(&changes, "identity.group").before, Some(json!("g1")));

    // Clearing the only window mode leaves an invalid feed: the whole delta
    // is refused and the base is unchanged.
    let before = base.to_value();
    let err = apply_delta(
        &base,
        &json!({"capture": {"feeds": [{"roi": null, "window": {"latest": null}}]}}),
    )
    .expect_err("a feed needs a window mode");
    match err {
        Reject::Invalid(violations) => {
            assert_eq!(violations[0].rule, "capture.feeds.window.mode");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(base.to_value(), before);

    // Clearing what is already clear changes nothing.
    assert_eq!(
        apply_delta(&next, &json!({"source": {"first_ms": null}})),
        Err(Reject::NoChange)
    );

    // Clearing an optional leaf under an absent optional object is refused
    // when the leaf itself is not optional.
    let err = apply_delta(&periodic(), &json!({"source": {"signal": {"name": null}}}))
        .expect_err("a signal name is not optional");
    assert_eq!(err, Reject::Null { path: "source.signal.name".into() });
}

#[test]
fn remove_deletes_array_elements() {
    let guard = |entry: &str| GuardSpec {
        kind: GuardKind::Builtin,
        entry: entry.into(),
        params: serde_json::from_value(json!({"target_visible": true})).expect("object"),
    };
    let base = with(periodic(), |c| {
        c.identity.labels = vec!["x".into(), "y".into(), "z".into()];
        c.input.blocks = vec![
            BlockSpec {
                text: "a".into(),
                ..Default::default()
            },
            BlockSpec {
                text: "b".into(),
                ..Default::default()
            },
            BlockSpec {
                kind: BlockKind::Timing,
                ..Default::default()
            },
        ];
        c.capture.feeds = vec![
            FeedSpec {
                id: 1,
                window: latest(2, 1000),
                ..Default::default()
            },
            FeedSpec {
                id: 2,
                window: latest(1, 500),
                ..Default::default()
            },
            FeedSpec {
                id: 3,
                window: latest(3, 200),
                ..Default::default()
            },
        ];
        c.validity.guards = vec![guard("*"), guard("click")];
    });
    assert_eq!(validate(&base), Ok(()));
    let before = base.to_value();

    // Indices count the array before any deletion and are applied downwards.
    let (next, changes) = apply_delta(&base, &json!({"input": {"blocks": {"$remove": [2, 0]}}}))
        .expect("removal applies");
    assert_eq!(next.input.blocks.len(), 1);
    assert_eq!(next.input.blocks[0].text, "b");
    assert_eq!(validate(&next), Ok(()));
    let gone: Vec<String> = changes
        .iter()
        .filter(|c| c.after.is_null() && c.before.is_some())
        .map(|c| c.path.to_string())
        .collect();
    assert!(gone.contains(&"input.blocks[0].text".to_string()), "{gone:?}");
    assert!(gone.contains(&"input.blocks[2].kind".to_string()), "{gone:?}");
    assert_eq!(
        change(&changes, "input.blocks[0].text").before,
        Some(json!("a"))
    );
    assert!(!gone.iter().any(|p| p.starts_with("input.blocks[1]")));

    // A list leaf loses the named elements.
    let (next, changes) = apply_delta(&base, &json!({"identity": {"labels": {"$remove": [1]}}}))
        .expect("removal applies");
    assert_eq!(next.identity.labels, vec!["x".to_string(), "z".to_string()]);
    assert_eq!(
        change(&changes, "identity.labels").before,
        Some(json!(["x", "y", "z"]))
    );
    assert_eq!(change(&changes, "identity.labels").after, json!(["x", "z"]));

    // An empty list removes nothing: nothing changed.
    assert_eq!(
        apply_delta(&base, &json!({"capture": {"feeds": {"$remove": []}}})),
        Err(Reject::NoChange)
    );

    // Positional edits of other arrays are merged first, then the removal runs.
    let (next, _) = apply_delta(
        &base,
        &json!({
            "input": {"blocks": {"$remove": [1]}},
            "capture": {"feeds": [{}, {"formats": ["flow"]}]},
            "validity": {"guards": [{"kind": "program", "entry": "*", "params": {"program": "P17.validate"}}]}
        }),
    )
    .expect("removal and positional edits coexist");
    assert_eq!(next.input.blocks.len(), 2);
    assert_eq!(next.input.blocks[1].kind, BlockKind::Timing);
    assert_eq!(next.capture.feeds[1].formats, vec!["flow".to_string()]);
    assert_eq!(next.validity.guards.len(), 2);
    assert_eq!(next.validity.guards[0].kind, GuardKind::Program);
    assert_eq!(validate(&next), Ok(()));

    // Broken removals reject the whole delta.
    for (patch, expected) in [
        (
            json!({"input": {"blocks": {"$remove": [5]}}}),
            Reject::UnknownIndex {
                path: "input.blocks".into(),
                index: 5,
            },
        ),
        (
            json!({"capture": {"feeds": {"$remove": [1, 1]}}}),
            Reject::DuplicateIndex {
                path: "capture.feeds".into(),
                index: 1,
            },
        ),
        (
            json!({"input": {"blocks": {"$remove": [0], "0": {"text": "x"}}}}),
            Reject::MixedRemove {
                path: "input.blocks".into(),
            },
        ),
        (
            json!({"identity": {"labels": {"$remove": [0], "a": 1}}}),
            Reject::MixedRemove {
                path: "identity.labels".into(),
            },
        ),
        (
            json!({"input": {"blocks": {"$remove": "0"}}}),
            Reject::TypeMismatch {
                path: "input.blocks".into(),
                expected: "$remove: uint[]".into(),
            },
        ),
        (
            json!({"input": {"blocks": {"$remove": [-1]}}}),
            Reject::TypeMismatch {
                path: "input.blocks".into(),
                expected: "$remove: uint[]".into(),
            },
        ),
        (
            json!({"input": {"blocks": {"$remove": [1.5]}}}),
            Reject::TypeMismatch {
                path: "input.blocks".into(),
                expected: "$remove: uint[]".into(),
            },
        ),
        (
            json!({"source": {"$remove": [0]}}),
            Reject::UnknownField {
                path: "source.$remove".into(),
            },
        ),
        (
            json!({"input": {"blocks": [{"$remove": [0]}]}}),
            Reject::UnknownField {
                path: "input.blocks[0].$remove".into(),
            },
        ),
        (
            json!({"$remove": [0]}),
            Reject::UnknownField {
                path: "$remove".into(),
            },
        ),
    ] {
        let err = apply_delta(&base, &patch).expect_err("broken removal");
        assert_eq!(err, expected, "{patch}");
        assert_eq!(base.to_value(), before);
    }

    // A removal next to an invalid leaf is refused as a whole.
    let err = apply_delta(
        &base,
        &json!({
            "input": {"blocks": {"$remove": [0]}},
            "source": {"jitter_ms": 500}
        }),
    )
    .expect_err("the delta is refused as a whole");
    assert!(matches!(err, Reject::Invalid(_)));
    assert_eq!(base.to_value(), before);

    // A free-form object may carry a key called `$remove`; it is data.
    let (next, _) = apply_delta(
        &base,
        &json!({"input": {"blocks": [{"kind": "text", "params": {"$remove": [0]}}]}}),
    )
    .expect("block params are free-form");
    assert_eq!(next.input.blocks[0].params["$remove"], json!([0]));
    assert_eq!(validate(&next), Ok(()));
}

#[test]
fn type_mismatches_are_rejected() {
    let base = with(periodic(), |c| {
        c.input.blocks.push(BlockSpec::default());
        c.capture.feeds.push(feed_with(latest(2, 1000)));
        c.validity.guards.push(GuardSpec::default());
    });
    for (patch, at, expected) in [
        (json!({"source": {"period_ms": 100.5}}), "source.period_ms", "uint"),
        (json!({"source": {"period_ms": -1}}), "source.period_ms", "uint"),
        (json!({"source": {"period_ms": true}}), "source.period_ms", "uint"),
        (json!({"source": {"period_ms": [100]}}), "source.period_ms", "uint"),
        (json!({"lifecycle": {"enabled": "yes"}}), "lifecycle.enabled", "bool"),
        (json!({"identity": {"labels": "a"}}), "identity.labels", "name[]"),
        (json!({"identity": {"labels": [1]}}), "identity.labels", "name[]"),
        (json!({"output": {"max_actions": "many"}}), "output.max_actions", "uint"),
        (json!({"input": {"blocks": [{"preroll_ms": 1.5}]}}), "input.blocks[0].preroll_ms", "uint"),
        (json!({"input": {"blocks": [{"params": [1]}]}}), "input.blocks[0].params", "object"),
        (json!({"input": {"blocks": [{"params": {"a": 1}, "text": 5}]}}), "input.blocks[0].text", "string"),
        (json!({"capture": {"feeds": [{"window": {"fps": "fast"}}]}}), "capture.feeds[0].window.fps", "float"),
        (
            json!({"capture": {"feeds": [{"window": {"range_ms": [1]}}]}}),
            "capture.feeds[0].window.range_ms",
            "int[2]",
        ),
        (
            json!({"capture": {"feeds": [{"window": {"range_ms": [1, 2.5]}}]}}),
            "capture.feeds[0].window.range_ms",
            "int[2]",
        ),
        (
            json!({"capture": {"feeds": [{"formats": "raw"}]}}),
            "capture.feeds[0].formats",
            "name[]",
        ),
        (json!({"context": {"edit": [{"Keep": "two"}]}}), "context.edit", "edit[]"),
        (json!({"context": {"edit": [{"Summarize": 2}]}}), "context.edit", "edit[]"),
        (json!({"validity": {"guards": [{"params": "none"}]}}), "validity.guards[0].params", "object"),
    ] {
        let err = apply_delta(&base, &patch).expect_err("type mismatch");
        assert_eq!(
            err,
            Reject::TypeMismatch {
                path: at.into(),
                expected: expected.into()
            },
            "{patch}"
        );
    }
    for (patch, at) in [
        (json!({"source": 5}), "source"),
        (json!({"source": {"signal": []}}), "source.signal"),
        (json!({"input": {"blocks": "none"}}), "input.blocks"),
        (json!({"input": {"blocks": ["text"]}}), "input.blocks[0]"),
    ] {
        let err = apply_delta(&base, &patch).expect_err("a node needs an object");
        assert_eq!(err, Reject::NotAnObject { path: at.into() }, "{patch}");
    }
    assert!(matches!(
        apply_delta(&base, &json!([1, 2])),
        Err(Reject::NotAnObject { .. })
    ));
    assert!(matches!(
        apply_delta(&base, &json!("set")),
        Err(Reject::NotAnObject { .. })
    ));
}

#[test]
fn cross_field_rules_reject_the_whole_delta() {
    let base = periodic();
    let before = base.to_value();
    for (patch, rule, at) in [
        (
            json!({"source": {"jitter_ms": 500}}),
            "source.jitter.below_period",
            "source.jitter_ms",
        ),
        (
            json!({"source": {"at_ms": 5}}),
            "source.at_ms.only_once",
            "source.at_ms",
        ),
        (
            json!({"limits": {"max_fires": 0}}),
            "limits.max_fires.positive",
            "limits.max_fires",
        ),
        (
            json!({"input": {"blocks": [{"kind": "image"}]}}),
            "input.blocks.source.required",
            "input.blocks[0].source",
        ),
        (
            json!({"validity": {"guards": [{"kind": "program", "params": {"program": "P17"}}]}}),
            "validity.guards.params",
            "validity.guards[0].params",
        ),
        (
            json!({"context": {"anchor": "nowhere"}}),
            "context.anchor.format",
            "context.anchor",
        ),
        (
            json!({"output": {"lifecycle": ["jump"]}}),
            "output.lifecycle.known",
            "output.lifecycle[0]",
        ),
        (
            json!({"capture": {"feeds": [{"id": 2}]}}),
            "capture.feeds.window.mode",
            "capture.feeds[0].window",
        ),
    ] {
        let err = apply_delta(&base, &patch).expect_err("cross-field rule");
        match err {
            Reject::Invalid(violations) => {
                assert!(
                    violations
                        .iter()
                        .any(|v| v.rule == rule && v.path == at),
                    "{patch}: expected {rule} at {at}, got {violations:?}"
                );
            }
            other => panic!("{patch}: unexpected {other:?}"),
        }
        assert_eq!(base.to_value(), before);
    }
}

#[test]
fn arrays_are_addressed_by_position() {
    let base = with(periodic(), |c| {
        c.input.blocks = vec![
            BlockSpec {
                text: "first".into(),
                ..Default::default()
            },
            BlockSpec {
                kind: BlockKind::Timing,
                ..Default::default()
            },
        ];
        c.capture.feeds = vec![
            feed_with(latest(2, 1000)),
            FeedSpec {
                id: 3,
                window: latest(1, 500),
                ..Default::default()
            },
        ];
    });
    let (next, changes) = apply_delta(
        &base,
        &json!({
            "input": {"blocks": [{"text": "edited"}, {}]},
            "capture": {"feeds": [{}, {"formats": ["flow", "grid"], "detail": "low"}]}
        }),
    )
    .expect("positional edit applies");
    assert_eq!(next.input.blocks.len(), 2, "an empty element changes nothing");
    assert_eq!(next.input.blocks[0].text, "edited");
    assert_eq!(next.input.blocks[1].kind, BlockKind::Timing);
    assert_eq!(next.capture.feeds[0].formats, vec!["raw".to_string()]);
    assert_eq!(next.capture.feeds[1].formats, vec!["flow".to_string(), "grid".to_string()]);
    assert_eq!(next.capture.feeds[1].detail.as_str(), "low");

    let mut paths: Vec<String> = changes.iter().map(|c| c.path.to_string()).collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            "capture.feeds[1].detail",
            "capture.feeds[1].formats",
            "input.blocks[0].text"
        ]
    );
    assert_eq!(change(&changes, "input.blocks[0].text").before, Some(json!("first")));
}

#[test]
fn an_index_past_the_end_appends() {
    let base = with(periodic(), |c| {
        c.input.blocks.push(BlockSpec {
            text: "first".into(),
            ..Default::default()
        });
    });
    let (next, changes) = apply_delta(
        &base,
        &json!({"input": {"blocks": [{}, {"text": "second"}]}}),
    )
    .expect("append applies");
    assert_eq!(next.input.blocks.len(), 2);
    assert_eq!(next.input.blocks[0].text, "first");
    assert_eq!(next.input.blocks[1].text, "second");
    assert_eq!(next.input.blocks[1].kind, BlockKind::Text);
    assert!(next.input.blocks[1].enabled);

    // Every leaf of the new element is reported, with no previous value.
    let mut appended: Vec<String> = changes
        .iter()
        .filter(|c| c.before.is_none())
        .map(|c| c.path.to_string())
        .collect();
    appended.sort();
    assert_eq!(
        appended,
        [
            "input.blocks[1].enabled",
            "input.blocks[1].kind",
            "input.blocks[1].max_age_ms",
            "input.blocks[1].params",
            "input.blocks[1].preroll_ms",
            "input.blocks[1].sample_at",
            "input.blocks[1].source",
            "input.blocks[1].text"
        ]
    );
    assert_eq!(change(&changes, "input.blocks[1].kind").after, json!("text"));
    assert_eq!(change(&changes, "input.blocks[1].params").after, json!({}));
    assert!(changes.iter().all(|c| c.changed()));

    // Appending to an empty list starts at index 0.
    let (first, changes) = apply_delta(
        &periodic(),
        &json!({"input": {"blocks": [{"kind": "timing"}]}}),
    )
    .expect("append applies");
    assert_eq!(first.input.blocks.len(), 1);
    assert_eq!(first.input.blocks[0].kind, BlockKind::Timing);
    assert_eq!(changes.len(), 8);

    // A default element that breaks a rule still rejects the delta.
    let err = apply_delta(&periodic(), &json!({"capture": {"feeds": [{}]}}))
        .expect_err("a feed without a window mode is invalid");
    assert!(matches!(err, Reject::Invalid(_)));
    let (fed, _) = apply_delta(
        &periodic(),
        &json!({"capture": {"feeds": [{"window": {"latest": {"count": 4}}}]}}),
    )
    .expect("a window mode makes the default feed valid");
    assert_eq!(fed.capture.feeds[0].formats, vec!["raw".to_string()]);
    assert_eq!(fed.capture.feeds[0].max_frames, 64);
}

#[test]
fn a_delta_that_changes_no_leaf_is_refused_as_no_change() {
    let base = periodic();
    let before = base.to_value();
    let err = apply_delta(
        &base,
        &json!({"source": {"period_ms": 100}, "inference": {"effort": "none"}}),
    )
    .expect_err("a delta that changes no leaf is refused");
    assert_eq!(err, Reject::NoChange);
    assert_eq!(base.to_value(), before);

    // An empty delta is the same.
    assert_eq!(apply_delta(&base, &json!({})), Err(Reject::NoChange));

    // One changed leaf among unchanged ones is a change.
    let (next, changes) = apply_delta(
        &base,
        &json!({"source": {"period_ms": 100}, "inference": {"effort": "low"}}),
    )
    .expect("one leaf differs");
    assert_eq!(next.inference.effort.as_str(), "low");
    assert_eq!(changes.len(), 2);
    assert!(!change(&changes, "source.period_ms").changed());
    assert!(change(&changes, "inference.effort").changed());
}

#[test]
fn json_round_trip_is_stable() {
    let config = with(periodic(), |c| {
        c.identity.id = "T17.2".into();
        c.identity.labels = vec!["game".into(), "front".into()];
        c.source.jitter_ms = Some(5);
        c.schedule.missed = Missed::CatchUp;
        c.schedule.max_catch_up = Some(2);
        c.limits.expires_at_us = Some(9_000_000);
        c.inference.model = Some("minimax-m4".into());
        c.inference.effort = hyperreactor_kernel::contract::config::Effort::Xhigh;
        c.context.anchor = "node:cp-42".into();
        c.context.rewind_after = Some(4);
        c.context.rewind_gate.turns = Some(12);
        c.context.edit = vec![EditOp::Keep(1), EditOp::Edit(2, "摘要".into())];
        c.input.blocks = vec![
            BlockSpec {
                text: "持续观察".into(),
                ..Default::default()
            },
            BlockSpec {
                kind: BlockKind::Video,
                source: Some("feed:2".into()),
                params: serde_json::from_value(json!({"align": true, "n": 3})).expect("object"),
                preroll_ms: 30,
                sample_at: SampleAt::History,
                max_age_ms: Some(800),
                ..Default::default()
            },
            BlockSpec {
                kind: BlockKind::Tools,
                ..Default::default()
            },
        ];
        c.input.tools.tail = vec!["hid".into(), "output".into()];
        c.capture.feeds = vec![FeedSpec {
            id: 2,
            roi: Some(Roi {
                x: -1920,
                y: 0,
                w: 1280,
                h: 720,
            }),
            window: FeedWindow {
                range_ms: Some([-500, 0]),
                fps: Some(10.0),
                ..Default::default()
            },
            formats: vec!["raw".into(), "flow".into(), "grid".into()],
            quality: 80,
            ..Default::default()
        }];
        c.capture.budget.max_images = Some(4);
        c.output.actions = vec!["click".into()];
        c.output.lifecycle = vec!["renew".into()];
        c.validity.max_age_ms = Some(450);
        c.validity.skip_after_newer_success = true;
        c.validity.guards = vec![
            GuardSpec {
                kind: GuardKind::Builtin,
                entry: "click".into(),
                params: serde_json::from_value(json!({"foreground_window": "unchanged"}))
                    .expect("object"),
            },
            GuardSpec {
                kind: GuardKind::Program,
                entry: "*".into(),
                params: serde_json::from_value(json!({"program": "P17.validate"}))
                    .expect("object"),
            },
        ];
        c.lifecycle.renew_mode = hyperreactor_kernel::contract::config::RenewMode::Auto;
    });
    assert_eq!(validate(&config), Ok(()));

    // The program side of the tree round-trips as well.
    let program_config = with(program(), |c| {
        c.target.program = Some(ProgramRef {
            id: 17,
            version: Some(3),
            function: "reset".into(),
        });
        c.target.exclusive_instance = true;
        c.target.policy = Policy::Exclusive;
        c.output.macros = vec!["CaptureTarget".into()];
    });
    assert_eq!(validate(&program_config), Ok(()));
    let program_text = serde_json::to_string(&program_config).expect("serializes");
    let program_back: TriggerConfig = serde_json::from_str(&program_text).expect("parses");
    assert_eq!(program_back, program_config);
    assert_eq!(
        serde_json::to_string(&program_back).expect("serializes"),
        program_text
    );
    // Raw identifiers keep their tree names.
    let value = config.to_value();
    assert_eq!(value["target"]["macro"], Value::Null);
    assert_eq!(value["capture"]["feeds"][0]["window"]["range_ms"], json!([-500, 0]));
    let condition_config = with(periodic(), |c| {
        c.source.kind = SourceKind::Condition;
        c.source.period_ms = None;
        c.source.condition = Some(ConditionSpec {
            r#ref: "P17.target_visible".into(),
            ..Default::default()
        });
        c.limits.budget.rpm_class = RpmClass::Shared;
    });
    assert_eq!(validate(&condition_config), Ok(()));
    assert_eq!(
        condition_config.to_value()["source"]["condition"]["ref"],
        json!("P17.target_visible")
    );
    let condition_text = serde_json::to_string(&condition_config).expect("serializes");
    assert_eq!(
        serde_json::from_str::<TriggerConfig>(&condition_text).expect("parses"),
        condition_config
    );

    let text = serde_json::to_string(&config).expect("serializes");
    let back: TriggerConfig = serde_json::from_str(&text).expect("parses");
    assert_eq!(back, config);
    assert_eq!(serde_json::to_string(&back).expect("serializes"), text);
    assert_eq!(TriggerConfig::from_value(&value).expect("parses"), config);
    assert_eq!(back.to_value(), value);

    // A delta on the round-tripped tree reaches the same result.
    let (edited, _) = apply_delta(&back, &json!({"source": {"period_ms": 50}}))
        .expect("edit applies");
    assert_eq!(edited.source.period_ms, Some(50));

    // Missing fields take their defaults, unknown fields are refused.
    let sparse: TriggerConfig = serde_json::from_value(json!({
        "source": {"kind": "periodic", "period_ms": 100},
        "limits": {"max_fires": 30, "budget": {"rpm_class": "reserved"}}
    }))
    .expect("sparse configuration parses");
    assert_eq!(sparse, periodic());
    assert!(serde_json::from_value::<TriggerConfig>(json!({"nope": 1})).is_err());
    assert!(serde_json::from_value::<TriggerConfig>(json!({"source": {"nope": 1}})).is_err());
}

#[test]
fn validation_reports_every_violation() {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Condition;
    config.source.condition = Some(ConditionSpec::default());
    config.source.at_ms = Some(1);
    config.source.period_ms = Some(0);
    config.target.kind = TargetKind::Macro;
    config.target.policy = Policy::Parallel;
    config.inference.effort = hyperreactor_kernel::contract::config::Effort::Max;
    config.context.anchor = "later".into();
    config.output.max_actions = 0;
    config.validity.max_age_ms = Some(0);
    let violations: Vec<Violation> = validate(&config).expect_err("many rules are broken");
    let ids: Vec<&str> = violations.iter().map(|v| v.rule).collect();
    for rule in [
        "source.condition.ref.format",
        "source.at_ms.only_once",
        "source.periodic_only",
        "limits.unbounded",
        "target.macro.required",
        "target.policy.program_only",
        "inference.llm_only",
        "context.anchor.format",
        "output.max_actions.positive",
        "validity.max_age_ms.positive",
    ] {
        assert!(ids.contains(&rule), "missing {rule} in {ids:?}");
    }
    // Every violation names a canonical path and a message.
    for v in &violations {
        assert!(!v.path.is_empty());
        assert!(!v.message.is_empty());
    }
}

#[test]
fn source_rules() {
    expect_rule(
        &with(periodic(), |c| c.source.period_ms = None),
        "source.periodic.needs_period",
        "source.period_ms",
    );
    expect_rule(
        &with(periodic(), |c| c.source.period_ms = Some(0)),
        "source.periodic.period_positive",
        "source.period_ms",
    );
    expect_rule(
        &with(periodic(), |c| c.source.at_ms = Some(5)),
        "source.at_ms.only_once",
        "source.at_ms",
    );
    expect_rule(
        &with(once(), |c| c.source.first_ms = Some(5)),
        "source.periodic_only",
        "source.first_ms",
    );
    expect_rule(
        &with(periodic(), |c| c.source.jitter_ms = Some(100)),
        "source.jitter.below_period",
        "source.jitter_ms",
    );
    expect_rule(
        &with(periodic(), |c| c.source.condition = Some(ConditionSpec::default())),
        "source.object.kind",
        "source.condition",
    );
    expect_rule(
        &with(periodic(), |c| c.source.signal = Some(SignalSpec::default())),
        "source.object.kind",
        "source.signal",
    );
    expect_rule(
        &with(periodic(), |c| c.source.external = Some(ExternalSpec::default())),
        "source.object.kind",
        "source.external",
    );
    expect_rule(
        &with(periodic(), |c| c.source.kind = SourceKind::Condition),
        "source.condition.required",
        "source.condition",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.source.kind = SourceKind::Condition;
            c.source.condition = Some(ConditionSpec::default());
        }),
        "source.condition.ref.format",
        "source.condition.ref",
    );
    expect_rule(
        &with(periodic(), |c| c.source.kind = SourceKind::Signal),
        "source.signal.required",
        "source.signal",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.source.kind = SourceKind::Signal;
            c.source.signal = Some(SignalSpec {
                name: "two words".into(),
            });
        }),
        "source.signal.name.format",
        "source.signal.name",
    );
    expect_rule(
        &with(periodic(), |c| c.source.kind = SourceKind::External),
        "source.external.required",
        "source.external",
    );
    expect_rule(
        &with(once(), |c| c.source.at_ms = None),
        "source.once.needs_at",
        "source.at_ms",
    );
    let valid = with(once(), |c| {
        c.source.condition = Some(ConditionSpec {
            r#ref: "P17.target_visible".into(),
            edge: hyperreactor_kernel::contract::config::Edge::Both,
            cooldown_ms: 250,
        });
        c.source.kind = SourceKind::Condition;
        c.source.at_ms = None;
        c.limits.max_fires = Some(30);
    });
    assert_eq!(validate(&valid), Ok(()));
}

#[test]
fn schedule_and_limits_rules() {
    expect_rule(
        &with(periodic(), |c| c.schedule.max_inflight = Some(0)),
        "schedule.max_inflight.positive",
        "schedule.max_inflight",
    );
    expect_rule(
        &with(periodic(), |c| c.schedule.missed = Missed::CatchUp),
        "schedule.max_catch_up.required",
        "schedule.max_catch_up",
    );
    expect_rule(
        &with(periodic(), |c| c.schedule.max_catch_up = Some(3)),
        "schedule.max_catch_up.only_catch_up",
        "schedule.max_catch_up",
    );
    expect_rule(
        &with(periodic(), |c| c.schedule.max_catch_up = Some(0)),
        "schedule.max_catch_up.positive",
        "schedule.max_catch_up",
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.schedule.missed = Missed::CatchUp;
            c.schedule.max_catch_up = Some(3);
        })),
        Ok(())
    );

    expect_rule(
        &with(periodic(), |c| c.limits.max_fires = None),
        "limits.unbounded",
        "limits",
    );
    expect_rule(
        &with(periodic(), |c| c.limits.max_fires = Some(0)),
        "limits.max_fires.positive",
        "limits.max_fires",
    );
    expect_rule(
        &with(periodic(), |c| c.limits.expires_at_us = Some(0)),
        "limits.expires_at_us.positive",
        "limits.expires_at_us",
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.limits.max_fires = None;
            c.limits.expires_at_us = Some(60_000_000);
        })),
        Ok(())
    );
    expect_rule(
        &with(once(), |c| c.limits.max_fires = Some(5)),
        "limits.max_fires.once",
        "limits.max_fires",
    );
    expect_rule(
        &with(periodic(), |c| c.limits.budget.rpm_class = RpmClass::Shared),
        "limits.budget.rpm_class.mismatch",
        "limits.budget.rpm_class",
    );
    expect_rule(
        &with(periodic(), |c| c.limits.budget.rpm_class = RpmClass::Voice),
        "limits.budget.rpm_class.mismatch",
        "limits.budget.rpm_class",
    );
    // U050: only a periodic model Trigger reserves; a program or macro target
    // and every other source share the remainder.
    expect_rule(
        &with(program(), |c| c.limits.budget.rpm_class = RpmClass::Reserved),
        "limits.budget.rpm_class.mismatch",
        "limits.budget.rpm_class",
    );
    let condition = with(periodic(), |c| {
        c.source.kind = SourceKind::Condition;
        c.source.period_ms = None;
        c.source.condition = Some(ConditionSpec {
            r#ref: "sql:orders".into(),
            ..Default::default()
        });
    });
    assert_eq!(
        validate(&with(condition.clone(), |c| c.limits.budget.rpm_class = RpmClass::Shared)),
        Ok(())
    );
    expect_rule(
        &with(condition, |c| c.limits.budget.rpm_class = RpmClass::Reserved),
        "limits.budget.rpm_class.mismatch",
        "limits.budget.rpm_class",
    );
    for kind in [SourceKind::Once, SourceKind::Signal] {
        let other = with(periodic(), |c| {
            c.source.kind = kind;
            c.source.period_ms = None;
            match kind {
                SourceKind::Once => {
                    c.source.at_ms = Some(10);
                    c.limits.max_fires = Some(1);
                }
                SourceKind::Signal => {
                    c.source.signal = Some(SignalSpec {
                        name: "S7".into(),
                    })
                }
                _ => {}
            }
        });
        assert_eq!(
            validate(&with(other.clone(), |c| c.limits.budget.rpm_class = RpmClass::Shared)),
            Ok(()),
            "{kind}"
        );
        expect_rule(
            &with(other, |c| c.limits.budget.rpm_class = RpmClass::Reserved),
            "limits.budget.rpm_class.mismatch",
            "limits.budget.rpm_class",
        );
    }
    let macro_target = with(periodic(), |c| {
        c.target.kind = TargetKind::Macro;
        c.target.r#macro = Some(MacroRef {
            id: 7,
            version: None,
        });
    });
    assert_eq!(
        validate(&with(macro_target.clone(), |c| c.limits.budget.rpm_class = RpmClass::Shared)),
        Ok(())
    );
    expect_rule(
        &with(macro_target, |c| c.limits.budget.rpm_class = RpmClass::Reserved),
        "limits.budget.rpm_class.mismatch",
        "limits.budget.rpm_class",
    );
    expect_rule(
        &with(periodic(), |c| c.limits.budget.burst = Some(0)),
        "limits.budget.burst.positive",
        "limits.budget.burst",
    );
    expect_rule(
        &with(program(), |c| c.limits.budget.burst = Some(10)),
        "limits.budget.burst.llm_only",
        "limits.budget.burst",
    );
    expect_rule(
        &with(voice(), |c| c.limits.budget.burst = Some(10)),
        "limits.budget.burst.not_voice",
        "limits.budget.burst",
    );
    // An external model Trigger is either the voice lane or it shares.
    assert_eq!(
        validate(&with(voice(), |c| c.limits.budget.rpm_class = RpmClass::Shared)),
        Ok(())
    );
    expect_rule(
        &with(voice(), |c| c.limits.budget.rpm_class = RpmClass::Reserved),
        "limits.budget.rpm_class.mismatch",
        "limits.budget.rpm_class",
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.limits.budget.burst = Some(200);
            c.limits.budget.burst_ttl_ms = Some(60_000);
        })),
        Ok(())
    );
    expect_rule(
        &with(periodic(), |c| c.limits.budget.burst_ttl_ms = Some(60_000)),
        "limits.budget.burst_ttl_ms.needs_burst",
        "limits.budget.burst_ttl_ms",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.limits.budget.burst = Some(200);
            c.limits.budget.burst_ttl_ms = Some(0);
        }),
        "limits.budget.burst_ttl_ms.positive",
        "limits.budget.burst_ttl_ms",
    );
    expect_rule(
        &with(voice(), |c| {
            c.limits.budget.burst = Some(10);
            c.limits.budget.burst_ttl_ms = Some(5);
        }),
        "limits.budget.burst.not_voice",
        "limits.budget.burst",
    );
    assert_eq!(
        validate(&with(periodic(), |c| c.limits.budget.burst = Some(200))),
        Ok(())
    );
}

#[test]
fn target_and_inference_rules() {
    expect_rule(
        &with(program(), |c| c.target.program = None),
        "target.program.required",
        "target.program",
    );
    expect_rule(
        &with(program(), |c| c.target.program.as_mut().expect("program").id = 0),
        "target.program.id.positive",
        "target.program.id",
    );
    expect_rule(
        &with(program(), |c| c.target.program.as_mut().expect("program").function = "a.b".into()),
        "target.program.function.format",
        "target.program.function",
    );
    expect_rule(
        &with(program(), |c| c.target.program.as_mut().expect("program").version = Some(0)),
        "target.program.version.positive",
        "target.program.version",
    );
    expect_rule(
        &with(program(), |c| {
            c.target.program.as_mut().expect("program").id = KERNEL_PROGRAM_ID;
            c.target.exclusive_instance = true;
        }),
        "target.exclusive_instance.kernel",
        "target.exclusive_instance",
    );
    expect_rule(
        &with(periodic(), |c| c.target.r#macro = Some(MacroRef::default())),
        "target.macro.only_macro",
        "target.macro",
    );
    expect_rule(
        &with(periodic(), |c| c.target.kind = TargetKind::Macro),
        "target.macro.required",
        "target.macro",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.target.kind = TargetKind::Macro;
            c.target.r#macro = Some(MacroRef {
                id: 0,
                version: None,
            });
        }),
        "target.macro.id.positive",
        "target.macro.id",
    );
    expect_rule(
        &with(periodic(), |c| c.target.program = Some(ProgramRef::default())),
        "target.program.only_program",
        "target.program",
    );
    expect_rule(
        &with(periodic(), |c| c.target.exclusive_instance = true),
        "target.exclusive_instance.program_only",
        "target.exclusive_instance",
    );
    expect_rule(
        &with(periodic(), |c| c.target.policy = Policy::Latest),
        "target.policy.program_only",
        "target.policy",
    );
    assert_eq!(
        validate(&with(program(), |c| {
            c.target.policy = Policy::Exclusive;
            c.target.exclusive_instance = true;
        })),
        Ok(())
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.target.kind = TargetKind::Macro;
            c.target.r#macro = Some(MacroRef {
                id: 7,
                version: Some(2),
            });
            c.limits.budget.rpm_class = RpmClass::Shared;
        })),
        Ok(())
    );

    expect_rule(
        &with(program(), |c| c.inference.effort = hyperreactor_kernel::contract::config::Effort::Low),
        "inference.llm_only",
        "inference.effort",
    );
    expect_rule(
        &with(program(), |c| c.inference.model = Some("m".into())),
        "inference.llm_only",
        "inference.model",
    );
    expect_rule(
        &with(program(), |c| c.inference.tool_search = ToolSearch::On),
        "inference.llm_only",
        "inference.tool_search",
    );
    expect_rule(
        &with(periodic(), |c| c.inference.model = Some("".into())),
        "inference.name.format",
        "inference.model",
    );
    expect_rule(
        &with(periodic(), |c| c.inference.provider = Some("a b".into())),
        "inference.name.format",
        "inference.provider",
    );
    expect_rule(
        &with(periodic(), |c| c.inference.max_output = Some(0)),
        "inference.max_output.positive",
        "inference.max_output",
    );
    expect_rule(
        &with(periodic(), |c| c.inference.target_ttfa_ms = Some(0)),
        "inference.target_ttfa_ms.positive",
        "inference.target_ttfa_ms",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.inference.tool_search = ToolSearch::On;
            c.inference.protocol = Protocol::Compact;
        }),
        "inference.tool_search.functions",
        "inference.tool_search",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.inference.tool_search = ToolSearch::On;
            c.inference.protocol = Protocol::Functions;
            c.input.tools.core = false;
        }),
        "inference.tool_search.core",
        "inference.tool_search",
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.inference.tool_search = ToolSearch::On;
            c.inference.protocol = Protocol::Functions;
        })),
        Ok(())
    );
}

#[test]
fn context_input_and_output_rules() {
    for bad in ["", "nowhere", "T0", "T1.0", "T1.x", "C", "C1a", "node:", "node:a b", "t1"] {
        expect_rule(
            &with(periodic(), |c| c.context.anchor = bad.into()),
            "context.anchor.format",
            "context.anchor",
        );
    }
    for good in ["base", "self", "T1", "T12.3", "C7", "C12", "node:cp-42", "node:42"] {
        assert_eq!(
            validate(&with(periodic(), |c| c.context.anchor = good.into())),
            Ok(()),
            "{good}"
        );
    }
    for bad in [0, 101] {
        expect_rule(
            &with(periodic(), |c| c.context.rewind_after = Some(bad)),
            "context.rewind_after.range",
            "context.rewind_after",
        );
    }
    expect_rule(
        &with(periodic(), |c| {
            c.context.rewind_gate.tokens = Some(1000);
            c.context.rewind_gate.bytes = Some(2000);
        }),
        "context.rewind_gate.single",
        "context.rewind_gate",
    );
    expect_rule(
        &with(periodic(), |c| c.context.rewind_gate.turns = Some(0)),
        "context.rewind_gate.positive",
        "context.rewind_gate.turns",
    );
    expect_rule(
        &with(periodic(), |c| c.context.edit = vec![EditOp::Delete(0)]),
        "context.edit.count",
        "context.edit[0]",
    );
    expect_rule(
        &with(periodic(), |c| c.context.edit = vec![EditOp::Keep(1); 65]),
        "array.too_long",
        "context.edit",
    );

    let block = |kind: BlockKind, edit: &dyn Fn(&mut BlockSpec)| {
        with(periodic(), |c| {
            let mut b = BlockSpec {
                kind,
                ..Default::default()
            };
            edit(&mut b);
            c.input.blocks.push(b);
        })
    };
    expect_rule(
        &block(BlockKind::Image, &|_| {}),
        "input.blocks.source.required",
        "input.blocks[0].source",
    );
    expect_rule(
        &block(BlockKind::Sql, &|_| {}),
        "input.blocks.source.required",
        "input.blocks[0].source",
    );
    expect_rule(
        &block(BlockKind::Text, &|b| b.source = Some("scene".into())),
        "input.blocks.source.not_allowed",
        "input.blocks[0].source",
    );
    expect_rule(
        &block(BlockKind::Video, &|b| {
            b.source = Some("feed:2".into());
            b.text = "caption".into();
        }),
        "input.blocks.text.text_only",
        "input.blocks[0].text",
    );
    expect_rule(
        &block(BlockKind::Text, &|b| b.preroll_ms = 5),
        "input.blocks.preroll_ms.needs_source",
        "input.blocks[0].preroll_ms",
    );
    expect_rule(
        &block(BlockKind::Timing, &|b| b.sample_at = SampleAt::Event),
        "input.blocks.sample_at.needs_source",
        "input.blocks[0].sample_at",
    );
    expect_rule(
        &block(BlockKind::Tools, &|b| b.max_age_ms = Some(5)),
        "input.blocks.max_age_ms.needs_source",
        "input.blocks[0].max_age_ms",
    );
    expect_rule(
        &block(BlockKind::Program, &|b| {
            b.source = Some("program:17.filter".into());
            b.preroll_ms = 20_000;
        }),
        "input.blocks.preroll_ms.range",
        "input.blocks[0].preroll_ms",
    );
    assert_eq!(
        validate(&block(BlockKind::Program, &|b| {
            b.source = Some("program:17.filter".into());
            b.preroll_ms = 30;
            b.sample_at = SampleAt::Event;
            b.max_age_ms = Some(500);
        })),
        Ok(())
    );
    expect_rule(
        &with(periodic(), |c| c.input.tools.tail = vec!["hid".into(), "hid".into()]),
        "input.tools.tail.format",
        "input.tools.tail[1]",
    );

    expect_rule(
        &with(periodic(), |c| c.output.lifecycle = vec!["jump".into()]),
        "output.lifecycle.known",
        "output.lifecycle[0]",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.output.lifecycle = vec!["renew".into(), "renew".into()]
        }),
        "output.lifecycle.unique",
        "output.lifecycle[1]",
    );
    expect_rule(
        &with(periodic(), |c| c.output.actions = vec!["click".into(), "click".into()]),
        "output.actions.format",
        "output.actions[1]",
    );
    expect_rule(
        &with(periodic(), |c| c.output.max_actions = 0),
        "output.max_actions.positive",
        "output.max_actions",
    );
}

#[test]
fn capture_and_validity_rules() {
    let with_feed = |feed: FeedSpec| {
        with(periodic(), |c| c.capture.feeds.push(feed))
    };
    let at = |p: &str| p.to_string();

    expect_rule(
        &with_feed(feed_with(FeedWindow::default())),
        "capture.feeds.window.mode",
        &at("capture.feeds[0].window"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            latest: Some(LatestWindow::default()),
            at_ms: Some(-100),
            ..Default::default()
        })),
        "capture.feeds.window.mode",
        &at("capture.feeds[0].window"),
    );
    expect_rule(
        &with_feed(feed_with(latest(9, 1000))),
        "capture.feeds.window.latest.count",
        &at("capture.feeds[0].window.latest.count"),
    );
    expect_rule(
        &with_feed(feed_with(latest(2, 0))),
        "capture.feeds.window.latest.max_age_ms.positive",
        &at("capture.feeds[0].window.latest.max_age_ms"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            range_ms: Some([5, 5]),
            fps: Some(10.0),
            ..Default::default()
        })),
        "capture.feeds.window.range_ms.order",
        &at("capture.feeds[0].window.range_ms"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            range_ms: Some([-500, 0]),
            ..Default::default()
        })),
        "capture.feeds.window.fps.mode",
        &at("capture.feeds[0].window.fps"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            preroll_ms: Some(1000),
            ..Default::default()
        })),
        "capture.feeds.window.fps.mode",
        &at("capture.feeds[0].window.fps"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            latest: Some(LatestWindow::default()),
            fps: Some(10.0),
            ..Default::default()
        })),
        "capture.feeds.window.fps.mode",
        &at("capture.feeds[0].window.fps"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            range_ms: Some([-500, 0]),
            fps: Some(0.0),
            ..Default::default()
        })),
        "capture.feeds.window.fps.range",
        &at("capture.feeds[0].window.fps"),
    );
    expect_rule(
        &with_feed(feed_with(FeedWindow {
            preroll_ms: Some(0),
            fps: Some(30.0),
            ..Default::default()
        })),
        "capture.feeds.window.preroll_ms.positive",
        &at("capture.feeds[0].window.preroll_ms"),
    );
    assert_eq!(
        validate(&with_feed(feed_with(FeedWindow {
            preroll_ms: Some(1000),
            fps: Some(30.0),
            ..Default::default()
        }))),
        Ok(())
    );
    assert_eq!(
        validate(&with_feed(feed_with(FeedWindow {
            at_ms: Some(-200),
            ..Default::default()
        }))),
        Ok(())
    );

    expect_rule(
        &with_feed(FeedSpec {
            formats: Vec::new(),
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.formats.non_empty",
        &at("capture.feeds[0].formats"),
    );
    expect_rule(
        &with_feed(FeedSpec {
            formats: vec!["raw".into(), "jpeg".into()],
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.formats.unknown",
        &at("capture.feeds[0].formats[1]"),
    );
    expect_rule(
        &with_feed(FeedSpec {
            formats: vec!["raw".into(), "raw".into()],
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.formats.unique",
        &at("capture.feeds[0].formats[1]"),
    );
    expect_rule(
        &with_feed(FeedSpec {
            quality: 10,
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.quality.range",
        &at("capture.feeds[0].quality"),
    );
    expect_rule(
        &with_feed(FeedSpec {
            roi: Some(Roi {
                x: 0,
                y: 0,
                w: 0,
                h: 10,
            }),
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.roi.size",
        &at("capture.feeds[0].roi"),
    );
    expect_rule(
        &with_feed(FeedSpec {
            roi: Some(Roi {
                x: i32::MAX,
                y: 0,
                w: 2,
                h: 10,
            }),
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.roi.overflow",
        &at("capture.feeds[0].roi.x"),
    );
    expect_rule(
        &with_feed(FeedSpec {
            max_frames: 0,
            ..feed_with(latest(2, 1000))
        }),
        "capture.feeds.max_frames.positive",
        &at("capture.feeds[0].max_frames"),
    );
    expect_rule(
        &with(periodic(), |c| {
            c.capture.feeds = vec![
                feed_with(latest(2, 1000)),
                FeedSpec {
                    id: 2,
                    ..feed_with(latest(1, 1000))
                },
            ];
        }),
        "capture.feeds.id.unique",
        &at("capture.feeds[1].id"),
    );
    expect_rule(
        &with(periodic(), |c| c.capture.budget.max_images = Some(0)),
        "capture.budget.max_images.positive",
        "capture.budget.max_images",
    );
    expect_rule(
        &with(periodic(), |c| c.capture.budget.max_bytes = Some(0)),
        "capture.budget.max_bytes.positive",
        "capture.budget.max_bytes",
    );
    expect_rule(
        &with(periodic(), |c| c.capture.budget.max_tokens = Some(0)),
        "capture.budget.max_tokens.positive",
        "capture.budget.max_tokens",
    );

    let guard = |kind: GuardKind, params: Value| {
        with(periodic(), |c| {
            c.validity.guards.push(GuardSpec {
                kind,
                entry: "*".into(),
                params: serde_json::from_value(params).expect("object"),
            });
        })
    };
    // The default guard binds every entry.
    assert_eq!(GuardSpec::default().entry, "*");
    expect_rule(
        &with(periodic(), |c| c.validity.max_age_ms = Some(0)),
        "validity.max_age_ms.positive",
        "validity.max_age_ms",
    );
    expect_rule(
        &guard(GuardKind::Builtin, json!({})),
        "validity.guards.params",
        &at("validity.guards[0].params"),
    );
    expect_rule(
        &guard(GuardKind::Builtin, json!({"foreground_window": "changed"})),
        "validity.guards.params",
        &at("validity.guards[0].params"),
    );
    expect_rule(
        &guard(GuardKind::Builtin, json!({"program": "P17.validate"})),
        "validity.guards.params",
        &at("validity.guards[0].params"),
    );
    expect_rule(
        &guard(GuardKind::Program, json!({"program": "P17"})),
        "validity.guards.params",
        &at("validity.guards[0].params"),
    );
    expect_rule(
        &guard(GuardKind::Program, json!({"program": "P17.validate", "extra": 1})),
        "validity.guards.params",
        &at("validity.guards[0].params"),
    );
    assert_eq!(
        validate(&guard(
            GuardKind::Builtin,
            json!({"foreground_window": "unchanged", "target_visible": true})
        )),
        Ok(())
    );
    assert_eq!(
        validate(&guard(GuardKind::Program, json!({"program": "Kernel.click"}))),
        Ok(())
    );
    let twice = with(periodic(), |c| {
        for _ in 0..2 {
            c.validity.guards.push(GuardSpec {
                kind: GuardKind::Builtin,
                entry: "*".into(),
                params: serde_json::from_value(json!({"target_visible": true}))
                    .expect("object"),
            });
        }
    });
    expect_rule(&twice, "validity.guards.unique", &at("validity.guards[1]"));

    // The entry names a Kernel Program action, or `*` for all of them.
    for good in ["*", "click", "hold_key", "virtual_click", "capture"] {
        assert_eq!(
            validate(&with(periodic(), |c| {
                c.validity.guards.push(GuardSpec {
                    kind: GuardKind::Builtin,
                    entry: good.into(),
                    params: serde_json::from_value(json!({"target_visible": true}))
                        .expect("object"),
                });
            })),
            Ok(()),
            "{good}"
        );
    }
    for bad in ["", "nope", "Click", "click ", "*.*"] {
        expect_rule(
            &with(periodic(), |c| {
                c.validity.guards.push(GuardSpec {
                    kind: GuardKind::Program,
                    entry: bad.into(),
                    params: serde_json::from_value(json!({"program": "P17.validate"}))
                        .expect("object"),
                });
            }),
            "validity.guards.entry",
            &at("validity.guards[0].entry"),
        );
    }
    // Two guards on different entries are not duplicates.
    assert_eq!(
        validate(&with(periodic(), |c| {
            for entry in ["click", "move"] {
                c.validity.guards.push(GuardSpec {
                    kind: GuardKind::Builtin,
                    entry: entry.into(),
                    params: serde_json::from_value(json!({"target_visible": true}))
                        .expect("object"),
                });
            }
        })),
        Ok(())
    );
}

#[test]
fn identity_rules() {
    for bad in ["T0", "T1.0", "T", "1", "T1.2.3", "T1.", "T.1", "T1.x", "t1"] {
        expect_rule(
            &with(periodic(), |c| c.identity.id = bad.into()),
            "identity.id.format",
            "identity.id",
        );
    }
    for good in ["", "T1", "T36.12"] {
        assert_eq!(
            validate(&with(periodic(), |c| c.identity.id = good.into())),
            Ok(()),
            "{good}"
        );
    }
    expect_rule(
        &with(periodic(), |c| c.identity.owner = "two words".into()),
        "identity.owner.format",
        "identity.owner",
    );
    expect_rule(
        &with(periodic(), |c| c.identity.group = Some("".into())),
        "identity.group.format",
        "identity.group",
    );
    expect_rule(
        &with(periodic(), |c| c.identity.labels = vec!["a".into(), "a".into()]),
        "identity.labels.format",
        "identity.labels[1]",
    );
}

#[test]
fn the_default_inflight_limit_follows_the_architecture() {
    let mut config = periodic();
    assert_eq!(config.effective_max_inflight(), 4);
    config.schedule.max_inflight = Some(2);
    assert_eq!(config.effective_max_inflight(), 2);
    assert_eq!(once().effective_max_inflight(), 1);
    assert_eq!(program().effective_max_inflight(), 1);
    assert_eq!(voice().effective_max_inflight(), 1);
    assert!(periodic().is_bounded());
    assert!(!TriggerConfig::default().is_bounded());
}

/// Every leaf that really differs between two trees must be in the diff.
/// Only for deltas without `$remove`: a removal shifts the later indices.
fn diff_is_complete(
    base: &TriggerConfig,
    next: &TriggerConfig,
    changes: &[hyperreactor_kernel::contract::FieldChange],
) {
    let before = base.to_value();
    let after = next.to_value();
    let mut reported: std::collections::BTreeMap<String, (Option<Value>, Value)> = changes
        .iter()
        .map(|c| (c.path.to_string(), (c.before.clone(), c.after.clone())))
        .collect();
    for (path, value) in leaves_of(&after) {
        let old = path.get(&before).cloned();
        if old.as_ref() != Some(&value) {
            let entry = reported
                .remove(&path.to_string())
                .unwrap_or_else(|| panic!("changed leaf {path} is missing from the diff"));
            assert_eq!(entry, (old, value), "{path}");
        }
    }
    for (path, value) in leaves_of(&before) {
        if path.get(&after).is_none() {
            let entry = reported
                .remove(&path.to_string())
                .unwrap_or_else(|| panic!("removed leaf {path} is missing from the diff"));
            assert_eq!(entry, (Some(value), Value::Null), "{path}");
        }
    }
    // Whatever is left was named by the delta without changing.
    for (path, (old, new)) in &reported {
        assert_eq!(old.as_ref(), Some(new), "{path} is reported as changed but is not");
    }
}

#[test]
fn every_list_cap_has_an_accept_and_a_reject_case() {
    let fill = |path: &str, n: usize| -> TriggerConfig {
        let mut config = periodic();
        match path {
            "input.blocks" => {
                config.input.blocks = (0..n)
                    .map(|i| BlockSpec {
                        text: format!("b{i}"),
                        ..Default::default()
                    })
                    .collect()
            }
            "capture.feeds" => {
                config.capture.feeds = (0..n)
                    .map(|i| FeedSpec {
                        id: i as u32 + 1,
                        window: latest(2, 1000),
                        ..Default::default()
                    })
                    .collect()
            }
            "identity.labels" => config.identity.labels = (0..n).map(|i| format!("l{i}")).collect(),
            "input.tools.tail" => {
                config.input.tools.tail = (0..n).map(|i| format!("t{i}")).collect()
            }
            "output.actions" => config.output.actions = (0..n).map(|i| format!("a{i}")).collect(),
            "output.macros" => config.output.macros = (0..n).map(|i| format!("m{i}")).collect(),
            "output.lifecycle" => {
                config.output.lifecycle = (0..n)
                    .map(|i| LIFECYCLE_VERBS[i % LIFECYCLE_VERBS.len()].to_string())
                    .collect()
            }
            "capture.feeds[*].formats" => {
                config.capture.feeds = vec![FeedSpec {
                    id: 1,
                    window: latest(2, 1000),
                    formats: (0..n)
                        .map(|i| ENCODINGS[i % ENCODINGS.len()].to_string())
                        .collect(),
                    ..Default::default()
                }];
            }
            "context.edit" => config.context.edit = vec![EditOp::Keep(1); n],
            "validity.guards" => {
                config.validity.guards = (0..n)
                    .map(|i| GuardSpec {
                        kind: GuardKind::Program,
                        entry: "*".into(),
                        params: serde_json::from_value(json!({"program": format!("P{i}.v")}))
                            .expect("object"),
                    })
                    .collect()
            }
            other => panic!("no filler for {other}"),
        }
        config
    };
    assert_eq!(LIST_CAPS.len(), 10);
    for (path, cap) in LIST_CAPS {
        let at = path.replace("[*]", "[0]");
        let over = fill(path, cap + 1);
        let violations = validate(&over).expect_err("over the cap");
        assert!(
            violations
                .iter()
                .any(|v| v.rule == "array.too_long" && v.path == at),
            "{path}: {violations:?}"
        );
        let at_cap = fill(path, *cap);
        let violations = validate(&at_cap).err().unwrap_or_default();
        assert!(
            !violations.iter().any(|v| v.rule == "array.too_long"),
            "{path} at the cap: {violations:?}"
        );
        // Only the lifecycle list cannot reach its cap with distinct values.
        if *path != "output.lifecycle" {
            assert_eq!(validate(&at_cap), Ok(()), "{path} at the cap");
        }
    }
}

#[test]
fn names_and_texts_are_bounded() {
    let name = "n".repeat(MAX_NAME);
    let long_name = "n".repeat(MAX_NAME + 1);
    let text = "t".repeat(MAX_TEXT);
    let long_text = "t".repeat(MAX_TEXT + 1);

    // Identifiers: 128 bytes.
    assert_eq!(validate(&with(periodic(), |c| c.identity.owner = name.clone())), Ok(()));
    expect_rule(
        &with(periodic(), |c| c.identity.owner = long_name.clone()),
        "name.too_long",
        "identity.owner",
    );
    assert_eq!(
        validate(&with(periodic(), |c| c.identity.labels = vec![name.clone()])),
        Ok(())
    );
    expect_rule(
        &with(periodic(), |c| c.identity.labels = vec![long_name.clone()]),
        "name.too_long",
        "identity.labels[0]",
    );
    let anchor = format!("node:{}", "n".repeat(MAX_NAME - 5));
    assert_eq!(anchor.len(), MAX_NAME);
    assert_eq!(validate(&with(periodic(), |c| c.context.anchor = anchor.clone())), Ok(()));
    expect_rule(
        &with(periodic(), |c| c.context.anchor = format!("{anchor}n")),
        "name.too_long",
        "context.anchor",
    );
    let source = format!("program:17.{}", "f".repeat(MAX_NAME - 11));
    assert_eq!(source.len(), MAX_NAME);
    let program_block = |source: String| {
        with(periodic(), |c| {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Program,
                source: Some(source),
                ..Default::default()
            })
        })
    };
    assert_eq!(validate(&program_block(source.clone())), Ok(()));
    expect_rule(
        &program_block(format!("{source}f")),
        "name.too_long",
        "input.blocks[0].source",
    );
    let guard = |program: String| {
        with(periodic(), |c| {
            c.validity.guards.push(GuardSpec {
                kind: GuardKind::Program,
                entry: "*".into(),
                params: serde_json::from_value(json!({ "program": program })).expect("object"),
            })
        })
    };
    assert_eq!(validate(&guard(format!("P.{}", "v".repeat(MAX_NAME - 2)))), Ok(()));
    expect_rule(
        &guard(format!("P.{}", "v".repeat(MAX_NAME - 1))),
        "name.too_long",
        "validity.guards[0].params.program",
    );

    // Free text: 64 KiB.
    let text_block = |text: String| {
        with(periodic(), |c| {
            c.input.blocks.push(BlockSpec {
                text,
                ..Default::default()
            })
        })
    };
    assert_eq!(validate(&text_block(text.clone())), Ok(()));
    expect_rule(
        &text_block(long_text.clone()),
        "string.too_long",
        "input.blocks[0].text",
    );
    let params_block = |value: Value| {
        with(periodic(), |c| {
            c.input.blocks.push(BlockSpec {
                params: serde_json::from_value(value).expect("object"),
                ..Default::default()
            })
        })
    };
    assert_eq!(validate(&params_block(json!({"note": text.clone()}))), Ok(()));
    expect_rule(
        &params_block(json!({"note": long_text.clone()})),
        "string.too_long",
        "input.blocks[0].params",
    );
    assert_eq!(
        validate(&with(periodic(), |c| c.context.edit = vec![EditOp::Edit(1, text.clone())])),
        Ok(())
    );
    expect_rule(
        &with(periodic(), |c| c.context.edit = vec![EditOp::Edit(1, long_text.clone())]),
        "string.too_long",
        "context.edit",
    );

    // A delta that carries an over-long text is refused as a whole.
    let err = apply_delta(&periodic(), &json!({"input": {"blocks": [{"text": long_text}]}}))
        .expect_err("over-long text");
    assert!(matches!(err, Reject::Invalid(_)));
}

#[test]
fn an_oversized_delta_is_rejected_before_anything_grows() {
    let base = periodic();
    let before = base.to_value();

    // Serialized size.
    let big = json!({"input": {"blocks": [{"text": "x".repeat(MAX_PATCH_BYTES)}]}});
    assert_eq!(
        apply_delta(&base, &big),
        Err(Reject::TooLarge {
            what: "serialized bytes",
            limit: MAX_PATCH_BYTES
        })
    );
    let under = json!({"input": {"blocks": [{"text": "x".repeat(60 * 1024)}]}});
    assert!(apply_delta(&base, &under).is_ok(), "under the limit");

    // How far an index may reach past the end.
    let empty = |n: usize| Value::Array(vec![json!({}); n]);
    let ahead = MAX_APPEND_AHEAD as usize;
    let (next, _) = apply_delta(&base, &json!({"input": {"blocks": empty(ahead + 1)}}))
        .expect("eight appends");
    assert_eq!(next.input.blocks.len(), ahead + 1);
    assert_eq!(
        apply_delta(&base, &json!({"input": {"blocks": empty(ahead + 2)}})),
        Err(Reject::IndexTooFar {
            path: "input.blocks".into(),
            index: MAX_APPEND_AHEAD + 1,
            len: 0
        })
    );
    // A leaf inside a far element is refused as well.
    let mut far = vec![json!({}); ahead + 1];
    far.push(json!({"text": "x"}));
    assert_eq!(
        apply_delta(&base, &json!({"input": {"blocks": far}})),
        Err(Reject::IndexTooFar {
            path: "input.blocks".into(),
            index: MAX_APPEND_AHEAD + 1,
            len: 0
        })
    );
    // Relative to a list that already has items.
    let three = with(periodic(), |c| {
        c.input.blocks = vec![BlockSpec::default(); 3];
    });
    let mut ok = vec![json!({}); 3 + ahead];
    ok.push(json!({"text": "x"}));
    assert!(apply_delta(&three, &json!({"input": {"blocks": ok}})).is_ok());
    let mut too_far = vec![json!({}); 3 + ahead + 1];
    too_far.push(json!({"text": "x"}));
    assert_eq!(
        apply_delta(&three, &json!({"input": {"blocks": too_far}})),
        Err(Reject::IndexTooFar {
            path: "input.blocks".into(),
            index: 3 + MAX_APPEND_AHEAD + 1,
            len: 3
        })
    );

    // Twenty thousand appends are refused at once, by the list cap.
    let many = json!({"input": {"blocks": empty(20_000)}});
    let started = Instant::now();
    let err = apply_delta(&base, &many).expect_err("too many blocks");
    let elapsed = started.elapsed();
    assert_eq!(
        err,
        Reject::Invalid(vec![array_too_long("input.blocks", 20_000, 32)])
    );
    assert!(
        elapsed < std::time::Duration::from_millis(10),
        "20000 appends took {elapsed:?} to be refused"
    );
    assert_eq!(base.to_value(), before);

    // A list that already has items: reaching past its cap is refused before
    // anything grows, up to the cap is fine.
    let thirty = with(periodic(), |c| {
        c.input.blocks = vec![BlockSpec::default(); 30];
    });
    let thirty_before = thirty.to_value();
    let mut over = vec![json!({}); 35];
    over[34] = json!({"text": "x"});
    assert_eq!(
        apply_delta(&thirty, &json!({"input": {"blocks": over}})),
        Err(Reject::Invalid(vec![array_too_long("input.blocks", 35, 32)]))
    );
    assert_eq!(thirty.to_value(), thirty_before);
    let mut at_cap = vec![json!({}); 32];
    at_cap[31] = json!({"text": "x"});
    assert!(apply_delta(&thirty, &json!({"input": {"blocks": at_cap}})).is_ok());
    // Feeds stop at eight.
    assert_eq!(
        apply_delta(&base, &json!({"capture": {"feeds": empty(9)}})),
        Err(Reject::Invalid(vec![array_too_long("capture.feeds", 9, 8)]))
    );

    // Named leaves: with the list caps a delta can change at most
    // 32×8 + 8×17 + 16×3 + 90 = 530 leaves, far below the leaf cap.
    let reach = 32 * 8 + 8 * 17 + 16 * 3 + 90;
    assert!(reach < MAX_CHANGED_LEAVES);
    // A delta may reach eight past the end, so start from 24 blocks.
    let twenty_four = with(periodic(), |c| {
        c.input.blocks = vec![BlockSpec::default(); 24];
    });
    let blocks: Vec<Value> = (0..32)
        .map(|i| {
            json!({
                "kind": "text",
                "text": format!("b{i}"),
                "source": null,
                "params": {},
                "preroll_ms": 0,
                "sample_at": "latest",
                "max_age_ms": null,
                "enabled": true
            })
        })
        .collect();
    let (next, changes) = apply_delta(&twenty_four, &json!({"input": {"blocks": blocks}}))
        .expect("every leaf of 32 blocks");
    assert_eq!(next.input.blocks.len(), 32);
    assert_eq!(changes.len(), 32 * 8);

    // Twenty thousand labels are one leaf: the list cap refuses them before
    // anything is merged.
    let labels: Vec<String> = (0..20_000).map(|i| format!("l{i}")).collect();
    let started = Instant::now();
    let err = apply_delta(&base, &json!({"identity": {"labels": labels}}))
        .expect_err("too many labels");
    let elapsed = started.elapsed();
    assert_eq!(
        err,
        Reject::Invalid(vec![array_too_long("identity.labels", 20_000, 32)])
    );
    // The bound only guards against merging the whole list before refusing;
    // "nothing was merged" is proved by the unchanged base below. A tight
    // wall-clock bound made this test fail whenever the machine was busy.
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "20000 labels took {elapsed:?} to be refused"
    );
    assert_eq!(base.to_value(), before);
}

#[test]
fn creation_with_an_empty_delta_goes_to_validation() {
    let base = periodic();
    let (next, changes) =
        apply_patch(&base, &json!({}), PatchMode::Create).expect("a valid tree");
    assert_eq!(next, base);
    assert!(changes.is_empty());

    // A no-op creation patch is not `NoChange` either.
    let (next, _) = apply_patch(&base, &json!({"source": {"period_ms": 100}}), PatchMode::Create)
        .expect("a valid tree");
    assert_eq!(next, base);

    // A tree that does not validate is refused by validation.
    let err = apply_patch(&TriggerConfig::default(), &json!({}), PatchMode::Create)
        .expect_err("the default tree is unbounded");
    match err {
        Reject::Invalid(violations) => {
            assert!(violations.iter().any(|v| v.rule == "limits.unbounded"));
        }
        other => panic!("unexpected {other:?}"),
    }

    // `set` still refuses both.
    assert_eq!(apply_delta(&base, &json!({})), Err(Reject::NoChange));
}

#[test]
fn block_sources_are_checked_against_kind_and_feeds() {
    let base = with(periodic(), |c| {
        c.capture.feeds = vec![
            FeedSpec {
                id: 2,
                window: latest(2, 1000),
                ..Default::default()
            },
            FeedSpec {
                id: 7,
                window: latest(1, 500),
                ..Default::default()
            },
        ];
    });
    let block = |kind: BlockKind, source: &str| {
        with(base.clone(), |c| {
            c.input.blocks.push(BlockSpec {
                kind,
                source: Some(source.to_string()),
                ..Default::default()
            });
        })
    };
    let ok = |kind: BlockKind, source: &str| {
        assert_eq!(validate(&block(kind, source)), Ok(()), "{kind} {source}")
    };
    let bad = |kind: BlockKind, source: &str, rule: &str| {
        expect_rule(&block(kind, source), rule, "input.blocks[0].source")
    };

    // image and video: a feed of this Trigger.
    for kind in [BlockKind::Image, BlockKind::Video] {
        ok(kind, "feed:2");
        ok(kind, "feed:7");
        bad(kind, "feed:99", "input.blocks.source.missing_feed");
        bad(kind, "feed:4294967296", "input.blocks.source.missing_feed");
        bad(kind, "program:17.filter", "input.blocks.source.kind");
        bad(kind, "sql:orders", "input.blocks.source.kind");
        bad(kind, "receipts", "input.blocks.source.kind");
        bad(kind, "P17.filter", "input.blocks.source.syntax");
        bad(kind, "feed:x", "input.blocks.source.syntax");
        bad(kind, "feed:-1", "input.blocks.source.syntax");
        bad(kind, "feed:", "input.blocks.source.syntax");
        bad(kind, "screen", "input.blocks.source.syntax");
    }
    // audio: a program, there is no audio feed.
    ok(BlockKind::Audio, "program:17.filter");
    bad(BlockKind::Audio, "feed:2", "input.blocks.source.kind");
    bad(BlockKind::Audio, "sql:orders", "input.blocks.source.kind");
    bad(BlockKind::Audio, "receipts", "input.blocks.source.kind");
    bad(BlockKind::Audio, "program:17", "input.blocks.source.syntax");
    bad(BlockKind::Audio, "program:17.", "input.blocks.source.syntax");
    bad(BlockKind::Audio, "program:x.y", "input.blocks.source.syntax");
    bad(BlockKind::Audio, "program:17.a.b", "input.blocks.source.syntax");
    // program: a program or an existing feed.
    ok(BlockKind::Program, "program:17.filter");
    ok(BlockKind::Program, "feed:2");
    bad(BlockKind::Program, "feed:99", "input.blocks.source.missing_feed");
    bad(BlockKind::Program, "sql:orders", "input.blocks.source.kind");
    bad(BlockKind::Program, "receipts", "input.blocks.source.kind");
    // sql.
    ok(BlockKind::Sql, "sql:orders");
    bad(BlockKind::Sql, "program:17.filter", "input.blocks.source.kind");
    bad(BlockKind::Sql, "feed:2", "input.blocks.source.kind");
    bad(BlockKind::Sql, "receipts", "input.blocks.source.kind");
    bad(BlockKind::Sql, "sql:", "input.blocks.source.syntax");
    bad(BlockKind::Sql, "sql:two-words", "input.blocks.source.syntax");
    // receipts.
    ok(BlockKind::Receipts, "receipts");
    bad(BlockKind::Receipts, "feed:2", "input.blocks.source.kind");
    bad(BlockKind::Receipts, "sql:orders", "input.blocks.source.kind");
    bad(BlockKind::Receipts, "receipts:all", "input.blocks.source.syntax");

    // Removing the feed breaks the reference.
    let mut broken = block(BlockKind::Video, "feed:2");
    broken.capture.feeds.retain(|feed| feed.id != 2);
    expect_rule(&broken, "input.blocks.source.missing_feed", "input.blocks[0].source");

    // A delta that adds the feed and the block together is fine; a delta
    // that only adds the block is refused.
    let (next, _) = apply_delta(
        &periodic(),
        &json!({
            "capture": {"feeds": [{"id": 5, "window": {"latest": {"count": 2}}}]},
            "input": {"blocks": [{"kind": "image", "source": "feed:5"}]}
        }),
    )
    .expect("feed and block in one delta");
    assert_eq!(validate(&next), Ok(()));
    let err = apply_delta(
        &periodic(),
        &json!({"input": {"blocks": [{"kind": "image", "source": "feed:5"}]}}),
    )
    .expect_err("no such feed");
    assert!(matches!(err, Reject::Invalid(_)));
}

#[test]
fn materialized_siblings_are_part_of_the_diff() {
    // The reviewer's case: naming two leaves of an absent ROI on an existing
    // feed materializes it with its defaults.
    let base = with(periodic(), |c| {
        c.capture.feeds.push(FeedSpec {
            id: 2,
            window: latest(2, 1000),
            ..Default::default()
        });
    });
    let (next, changes) = apply_delta(
        &base,
        &json!({"capture": {"feeds": [{"roi": {"w": 100, "h": 100}}]}}),
    )
    .expect("applies");
    let roi = |leaf: &str| change(&changes, &format!("capture.feeds[0].roi.{leaf}"));
    assert_eq!(roi("x").before, None);
    assert_eq!(roi("x").after, json!(0));
    assert_eq!(roi("y").before, None);
    assert_eq!(roi("y").after, json!(0));
    assert_eq!(roi("w").before, None);
    assert_eq!(roi("w").after, json!(100));
    assert_eq!(roi("h").after, json!(100));
    assert_eq!(next.capture.feeds[0].roi.as_ref().expect("roi").x, 0);
    diff_is_complete(&base, &next, &changes);

    // The same inside an appended element; the named `latest` window is
    // materialized with its default age too.
    let base = periodic();
    let (next, changes) = apply_delta(
        &base,
        &json!({"capture": {"feeds": [
            {"window": {"latest": {"count": 2}}, "roi": {"w": 100, "h": 100}}
        ]}}),
    )
    .expect("applies");
    let roi = |leaf: &str| change(&changes, &format!("capture.feeds[0].roi.{leaf}"));
    assert_eq!(roi("x").before, None);
    assert_eq!(roi("x").after, json!(0));
    assert_eq!(roi("y").after, json!(0));
    assert_eq!(roi("w").after, json!(100));
    assert_eq!(roi("h").after, json!(100));
    let age = change(&changes, "capture.feeds[0].window.latest.max_age_ms");
    assert_eq!(age.before, None);
    assert_eq!(age.after, json!(1000));
    assert_eq!(validate(&next), Ok(()));
    diff_is_complete(&base, &next, &changes);

    // A condition object on a condition source.
    let base = with(periodic(), |c| {
        c.source.kind = SourceKind::Condition;
        c.source.period_ms = None;
        c.limits.budget.rpm_class = RpmClass::Shared;
    });
    let (next, changes) = apply_delta(
        &base,
        &json!({"source": {"condition": {"ref": "sql:orders"}}}),
    )
    .expect("applies");
    assert_eq!(change(&changes, "source.condition.ref").before, None);
    assert_eq!(change(&changes, "source.condition.edge").before, None);
    assert_eq!(change(&changes, "source.condition.edge").after, json!("rising"));
    assert_eq!(change(&changes, "source.condition.cooldown_ms").after, json!(0));
    assert_eq!(validate(&next), Ok(()));
    diff_is_complete(&base, &next, &changes);

    // A program object of which the id and the function are named: the
    // version is materialized with its default.
    let base = periodic();
    let (next, changes) = apply_delta(
        &base,
        &json!({
            "target": {"kind": "program", "program": {"id": 17, "function": "predict"}},
            "limits": {"budget": {"rpm_class": "shared"}}
        }),
    )
    .expect("applies");
    assert_eq!(change(&changes, "target.program.id").before, None);
    assert_eq!(change(&changes, "target.program.id").after, json!(17));
    assert_eq!(change(&changes, "target.program.version").before, None);
    assert_eq!(change(&changes, "target.program.version").after, Value::Null);
    assert_eq!(validate(&next), Ok(()));
    diff_is_complete(&base, &next, &changes);

    // Clearing an object reports its leaves as removed.
    let (cleared, changes) = apply_delta(
        &next,
        &json!({
            "target": {"kind": "llm", "program": null},
            "limits": {"budget": {"rpm_class": "reserved"}}
        }),
    )
    .expect("applies");
    assert!(cleared.target.program.is_none());
    let function = change(&changes, "target.program.function");
    assert_eq!(function.before, Some(json!("predict")));
    assert_eq!(function.after, Value::Null);
    diff_is_complete(&next, &cleared, &changes);
}

#[test]
fn validate_at_checks_the_expiry() {
    let mut config = periodic();
    config.limits.expires_at_us = Some(1_000);
    // Structural validation does not look at the clock.
    assert_eq!(validate(&config), Ok(()));
    assert_eq!(validate_at(&config, 999), Ok(()));
    assert_eq!(
        validate_at(&config, 1_000),
        Err(vec![Violation {
            path: "limits.expires_at_us".into(),
            rule: "limits.expires_at_us.past",
            message: "expires at 1000, which is not later than now 1000".into(),
        }])
    );
    assert!(validate_at(&config, 5_000).is_err());

    // Structural errors are reported together with the expiry.
    config.output.max_actions = 0;
    let violations = validate_at(&config, 5_000).expect_err("two rules");
    assert_eq!(violations.len(), 2);

    // Without an expiry the clock changes nothing.
    config.limits.expires_at_us = None;
    assert_eq!(
        validate_at(&config, u64::MAX),
        Err(vec![Violation {
            path: "output.max_actions".into(),
            rule: "output.max_actions.positive",
            message: "must be at least 1".into(),
        }])
    );
}

#[test]
fn frame_change_source_rules() {
    let frame_change = || {
        with(periodic(), |c| {
            c.source.kind = SourceKind::FrameChange;
            c.source.period_ms = None;
            c.source.frame_change = Some(hyperreactor_kernel::contract::config::FrameChangeSpec {
                feed: 2,
                ..Default::default()
            });
            c.capture.feeds.push(FeedSpec {
                id: 2,
                window: latest(2, 1000),
                ..Default::default()
            });
            c.limits.budget.rpm_class = RpmClass::Shared;
        })
    };
    assert_eq!(validate(&frame_change()), Ok(()));

    expect_rule(
        &with(frame_change(), |c| c.source.frame_change = None),
        "source.frame_change.required",
        "source.frame_change",
    );
    expect_rule(
        &with(frame_change(), |c| {
            c.source.frame_change.as_mut().expect("frame change").feed = 0;
        }),
        "source.frame_change.feed.positive",
        "source.frame_change.feed",
    );
    for settle in [0, 5_000] {
        let config = with(frame_change(), |c| {
            c.source
                .frame_change
                .as_mut()
                .expect("frame change")
                .settle_ms = settle;
        });
        assert_eq!(validate(&config), Ok(()), "{settle}");
    }
    expect_rule(
        &with(frame_change(), |c| {
            c.source
                .frame_change
                .as_mut()
                .expect("frame change")
                .settle_ms = 5_001;
        }),
        "source.frame_change.settle_ms.range",
        "source.frame_change.settle_ms",
    );
    for wait in [1, 10_000] {
        let config = with(frame_change(), |c| {
            c.source
                .frame_change
                .as_mut()
                .expect("frame change")
                .max_wait_ms = wait;
        });
        assert_eq!(validate(&config), Ok(()), "{wait}");
    }
    for wait in [0, 10_001] {
        let config = with(frame_change(), |c| {
            c.source
                .frame_change
                .as_mut()
                .expect("frame change")
                .max_wait_ms = wait;
        });
        expect_rule(
            &config,
            "source.frame_change.max_wait_ms.range",
            "source.frame_change.max_wait_ms",
        );
    }
    for cooldown in [0, 60_000] {
        let config = with(frame_change(), |c| {
            c.source
                .frame_change
                .as_mut()
                .expect("frame change")
                .cooldown_ms = cooldown;
        });
        assert_eq!(validate(&config), Ok(()), "{cooldown}");
    }
    expect_rule(
        &with(frame_change(), |c| {
            c.source
                .frame_change
                .as_mut()
                .expect("frame change")
                .cooldown_ms = 60_001;
        }),
        "source.frame_change.cooldown_ms.range",
        "source.frame_change.cooldown_ms",
    );
    expect_rule(
        &with(frame_change(), |c| {
            c.source.frame_change.as_mut().expect("frame change").feed = 99;
        }),
        "source.frame_change.feed.missing",
        "source.frame_change.feed",
    );
    expect_rule(
        &with(frame_change(), |c| {
            c.target.kind = TargetKind::Macro;
            c.target.r#macro = Some(MacroRef {
                id: 7,
                version: Some(2),
            });
        }),
        "source.frame_change.target_kind",
        "source.frame_change",
    );
    // An llm or program target can execute a change-driven Trigger.
    let program_target = with(frame_change(), |c| {
        c.target.kind = TargetKind::Program;
        c.target.program = Some(ProgramRef {
            id: 17,
            version: None,
            function: "predict".into(),
        });
        c.target.policy = Policy::Ordered;
    });
    assert_eq!(validate(&program_target), Ok(()));
}

#[test]
fn view_rules() {
    let view = |edit: &dyn Fn(&mut hyperreactor_kernel::contract::config::View)| {
        with(periodic(), |c| {
            c.view.enabled = true;
            edit(&mut c.view);
        })
    };
    assert_eq!(validate(&view(&|_| {})), Ok(()));
    assert_eq!(
        validate(&view(&|v| {
            v.modes = vec!["wide".into(), "burst_grid".into()];
            v.max_fps = 0.1;
            v.max_window_ms = 1;
            v.max_ttl_ms = 1;
            v.max_ttl_turns = 1;
            v.max_pure_rounds = 1;
        })),
        Ok(())
    );
    assert_eq!(
        validate(&view(&|v| {
            v.max_fps = 120.0;
            v.max_window_ms = 10_000;
            v.max_ttl_ms = 60_000;
            v.max_ttl_turns = 8;
            v.max_pure_rounds = 8;
        })),
        Ok(())
    );

    expect_rule(
        &view(&|v| v.modes = vec!["bogus".into()]),
        "view.modes.known",
        "view.modes[0]",
    );
    expect_rule(
        &view(&|v| v.modes = vec!["wide".into(), "wide".into()]),
        "view.modes.unique",
        "view.modes[1]",
    );
    expect_rule(
        &view(&|v| {
            v.modes = vec![
                "wide".into(),
                "roi".into(),
                "flow".into(),
                "burst_rgb".into(),
                "burst_grid".into(),
                "wide".into(),
            ];
        }),
        "view.modes.too_many",
        "view.modes",
    );
    for bad in [0.0, 120.1, f64::NAN, f64::INFINITY] {
        expect_rule(
            &view(&|v| v.max_fps = bad),
            "view.max_fps.range",
            "view.max_fps",
        );
    }
    for bad in [0, 10_001] {
        expect_rule(
            &view(&|v| v.max_window_ms = bad),
            "view.max_window_ms.range",
            "view.max_window_ms",
        );
    }
    for bad in [0, 60_001] {
        expect_rule(
            &view(&|v| v.max_ttl_ms = bad),
            "view.max_ttl_ms.range",
            "view.max_ttl_ms",
        );
    }
    for bad in [0, 9] {
        expect_rule(
            &view(&|v| v.max_ttl_turns = bad),
            "view.max_ttl_turns.range",
            "view.max_ttl_turns",
        );
        expect_rule(
            &view(&|v| v.max_pure_rounds = bad),
            "view.max_pure_rounds.range",
            "view.max_pure_rounds",
        );
    }
}

#[test]
fn input_block_age_media_and_sample_at_rules() {
    let feed = |window: FeedWindow| {
        with(periodic(), |c| {
            c.capture.feeds.push(FeedSpec {
                id: 2,
                window,
                ..Default::default()
            });
        })
    };
    let image = |window: FeedWindow, sample_at: SampleAt, enabled: bool| {
        with(feed(window), |c| {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Image,
                source: Some("feed:2".into()),
                sample_at,
                enabled,
                ..Default::default()
            });
        })
    };
    let historical = || FeedWindow {
        range_ms: Some([-500, 0]),
        fps: Some(10.0),
        ..Default::default()
    };
    assert_eq!(
        validate(&image(historical(), SampleAt::History, true)),
        Ok(())
    );
    assert_eq!(
        validate(&image(historical(), SampleAt::Latest, true)),
        Ok(())
    );

    expect_rule(
        &with(periodic(), |c| {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Program,
                source: Some("program:17.filter".into()),
                max_age_ms: Some(0),
                ..Default::default()
            });
        }),
        "input.blocks.max_age_ms.positive",
        "input.blocks[0].max_age_ms",
    );
    for bad in [json!(0), json!("two"), json!(-1), json!(1.5)] {
        let block = with(feed(latest(2, 1000)), |c| {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Image,
                source: Some("feed:2".into()),
                params: serde_json::from_value(json!({ "min_media_items": bad })).expect("object"),
                ..Default::default()
            });
        });
        expect_rule(
            &block,
            "input.blocks.params.min_media_items",
            "input.blocks[0].params.min_media_items",
        );
    }
    assert_eq!(
        validate(&with(feed(latest(2, 1000)), |c| {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Image,
                source: Some("feed:2".into()),
                params: serde_json::from_value(json!({ "min_media_items": 1 })).expect("object"),
                ..Default::default()
            });
        })),
        Ok(())
    );

    expect_rule(
        &image(latest(2, 1000), SampleAt::History, true),
        "input.blocks.sample_at.history_window",
        "input.blocks[0].sample_at",
    );
    let conflict = with(feed(historical()), |c| {
        for sample_at in [SampleAt::Latest, SampleAt::History] {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Image,
                source: Some("feed:2".into()),
                sample_at,
                ..Default::default()
            });
        }
    });
    expect_rule(
        &conflict,
        "input.blocks.sample_at.conflict",
        "input.blocks[0].sample_at",
    );
    expect_rule(
        &conflict,
        "input.blocks.sample_at.conflict",
        "input.blocks[1].sample_at",
    );
    let agreeing = with(feed(historical()), |c| {
        for _ in 0..2 {
            c.input.blocks.push(BlockSpec {
                kind: BlockKind::Image,
                source: Some("feed:2".into()),
                sample_at: SampleAt::History,
                ..Default::default()
            });
        }
    });
    assert_eq!(validate(&agreeing), Ok(()));
    let disabled = with(feed(historical()), |c| {
        c.input.blocks.push(BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:2".into()),
            sample_at: SampleAt::Latest,
            ..Default::default()
        });
        c.input.blocks.push(BlockSpec {
            kind: BlockKind::Image,
            source: Some("feed:2".into()),
            sample_at: SampleAt::History,
            enabled: false,
            ..Default::default()
        });
    });
    assert_eq!(validate(&disabled), Ok(()));
}

#[test]
fn external_channel_and_output_macro_rules() {
    for bad in ["", "two words", "tab\tchannel"] {
        expect_rule(
            &with(voice(), |c| {
                c.source.external.as_mut().expect("external").channel = bad.into();
            }),
            "source.external.channel.format",
            "source.external.channel",
        );
    }
    assert_eq!(
        validate(&with(voice(), |c| {
            c.source.external.as_mut().expect("external").channel = "mic:1".into();
        })),
        Ok(())
    );

    expect_rule(
        &with(periodic(), |c| {
            c.output.macros = vec!["macro_ok".into(), "two words".into()];
        }),
        "output.macros.format",
        "output.macros[1]",
    );
    expect_rule(
        &with(periodic(), |c| {
            c.output.macros = vec!["dup".into(), "dup".into()];
        }),
        "output.macros.format",
        "output.macros[1]",
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.output.macros = vec!["macro_a".into(), "macro_b".into()];
        })),
        Ok(())
    );
}

#[test]
fn feed_max_bytes_rule() {
    expect_rule(
        &with(periodic(), |c| {
            c.capture.feeds.push(FeedSpec {
                id: 2,
                window: latest(2, 1000),
                max_bytes: 0,
                ..Default::default()
            });
        }),
        "capture.feeds.max_bytes.positive",
        "capture.feeds[0].max_bytes",
    );
    assert_eq!(
        validate(&with(periodic(), |c| {
            c.capture.feeds.push(FeedSpec {
                id: 2,
                window: latest(2, 1000),
                max_bytes: 1,
                ..Default::default()
            });
        })),
        Ok(())
    );
}

#[test]
fn schedule_max_catch_up_matches_checkpoint_ceiling() {
    let over = with(periodic(), |c| {
        c.schedule.missed = Missed::CatchUp;
        c.schedule.max_catch_up = Some(65_537);
    });
    expect_rule(
        &over,
        "schedule.max_catch_up.ceiling",
        "schedule.max_catch_up",
    );

    let at_ceiling = with(periodic(), |c| {
        c.schedule.missed = Missed::CatchUp;
        c.schedule.max_catch_up = Some(65_536);
    });
    assert_eq!(validate(&at_ceiling), Ok(()));
}
