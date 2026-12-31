//! Documented `HostConfig::check` validation for the checkpoint/recovery,
//! voice control plane, kernel scheduling/admission, observability and static
//! symbol sections.
//!
//! These assertions use only the public configuration API and synthetic JSON
//! strings. The device, capture change-watch, panel and budget sections are
//! covered by `host_config_validation.rs`.

use hyperreactor_kernel::host::config::{
    CheckpointMode, ConfigError, HostConfig, MIN_ROTATE_BYTES, RecoveryRestartMode,
};
use serde_json::{Value, json};

fn check(text: &str) -> Result<HostConfig, Vec<ConfigError>> {
    HostConfig::check(text, 0).map(|(config, _)| config)
}

fn checked(text: &str) -> HostConfig {
    check(text).unwrap_or_else(|errors| panic!("configuration should pass: {errors:?}"))
}

fn refused(text: &str) -> Vec<ConfigError> {
    match check(text) {
        Ok(_) => panic!("configuration should be refused: {text}"),
        Err(errors) => errors,
    }
}

/// A minimal browser document with `extra` sections merged into the root.
fn document(extra: Value) -> String {
    let mut doc = json!({"device": {"url": "about:blank"}});
    let root = doc.as_object_mut().expect("root object");
    for (key, value) in extra.as_object().expect("extra sections").clone() {
        root.insert(key, value);
    }
    doc.to_string()
}

fn single_symbol(name: &str, code: &str, label: &str, action: Value) -> String {
    document(json!({"symbols": [{
        "name": name,
        "code": code,
        "label": label,
        "action": action
    }]}))
}

#[test]
fn symbol_catalog_entries_check_name_code_label_and_action_together() {
    let accepted = checked(&document(json!({
        "symbols": [
            {"name": "go", "code": "g", "label": "run", "action": {"click": {"x": 1, "y": 2}}},
            {"name": "tab_9", "code": "9", "label": "l".repeat(64), "action": {"click": {"x": 3, "y": 4}}}
        ]
    })));
    assert_eq!(accepted.symbols.len(), 2);
    assert_eq!(accepted.symbols[0].name, "go");
    assert_eq!(accepted.symbols[0].code, "g");
    assert_eq!(accepted.symbols[1].label.len(), 64);

    let click = json!({"click": {"x": 1, "y": 2}});
    let name_error = "a symbol name must be 1–128 bytes without whitespace";
    for name in [String::new(), "a b".to_owned(), "n".repeat(129)] {
        assert_eq!(
            refused(&single_symbol(&name, "g", "run", click.clone())),
            vec![ConfigError::new("symbols[0].name", name_error)]
        );
    }
    assert_eq!(
        refused(&document(json!({
            "symbols": [
                {"name": "go", "code": "g", "label": "run", "action": {"click": {"x": 1, "y": 2}}},
                {"name": "go", "code": "9", "label": "other", "action": {"click": {"x": 1, "y": 2}}}
            ]
        }))),
        vec![ConfigError::new(
            "symbols[1].name",
            "symbol name `go` is declared more than once"
        )]
    );

    let code_error = "a symbol code must be one ASCII letter or digit";
    for code in ["", "xy", "é", "?"] {
        assert_eq!(
            refused(&single_symbol("go", code, "run", click.clone())),
            vec![ConfigError::new("symbols[0].code", code_error)]
        );
    }
    let label_error = "a symbol label is at most 64 bytes without control characters";
    for label in ["l".repeat(65), "bad\nlabel".to_owned()] {
        assert_eq!(
            refused(&single_symbol("go", "g", &label, click.clone())),
            vec![ConfigError::new("symbols[0].label", label_error)]
        );
    }
    let action_error =
        "the action must be a kernel action object such as {\"click\":{\"x\":1,\"y\":2}}";
    assert_eq!(
        refused(&single_symbol("go", "g", "run", json!({"click": "nope"}))),
        vec![ConfigError::new("symbols[0].action", action_error)]
    );

    assert_eq!(
        refused(&single_symbol(
            "bad name",
            "?",
            "bad\nlabel",
            json!({"click": "nope"})
        )),
        vec![
            ConfigError::new("symbols[0].action", action_error),
            ConfigError::new("symbols[0].code", code_error),
            ConfigError::new("symbols[0].label", label_error),
            ConfigError::new("symbols[0].name", name_error),
        ]
    );
}

#[test]
fn voice_control_plane_defaults_and_bounds_match_the_documented_contract() {
    let defaults = checked(&document(json!({})));
    assert!(!defaults.voice.enabled);
    assert_eq!(defaults.voice.channel, "voice");
    assert_eq!(defaults.voice.max_pending, 8);
    assert_eq!(defaults.voice.max_utterance_bytes, 8192);

    let upper = checked(&document(json!({
        "voice": {
            "enabled": true,
            "channel": "é".repeat(64),
            "max_pending": 1024,
            "max_utterance_bytes": 1_048_576
        }
    })));
    assert!(upper.voice.enabled);
    assert_eq!(upper.voice.channel.len(), 128);
    assert_eq!(upper.voice.max_pending, 1024);
    assert_eq!(upper.voice.max_utterance_bytes, 1_048_576);

    let lower = checked(&document(json!({
        "voice": {"enabled": true, "channel": "v", "max_pending": 1, "max_utterance_bytes": 1}
    })));
    assert_eq!(lower.voice.max_pending, 1);
    assert_eq!(lower.voice.max_utterance_bytes, 1);

    let channel_error = "the voice channel must be 1..=128 non-blank bytes";
    for channel in [
        String::new(),
        " \t".to_owned(),
        "c".repeat(129),
        "é".repeat(65),
    ] {
        let errors = refused(&document(json!({"voice": {"channel": channel}})));
        assert_eq!(
            errors,
            vec![ConfigError::new("voice.channel", channel_error)]
        );
    }
    for (pending, expected) in [
        (0usize, "voice.max_pending must be 1..=1024, got 0"),
        (1025, "voice.max_pending must be 1..=1024, got 1025"),
    ] {
        let errors = refused(&document(json!({"voice": {"max_pending": pending}})));
        assert_eq!(
            errors,
            vec![ConfigError::new("voice.max_pending", expected)]
        );
    }
    for (utterance, expected) in [
        (
            0usize,
            "voice.max_utterance_bytes must be 1..=1048576, got 0",
        ),
        (
            1_048_577,
            "voice.max_utterance_bytes must be 1..=1048576, got 1048577",
        ),
    ] {
        let errors = refused(&document(
            json!({"voice": {"max_utterance_bytes": utterance}}),
        ));
        assert_eq!(
            errors,
            vec![ConfigError::new("voice.max_utterance_bytes", expected)]
        );
    }

    assert_eq!(
        refused(&document(json!({
            "voice": {"channel": " ", "max_pending": 0, "max_utterance_bytes": 0}
        }))),
        vec![
            ConfigError::new("voice.channel", channel_error),
            ConfigError::new(
                "voice.max_pending",
                "voice.max_pending must be 1..=1024, got 0"
            ),
            ConfigError::new(
                "voice.max_utterance_bytes",
                "voice.max_utterance_bytes must be 1..=1048576, got 0"
            ),
        ]
    );
    let unknown = refused(&document(json!({"voice": {"bogus": true}})));
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].path, "voice");
    assert!(
        unknown[0].message.contains("unknown field `bogus`"),
        "{unknown:?}"
    );
}

#[test]
fn kernel_slots_and_admission_bounds_are_checked_and_reported_together() {
    let defaults = checked(&document(json!({})));
    assert_eq!(defaults.concurrency.slots, 16);
    assert_eq!(defaults.concurrency.receipt_limit, 1024);
    assert!(defaults.concurrency.admission.is_none());

    let max_slots = checked(&document(json!({"kernel": {"slots": 1024}})));
    assert_eq!(max_slots.concurrency.slots, 1024);
    let min_slots = checked(&document(
        json!({"tools": {"enabled": false}, "kernel": {"slots": 1}}),
    ));
    assert_eq!(min_slots.concurrency.slots, 1);

    assert_eq!(
        refused(&document(
            json!({"tools": {"enabled": false}, "kernel": {"slots": 0}})
        )),
        vec![ConfigError::new(
            "kernel.slots",
            "the slot count must be between 1 and 1024, got 0"
        )]
    );
    assert_eq!(
        refused(&document(json!({"kernel": {"slots": 0}}))),
        vec![
            ConfigError::new(
                "kernel.slots",
                "the slot count must be between 1 and 1024, got 0"
            ),
            ConfigError::new(
                "tools.enabled",
                "the two tool Triggers need at least 3 slots, the kernel has 0"
            ),
        ]
    );
    assert_eq!(
        refused(&document(json!({"kernel": {"slots": 1025}}))),
        vec![ConfigError::new(
            "kernel.slots",
            "the slot count must be between 1 and 1024, got 1025"
        )]
    );
    assert_eq!(
        refused(&document(
            json!({"concurrency": {"slots": 4}, "kernel": {"slots": 8}})
        )),
        vec![ConfigError::new(
            "kernel",
            "`kernel` and `concurrency` name the same section; keep one"
        )]
    );

    checked(&document(json!({"kernel": {"admission": {
        "base_rpm": 1, "hard_rpm": 1, "voice_rpm": 0, "voice_slots": 0, "concurrency": 1
    }}})));
    checked(&document(json!({"kernel": {"admission": {
        "base_rpm": 1, "hard_rpm": 2, "voice_rpm": 1, "voice_slots": 1, "concurrency": 1
    }}})));

    assert_eq!(
        refused(&document(json!({"kernel": {"admission": {"base_rpm": 0}}}))),
        vec![ConfigError::new(
            "kernel.admission.base_rpm",
            "must be at least 1"
        )]
    );
    assert_eq!(
        refused(&document(
            json!({"kernel": {"admission": {"base_rpm": 10, "hard_rpm": 5}}})
        )),
        vec![ConfigError::new(
            "kernel.admission.hard_rpm",
            "hard_rpm 5 is below base_rpm 10"
        )]
    );
    assert_eq!(
        refused(&document(
            json!({"kernel": {"admission": {"concurrency": 0}}})
        )),
        vec![ConfigError::new(
            "kernel.admission.concurrency",
            "must be at least 1"
        )]
    );
    assert_eq!(
        refused(&document(json!({"kernel": {"admission": {
            "base_rpm": 1, "hard_rpm": 1, "concurrency": 1, "voice_rpm": 2, "voice_slots": 1
        }}}))),
        vec![ConfigError::new(
            "kernel.admission.voice_rpm",
            "voice_rpm 2 exceeds base_rpm 1"
        )]
    );
    assert_eq!(
        refused(&document(json!({"kernel": {"admission": {
            "concurrency": 1, "voice_rpm": 1, "voice_slots": 2
        }}}))),
        vec![ConfigError::new(
            "kernel.admission.voice_slots",
            "voice_slots 2 exceeds concurrency 1"
        )]
    );
    let pair = "the voice reservation needs both voice_rpm and voice_slots, or neither";
    for admission in [json!({"voice_rpm": 1}), json!({"voice_slots": 1})] {
        assert_eq!(
            refused(&document(json!({"kernel": {"admission": admission}}))),
            vec![ConfigError::new("kernel.admission.voice_slots", pair)]
        );
    }
    assert_eq!(
        refused(&document(json!({
            "tools": {"enabled": false},
            "kernel": {"slots": 0, "admission": {
                "base_rpm": 10, "hard_rpm": 5, "concurrency": 0, "voice_rpm": 1, "voice_slots": 0
            }}
        }))),
        vec![
            ConfigError::new("kernel.admission.concurrency", "must be at least 1"),
            ConfigError::new(
                "kernel.admission.hard_rpm",
                "hard_rpm 5 is below base_rpm 10"
            ),
            ConfigError::new("kernel.admission.voice_slots", pair),
            ConfigError::new(
                "kernel.slots",
                "the slot count must be between 1 and 1024, got 0"
            ),
        ]
    );
}

#[test]
fn observability_sink_bounds_aliases_and_unknown_fields_match_docs() {
    let defaults = checked(&document(json!({})));
    assert_eq!(defaults.observability.bus_capacity, 4096);
    assert_eq!(defaults.observability.dir, None);
    assert_eq!(defaults.observability.file, "events.jsonl");
    assert_eq!(defaults.observability.jsonl, None);
    assert_eq!(defaults.observability.rotate_bytes, 8 * 1024 * 1024);
    assert_eq!(defaults.observability.max_backups, 4);
    assert_eq!(defaults.observability.latency_samples, 64);

    let tuned = checked(&document(json!({"obs": {
        "dir": "logs", "file": "run.jsonl", "rotate_bytes": MIN_ROTATE_BYTES
    }})));
    assert_eq!(tuned.observability.dir.as_deref(), Some("logs"));
    assert_eq!(tuned.observability.file, "run.jsonl");
    assert_eq!(tuned.observability.rotate_bytes, MIN_ROTATE_BYTES);

    let alias = checked(&document(
        json!({"observability": {"jsonl": "direct.jsonl"}}),
    ));
    assert_eq!(alias.observability.jsonl.as_deref(), Some("direct.jsonl"));
    assert_eq!(alias.observability.dir, None);

    assert_eq!(
        refused(&document(
            json!({"obs": {"dir": "logs", "jsonl": "direct.jsonl"}})
        )),
        vec![ConfigError::new(
            "obs.jsonl",
            "give either `jsonl` or `dir`, not both"
        )]
    );
    for size in [0u64, MIN_ROTATE_BYTES - 1] {
        assert_eq!(
            refused(&document(json!({"obs": {"rotate_bytes": size}}))),
            vec![ConfigError::new(
                "obs.rotate_bytes",
                "the rotation size must be at least 4096 bytes"
            )]
        );
    }
    for file in ["", "a/b", "a\\b", "C:events.jsonl", ".", ".."] {
        assert_eq!(
            refused(&document(json!({"obs": {"file": file}}))),
            vec![ConfigError::new(
                "obs.file",
                "the file name must be a plain name inside `obs.dir`"
            )]
        );
    }
    assert_eq!(
        refused(&document(json!({"obs": {"bogus": 1}}))),
        vec![ConfigError::new("obs.bogus", "unknown field")]
    );
    assert_eq!(
        refused(&document(
            json!({"obs": {"bus_capacity": 8}, "observability": {"bus_capacity": 16}})
        )),
        vec![ConfigError::new(
            "obs",
            "`obs` and `observability` name the same section; keep one"
        )]
    );
}

#[test]
fn recovery_policy_and_unknown_checkpoint_modes_are_refused() {
    let paused = checked(&document(json!({"recovery": {"on_restart": "pause"}})));
    assert_eq!(paused.recovery.on_restart, RecoveryRestartMode::Pause);
    assert_eq!(paused.checkpoint.mode, CheckpointMode::Off);
    assert_eq!(
        refused(&document(
            json!({"recovery": {"on_restart": "resume_rebased"}})
        )),
        vec![ConfigError::new(
            "recovery.on_restart",
            "recovery.on_restart=resume_rebased is not implemented in checkpoint schema v1; use pause"
        )]
    );
    let errors = refused(&document(json!({"recovery": {"on_restart": "restart"}})));
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].path, "recovery");
    assert!(
        errors[0].message.contains("unknown variant") && errors[0].message.contains("restart"),
        "{errors:?}"
    );
    for (section, expected) in [
        (json!({"checkpoint": {"mode": "memory"}}), "off"),
        (json!({"checkpoint": {"fsync": "HALF"}}), "FULL"),
    ] {
        let errors = refused(&document(section));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].path, "checkpoint");
        assert!(
            errors[0].message.contains("unknown variant") && errors[0].message.contains(expected),
            "{errors:?}"
        );
    }
    let full = checked(&document(json!({"checkpoint": {"fsync": "FULL"}})));
    assert_eq!(full.checkpoint.mode, CheckpointMode::Off);
}

#[cfg(feature = "sqlite")]
#[test]
fn durable_checkpoint_requires_a_distinct_path_inside_a_durable_archive() {
    let valid = checked(&document(json!({
        "archive": {"mode": "durable", "path": "run.sqlite"},
        "checkpoint": {"mode": "durable", "path": "state.json", "fsync": "FULL"},
        "recovery": {"on_restart": "pause"}
    })));
    assert_eq!(valid.checkpoint.mode, CheckpointMode::Durable);
    assert_eq!(valid.checkpoint.path.as_deref(), Some("state.json"));
    assert_eq!(valid.archive.path.as_deref(), Some("run.sqlite"));

    let path_only_archive = checked(&document(json!({
        "archive": {"path": "run.sqlite"},
        "checkpoint": {"mode": "durable", "path": "state.json"}
    })));
    assert_eq!(path_only_archive.checkpoint.mode, CheckpointMode::Durable);
    assert!(path_only_archive.archive.mode.is_none());

    let off_with_path = checked(&document(json!({"checkpoint": {"path": "state.json"}})));
    assert_eq!(off_with_path.checkpoint.mode, CheckpointMode::Off);
    assert_eq!(off_with_path.checkpoint.path.as_deref(), Some("state.json"));

    let required = "checkpoint.path is required when checkpoint.mode=durable";
    for checkpoint in [
        json!({"mode": "durable"}),
        json!({"mode": "durable", "path": "   "}),
    ] {
        assert_eq!(
            refused(&document(json!({
                "archive": {"mode": "durable", "path": "run.sqlite"},
                "checkpoint": checkpoint
            }))),
            vec![ConfigError::new("checkpoint.path", required)]
        );
    }

    let needs_durable_archive = "checkpoint.mode=durable requires archive.path with durable archive mode so committed context nodes survive with the checkpoint";
    for doc in [
        json!({"checkpoint": {"mode": "durable", "path": "state.json"}}),
        json!({"archive": {"mode": "ephemeral"}, "checkpoint": {"mode": "durable", "path": "state.json"}}),
    ] {
        assert_eq!(
            refused(&document(doc)),
            vec![ConfigError::new("checkpoint.mode", needs_durable_archive)]
        );
    }
    assert_eq!(
        refused(&document(json!({
            "archive": {"mode": "durable"},
            "checkpoint": {"mode": "durable", "path": "state.json"}
        }))),
        vec![
            ConfigError::new("archive.mode", "`durable` requires archive.path"),
            ConfigError::new("checkpoint.mode", needs_durable_archive),
        ]
    );

    let distinct = "checkpoint.path must not be the archive.path file";
    for (archive, checkpoint) in [
        ("run.sqlite", "run.sqlite"),
        ("run.sqlite", " run.sqlite "),
        ("run.sqlite", "RUN.SQLITE"),
    ] {
        assert_eq!(
            refused(&document(json!({
                "archive": {"mode": "durable", "path": archive},
                "checkpoint": {"mode": "durable", "path": checkpoint}
            }))),
            vec![ConfigError::new("checkpoint.path", distinct)]
        );
    }
}
