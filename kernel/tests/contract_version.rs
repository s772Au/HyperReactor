//! Versions, snapshots, optimistic concurrency, change events and runtime state.

use hyperreactor_kernel::contract::config::{RpmClass, SourceKind, TriggerConfig};
use hyperreactor_kernel::contract::delta::{Reject, leaves_of};
use hyperreactor_kernel::contract::event::{Actor, ConfigEvent, ConfigEventKind, EventError};
use hyperreactor_kernel::contract::field::{FIELDS, FieldPath};
use hyperreactor_kernel::contract::state::{STATE_FIELDS, StateParts, Status, TriggerState};
use hyperreactor_kernel::contract::version::{ConfigStore, ConfigVersion, EditError};
use hyperreactor_kernel::contract::validate::validate;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

fn periodic() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.period_ms = Some(100);
    config.limits.max_fires = Some(30);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config
}

fn store() -> ConfigStore {
    ConfigStore::create(periodic(), 1_000, Actor::Host).expect("valid").0
}

fn path(text: &str) -> FieldPath {
    FieldPath::parse(text).expect("path parses")
}

#[test]
fn versions_start_at_one_and_grow_by_one() {
    assert_eq!(ConfigVersion::FIRST.get(), 1);
    assert_eq!(ConfigVersion::default(), ConfigVersion::FIRST);
    assert_eq!(ConfigVersion::new(0), None);
    assert_eq!(ConfigVersion::new(7).map(ConfigVersion::get), Some(7));
    assert_eq!(ConfigVersion::FIRST.next().map(ConfigVersion::get), Some(2));
    assert_eq!(ConfigVersion::new(u64::MAX).and_then(ConfigVersion::next), None);
    assert!(ConfigVersion::FIRST < ConfigVersion::FIRST.next().expect("next"));
    assert_eq!(serde_json::to_value(ConfigVersion::FIRST).expect("serializes"), json!(1));
    assert_eq!(
        serde_json::from_value::<ConfigVersion>(json!(3)).expect("parses"),
        ConfigVersion::new(3).expect("valid")
    );
    assert!(serde_json::from_value::<ConfigVersion>(json!(0)).is_err());
}

#[test]
fn creation_validates_and_records_the_whole_tree() {
    let (store, snapshot, event) =
        ConfigStore::create(periodic(), 1_000, Actor::Trigger("T2".into())).expect("valid");
    assert_eq!(store.version(), snapshot.version);
    assert_eq!(snapshot.version, ConfigVersion::FIRST);
    assert_eq!(snapshot.at_us, 1_000);
    assert_eq!(snapshot.by, Actor::Trigger("T2".into()));
    assert_eq!(event.kind, ConfigEventKind::Created);
    assert_eq!(event.at_us, 1_000);
    assert_eq!(event.by, Actor::Trigger("T2".into()));
    assert!(event.before.is_none());
    assert_eq!(event.after.as_deref(), Some(&periodic()));
    // A creation records every leaf that exists in this configuration tree.
    // With the G-17 `view` section the registry has 98 leaves: 60 exist in the
    // default periodic tree below, and the other 38 live in absent optional
    // objects (condition, signal, external, program, macro) and in empty
    // lists (blocks 8, feeds 17, guards 3). Derive both sides from the registry
    // and the serialized tree instead of hardcoding the count, so adding a
    // future leaf cannot make this assertion stale again.
    let leaves = leaves_of(&periodic().to_value());
    let recorded: HashSet<FieldPath> = event.changes.iter().map(|c| c.path.clone()).collect();
    let existing: HashSet<FieldPath> = leaves.iter().map(|(path, _)| path.clone()).collect();
    assert_eq!(
        recorded.len(),
        event.changes.len(),
        "a creation names each existing leaf once"
    );
    assert_eq!(
        recorded, existing,
        "every existing leaf is part of a creation (registry {} leaves, {} existing here)",
        FIELDS.len(),
        existing.len()
    );
    let registry: BTreeSet<String> = FIELDS.iter().map(|spec| spec.path.to_string()).collect();
    assert!(
        existing.iter().all(|path| registry.contains(&path.to_string())),
        "every recorded leaf comes from the contract field registry"
    );
    assert!(event.changes.iter().all(|c| c.before.is_none() && c.changed()));
    assert_eq!(event.version, snapshot.version);

    let invalid = TriggerConfig::default();
    let violations = ConfigStore::create(invalid, 0, Actor::Host).expect_err("unbounded");
    assert!(violations.iter().any(|v| v.rule == "limits.unbounded"));
}

#[test]
fn an_edit_bumps_the_version_and_leaves_old_snapshots_alone() {
    let mut store = store();
    let before = store.snapshot();
    let in_flight: Arc<TriggerConfig> = store.config().clone();

    let (after, event) = store
        .apply(
            &json!({"source": {"period_ms": 200}, "inference": {"effort": "low"}}),
            2_000,
            Actor::Trigger("T2".into()),
        )
        .expect("edit applies");
    assert_eq!(after.version.get(), 2);
    assert_eq!(store.version().get(), 2);
    assert_eq!(after.at_us, 2_000);
    assert_eq!(after.by, Actor::Trigger("T2".into()));
    assert_eq!(after.config.source.period_ms, Some(200));

    // The round that was fired with the old version keeps the old tree.
    assert_eq!(in_flight.source.period_ms, Some(100));
    assert_eq!(before.config.source.period_ms, Some(100));
    assert_eq!(before.version.get(), 1);
    assert!(Arc::ptr_eq(store.config(), &after.config));

    assert_eq!(event.kind, ConfigEventKind::Edited);
    assert_eq!(event.version.get(), 2);
    assert_eq!(event.before.as_ref(), Some(&before.config));
    assert_eq!(event.after.as_ref(), Some(&after.config));
    assert_eq!(event.changes.len(), 2);
    let period = event
        .changes
        .iter()
        .find(|c| c.path == path("source.period_ms"))
        .expect("period changed");
    assert_eq!(period.before, Some(json!(100)));
    assert_eq!(period.after, json!(200));
    assert!(event.changed());

    // Three more edits: the version is monotonic.
    for expected in 3..=5 {
        let (snapshot, _) = store
            .apply(&json!({"source": {"period_ms": 200 + expected}}), 3_000, Actor::Host)
            .expect("edit applies");
        assert_eq!(snapshot.version.get(), expected);
    }
}

#[test]
fn a_rejected_edit_changes_nothing() {
    let mut store = store();
    let before = store.snapshot();
    for patch in [
        json!({"source": {"period_ms": "fast"}}),
        json!({"identity": {"ring": "system"}}),
        json!({"nope": 1}),
        json!({"source": {"period_ms": null}}),
        json!({"source": {"jitter_ms": 500}}),
    ] {
        let err = store
            .apply(&patch, 2_000, Actor::Host)
            .expect_err("the edit is refused");
        assert!(matches!(err, EditError::Rejected(_)), "{patch}: {err}");
        assert_eq!(store.snapshot(), before);
        assert_eq!(store.version().get(), 1);
    }
}

#[test]
fn the_expected_version_is_an_optimistic_lock() {
    let mut store = store();
    let (first, _) = store
        .apply(&json!({"v": 1, "source": {"period_ms": 200}}), 2_000, Actor::Host)
        .expect("the expected version matches");
    assert_eq!(first.version.get(), 2);

    // A second writer that still believes in version 1 is refused.
    let err = store
        .apply(&json!({"v": 1, "source": {"period_ms": 300}}), 2_100, Actor::Host)
        .expect_err("stale expected version");
    assert_eq!(
        err,
        EditError::VersionMismatch {
            expected: ConfigVersion::FIRST,
            actual: ConfigVersion::new(2).expect("valid")
        }
    );
    assert_eq!(store.config().source.period_ms, Some(200), "nothing was applied");

    // The right version goes through.
    let (second, _) = store
        .apply(&json!({"v": 2, "source": {"period_ms": 300}}), 2_200, Actor::Host)
        .expect("the expected version matches");
    assert_eq!(second.version.get(), 3);

    // A version from the future is refused as well.
    let err = store
        .apply(&json!({"v": 9, "source": {"period_ms": 400}}), 2_300, Actor::Host)
        .expect_err("future expected version");
    assert!(matches!(err, EditError::VersionMismatch { .. }));

    // Without `v` the edit is unconditional.
    let (third, _) = store
        .apply(&json!({"source": {"period_ms": 400}}), 2_400, Actor::Host)
        .expect("unconditional edit");
    assert_eq!(third.version.get(), 4);

    // `v` must be a positive integer, and it is not a field.
    for bad in [json!({"v": 0}), json!({"v": -1}), json!({"v": 1.5}), json!({"v": "1"}), json!({"v": null})] {
        let err = store.apply(&bad, 2_500, Actor::Host).expect_err("bad version");
        assert_eq!(
            err,
            EditError::Rejected(Reject::TypeMismatch {
                path: "v".into(),
                expected: "a positive integer version".into()
            }),
            "{bad}"
        );
    }
    let err = store
        .apply(&json!({"source": {"v": 4}}), 2_500, Actor::Host)
        .expect_err("v is only a top-level condition");
    assert_eq!(err, EditError::Rejected(Reject::UnknownField { path: "source.v".into() }));
    assert_eq!(store.version().get(), 4);
}

#[test]
fn an_edit_that_changes_no_leaf_is_refused_and_leaves_no_event() {
    let mut store = store();
    let before = store.snapshot();
    let err = store
        .apply(&json!({"source": {"period_ms": 100}}), 2_000, Actor::Host)
        .expect_err("a delta that changes no leaf is refused");
    assert_eq!(err, EditError::Rejected(Reject::NoChange));
    assert_eq!(store.snapshot(), before);
    assert_eq!(store.version().get(), 1);

    // An empty delta is the same.
    let err = store
        .apply(&json!({}), 2_100, Actor::Host)
        .expect_err("an empty delta is refused");
    assert_eq!(err, EditError::Rejected(Reject::NoChange));
    assert_eq!(store.snapshot(), before);
}

#[test]
fn retargeting_is_its_own_event() {
    let mut store = store();
    let (_, event) = store
        .apply(&json!({"context": {"anchor": "T3"}}), 2_000, Actor::Trigger("T1".into()))
        .expect("retarget applies");
    assert_eq!(event.kind, ConfigEventKind::Retargeted);
    assert_eq!(event.by, Actor::Trigger("T1".into()));
    assert_eq!(event.changes.len(), 1);
    assert_eq!(event.changes[0].path, path("context.anchor"));
    assert_eq!(event.changes[0].before, Some(json!("base")));
    assert_eq!(event.changes[0].after, json!("T3"));

    // Together with another change it is an ordinary edit.
    let (_, event) = store
        .apply(
            &json!({"context": {"anchor": "self"}, "source": {"period_ms": 150}}),
            2_100,
            Actor::Host,
        )
        .expect("edit applies");
    assert_eq!(event.kind, ConfigEventKind::Edited);

    // A delta that only names the anchor without changing it changes nothing.
    let err = store
        .apply(&json!({"context": {"anchor": "self"}}), 2_200, Actor::Host)
        .expect_err("no change");
    assert_eq!(err, EditError::Rejected(Reject::NoChange));
    assert_eq!(store.version().get(), 3);
}

#[test]
fn pause_and_resume_are_toggles_of_one_leaf() {
    let mut store = store();
    let running = store.snapshot();
    let (paused, _) = store
        .apply(&json!({"lifecycle": {"enabled": false}}), 2_000, Actor::Trigger("T1".into()))
        .expect("pause applies");
    let event = ConfigEvent::paused(&running, &paused).expect("enabled went false");
    assert_eq!(event.kind, ConfigEventKind::Paused);
    assert_eq!(event.changes.len(), 1);
    assert_eq!(event.changes[0].path, path("lifecycle.enabled"));
    assert_eq!(event.changes[0].before, Some(json!(true)));
    assert_eq!(event.changes[0].after, json!(false));
    assert_eq!(event.version, paused.version);

    let (resumed, _) = store
        .apply(&json!({"lifecycle": {"enabled": true}}), 3_000, Actor::Host)
        .expect("resume applies");
    let event = ConfigEvent::resumed(&paused, &resumed).expect("enabled went true");
    assert_eq!(event.kind, ConfigEventKind::Resumed);
    assert_eq!(event.changes[0].before, Some(json!(false)));
    assert_eq!(event.changes[0].after, json!(true));

    // The direction is checked.
    assert_eq!(
        ConfigEvent::paused(&resumed, &resumed),
        Err(EventError::NotToggled)
    );
    assert_eq!(
        ConfigEvent::paused(&running, &resumed),
        Err(EventError::NotToggled)
    );
    assert_eq!(
        ConfigEvent::paused(&paused, &running),
        Err(EventError::NotToggled)
    );
    assert_eq!(
        ConfigEvent::resumed(&running, &paused),
        Err(EventError::NotToggled)
    );
}

#[test]
fn lifecycle_events_carry_actor_time_and_version() {
    let store = store();
    let snapshot = store.snapshot();
    let by = Actor::Trigger("T1".into());

    let stopped = ConfigEvent::stopped(&snapshot, 5_000, by.clone(), Some("fire".into()));
    assert_eq!(stopped.kind, ConfigEventKind::Stopped);
    assert_eq!(stopped.at_us, 5_000);
    assert_eq!(stopped.by, by);
    assert_eq!(stopped.version, snapshot.version);
    assert_eq!(stopped.note.as_deref(), Some("fire"));
    assert_eq!(stopped.before, stopped.after);
    assert!(stopped.changes.is_empty());
    assert!(!stopped.changed());

    let deleted = ConfigEvent::deleted(&snapshot, 5_100, by.clone(), None);
    assert_eq!(deleted.kind, ConfigEventKind::Deleted);
    assert_eq!(deleted.note, None);

    let revoked = ConfigEvent::revoked(&snapshot, 5_200, by, Some("FIRE".into()));
    assert_eq!(revoked.kind, ConfigEventKind::Revoked);

    let expired = ConfigEvent::expired(&snapshot, 6_000);
    assert_eq!(expired.kind, ConfigEventKind::Expired);
    assert_eq!(expired.by, Actor::System);

    let exhausted = ConfigEvent::exhausted(&snapshot, 6_100);
    assert_eq!(exhausted.kind, ConfigEventKind::Exhausted);
    assert_eq!(exhausted.by, Actor::System);

    // The ten kinds of the contract exist.
    assert_eq!(ConfigEventKind::ALL.len(), 10);
    let names: Vec<&str> = ConfigEventKind::ALL.iter().map(|k| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "created",
            "edited",
            "retargeted",
            "paused",
            "resumed",
            "stopped",
            "deleted",
            "expired",
            "exhausted",
            "revoked"
        ]
    );
}

#[test]
fn events_round_trip_through_json() {
    let mut store = store();
    let (_, _, created) = ConfigStore::create(periodic(), 1_000, Actor::Host).expect("valid");
    let first = store.snapshot();
    let (after, edited) = store
        .apply(
            &json!({"source": {"period_ms": 250}, "input": {"blocks": [{"text": "看"}]}}),
            2_000,
            Actor::Trigger("T1.2".into()),
        )
        .expect("edit applies");
    for event in [&created, &edited] {
        let text = serde_json::to_string(event).expect("serializes");
        let back: ConfigEvent = serde_json::from_str(&text).expect("parses");
        assert_eq!(&back, event);
        assert_eq!(serde_json::to_string(&back).expect("serializes"), text);
    }
    let value: Value = serde_json::to_value(&edited).expect("serializes");
    assert_eq!(value["kind"], json!("edited"));
    assert_eq!(value["by"], json!({"trigger": "T1.2"}));
    assert_eq!(value["version"], json!(2));
    assert_eq!(value["at_us"], json!(2_000));
    let period = value["changes"]
        .as_array()
        .expect("array")
        .iter()
        .find(|c| c["path"] == json!("source.period_ms"))
        .expect("period changed");
    assert_eq!(period["before"], json!(100));
    assert_eq!(period["after"], json!(250));
    assert_eq!(value["before"]["source"]["period_ms"], json!(100));
    assert_eq!(value["after"]["source"]["period_ms"], json!(250));

    let snapshot_text = serde_json::to_string(&after).expect("serializes");
    let snapshot_value: Value = serde_json::from_str(&snapshot_text).expect("parses");
    assert_eq!(snapshot_value["version"], json!(2));
    assert_eq!(snapshot_value["config"]["source"]["period_ms"], json!(250));
    assert_eq!(first.config.source.period_ms, Some(100));
}

#[test]
fn state_is_a_read_only_view_of_the_runtime_parts() {
    let parts = StateParts {
        status: Status::InGrace,
        fires: 7,
        remaining_fires: Some(23),
        last_fire_us: Some(900_000),
        next_due_us: Some(1_000_000),
        inflight: 3,
        created_at_us: 100,
        updated_at_us: 950_000,
        version: ConfigVersion::new(4).expect("valid"),
        generation: 2,
        last_error: Some("transport closed".into()),
    };
    let state = TriggerState::from(parts.clone());
    assert_eq!(state.parts(), &parts);
    assert_eq!(state.status(), Status::InGrace);
    assert_eq!(state.fires(), 7);
    assert_eq!(state.remaining_fires(), Some(23));
    assert_eq!(state.last_fire_us(), Some(900_000));
    assert_eq!(state.next_due_us(), Some(1_000_000));
    assert_eq!(state.inflight(), 3);
    assert_eq!(state.created_at_us(), 100);
    assert_eq!(state.updated_at_us(), 950_000);
    assert_eq!(state.version().get(), 4);
    assert_eq!(state.generation(), 2);
    assert_eq!(state.last_error(), Some("transport closed"));

    // The runtime keeps mutating its own parts; the view follows a rebuild.
    let mut live = parts;
    live.fires = 8;
    live.status = Status::Draining;
    assert_eq!(state.fires(), 7);
    assert_eq!(TriggerState::new(live).fires(), 8);

    // The JSON view lists exactly the eleven documented fields.
    let value = serde_json::to_value(&state).expect("serializes");
    let keys: BTreeSet<&str> = value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    let documented: BTreeSet<&str> = STATE_FIELDS.iter().map(|(name, _, _)| *name).collect();
    assert_eq!(keys, documented);
    assert_eq!(documented.len(), 11);
    assert_eq!(value["status"], json!("in_grace"));
    assert_eq!(value["version"], json!(4));

    let default = TriggerState::default();
    assert_eq!(default.status(), Status::Running);
    assert_eq!(default.version(), ConfigVersion::FIRST);
    assert!(!default.status().is_terminal());
    for terminal in [Status::Exhausted, Status::Expired, Status::Revoked] {
        assert!(terminal.is_terminal());
    }
    assert_eq!(Status::ALL.len(), 8);
    let names: Vec<&str> = Status::ALL.iter().map(|s| s.as_str()).collect();
    assert_eq!(
        names,
        [
            "running",
            "paused",
            "pending_grace",
            "in_grace",
            "draining",
            "exhausted",
            "expired",
            "revoked"
        ]
    );
    for status in Status::ALL {
        let text = serde_json::to_value(status).expect("serializes");
        assert_eq!(text, json!(status.as_str()));
    }
}

#[test]
fn a_stored_configuration_is_the_one_that_was_validated() {
    let store = store();
    assert_eq!(validate(store.config()), Ok(()));
    assert_eq!(store.config().as_ref(), &periodic());
}
