//! Bounds and exact diagnostics for the `triggers` array and its host fields,
//! exercised through the public `HostConfig::check` entry point.

use hyperreactor_kernel::content_class::ContentClass;
use hyperreactor_kernel::contract::config::{Effort, Ring as ContractRing, RpmClass, TargetKind};
use hyperreactor_kernel::host::config::{ConfigError, ExecutionMode, HostConfig, Resolved};
use hyperreactor_kernel::{Rights, Ring};
use serde_json::{Value, json};

fn script_doc(triggers: Value) -> Value {
    json!({
        "device": {"url": "about:blank"},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": triggers
    })
}

fn llm_trigger() -> Value {
    json!({
        "source": {"kind": "once", "at_ms": 0},
        "limits": {"max_fires": 1},
        "target": {"kind": "llm"}
    })
}

fn check(doc: &Value) -> Result<Resolved, Vec<ConfigError>> {
    match HostConfig::check(&doc.to_string(), 0) {
        Ok((_, resolved)) => Ok(resolved),
        Err(errors) => Err(errors),
    }
}

fn accepted(doc: &Value) -> Resolved {
    match check(doc) {
        Ok(resolved) => resolved,
        Err(errors) => panic!("expected a valid configuration, got {errors:?}"),
    }
}

fn refused(doc: &Value) -> Vec<ConfigError> {
    match check(doc) {
        Ok(_) => panic!("expected the configuration to be refused"),
        Err(errors) => errors,
    }
}

fn err(path: &str, message: impl Into<String>) -> ConfigError {
    ConfigError::new(path, message)
}

#[test]
fn trigger_entries_and_host_fields_pin_objects_content_classes_and_planned_shape() {
    let resolved = accepted(&json!({
        "device": {"url": "about:blank"},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [{
            "slot": 2,
            "identity": {"id": ""},
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "llm"}
        }]
    }));
    assert_eq!(resolved.triggers.len(), 1);
    let trigger = &resolved.triggers[0];
    assert_eq!(trigger.index, 0);
    assert_eq!(trigger.slot, 2);
    assert_eq!(trigger.id, "T3");
    assert_eq!(trigger.ring, Ring::Reactor);
    assert_eq!(
        trigger.rights,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT
    );
    assert!(!trigger.managed);
    assert!(!trigger.management);
    assert_eq!(trigger.execution, ExecutionMode::Normal);
    assert_eq!(trigger.clearance, 0);
    assert_eq!(trigger.content_classes, ContentClass::NONE);
    assert!(trigger.grants.is_empty());
    assert_eq!(trigger.config.identity.id, "");
    assert_eq!(trigger.config.identity.ring, ContractRing::Reactor);
    assert_eq!(trigger.config.identity.owner, "");
    assert_eq!(trigger.config.context.anchor, "base");

    let resolved = accepted(&json!({
        "device": {"url": "about:blank"},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [{
            "ring": "supervisor",
            "rights": ["fire", "renew"],
            "owner": "ops",
            "anchor": "self",
            "clearance": 7,
            "content_classes": ["security", "privacy", "health"],
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "llm"}
        }]
    }));
    let trigger = &resolved.triggers[0];
    assert_eq!(trigger.slot, 0);
    assert_eq!(trigger.id, "T1");
    assert_eq!(trigger.ring, Ring::Supervisor);
    assert_eq!(trigger.config.identity.ring, ContractRing::Supervisor);
    assert_eq!(trigger.config.identity.owner, "ops");
    assert_eq!(trigger.config.context.anchor, "self");
    assert_eq!(trigger.rights, Rights::FIRE | Rights::RENEW);
    assert_eq!(trigger.clearance, 7);
    assert_eq!(
        trigger.content_classes,
        ContentClass::SECURITY | ContentClass::PRIVACY | ContentClass::HEALTH
    );

    let refused_doc = refused(&json!({
        "device": {"url": "about:blank"},
        "triggers": [null, 1, "x", true, []]
    }));
    assert_eq!(
        refused_doc,
        vec![
            err("triggers[0]", "a trigger entry must be an object, got null"),
            err(
                "triggers[1]",
                "a trigger entry must be an object, got a number"
            ),
            err(
                "triggers[2]",
                "a trigger entry must be an object, got a string"
            ),
            err(
                "triggers[3]",
                "a trigger entry must be an object, got a boolean"
            ),
            err(
                "triggers[4]",
                "a trigger entry must be an object, got an array"
            ),
        ]
    );

    for (host, expected) in [
        (
            json!({"slot": "zero"}),
            r#"host fields: invalid type: string "zero", expected usize"#,
        ),
        (
            json!({"rights": "fire"}),
            r#"host fields: invalid type: string "fire", expected a sequence"#,
        ),
        (
            json!({"management": "yes"}),
            r#"host fields: invalid type: string "yes", expected a boolean"#,
        ),
        (
            json!({"ring": "boss"}),
            "host fields: unknown variant `boss`, expected one of `system`, `supervisor`, `reactor`",
        ),
        (
            json!({"execution": "strict"}),
            "host fields: unknown variant `strict`, expected one of `normal`, `macro_only`, `macro_selector`",
        ),
        (
            json!({"content_classes": "security"}),
            r#"host fields: invalid type: string "security", expected a sequence"#,
        ),
        (
            json!({"clearance": 300}),
            r#"host fields: invalid value: integer `300`, expected u8"#,
        ),
    ] {
        let mut trigger = llm_trigger();
        for (key, value) in host.as_object().expect("host fields are an object") {
            trigger
                .as_object_mut()
                .expect("a trigger is an object")
                .insert(key.clone(), value.clone());
        }
        assert_eq!(
            refused(&script_doc(json!([trigger]))),
            vec![err("triggers[0]", expected)],
            "{host}"
        );
    }

    let mut trigger = llm_trigger();
    trigger["content_classes"] = json!(["security", "Bogus", "privacy", "bogus"]);
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![
            err(
                "triggers[0].content_classes[1]",
                "unknown content class `Bogus`; use `security`, `privacy` or `health`",
            ),
            err(
                "triggers[0].content_classes[3]",
                "unknown content class `bogus`; use `security`, `privacy` or `health`",
            ),
        ]
    );

    let mut trigger = llm_trigger();
    trigger["zeta"] = json!(1);
    trigger["alpha"] = json!(1);
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![
            err("triggers[0].alpha", "unknown field"),
            err("triggers[0].zeta", "unknown field")
        ]
    );
}

#[test]
fn trigger_slots_and_rights_pin_reservations_and_permission_errors() {
    let mut doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"slots": 4},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [llm_trigger()]
    });
    doc["triggers"][0]["slot"] = json!(4);
    assert_eq!(
        refused(&doc),
        vec![err("triggers[0].slot", "slot 4 is outside the 4 slots")]
    );
    doc["triggers"][0]["slot"] = json!(2);
    assert_eq!(
        refused(&doc),
        vec![err("triggers[0].slot", "slot 2 is taken by a tool Trigger")]
    );
    doc["triggers"][0]["slot"] = json!(3);
    assert_eq!(
        refused(&doc),
        vec![err("triggers[0].slot", "slot 3 is taken by a tool Trigger")]
    );

    let mut doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"slots": 4},
        "tools": {"any_slot": 0, "track_slot": 3},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [llm_trigger()]
    });
    doc["triggers"][0]["slot"] = json!(0);
    assert_eq!(
        refused(&doc),
        vec![err("triggers[0].slot", "slot 0 is taken by a tool Trigger")]
    );

    let mut doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"slots": 4},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [llm_trigger(), llm_trigger()]
    });
    doc["triggers"][0]["slot"] = json!(1);
    doc["triggers"][1]["slot"] = json!(1);
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[1].slot",
            "slot 1 is taken by another trigger"
        )]
    );

    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"slots": 2},
        "tools": {"enabled": false},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [llm_trigger(), llm_trigger(), llm_trigger()]
    });
    assert_eq!(
        refused(&doc),
        vec![err("triggers[2]", "no free slot: the kernel has 2 slots")]
    );

    let mut trigger = llm_trigger();
    trigger["rights"] = json!(["fire", "fire", "fly", "fire"]);
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![
            err("triggers[0].rights[1]", "duplicate right `fire`"),
            err(
                "triggers[0].rights[2]",
                "unknown right `fly`; known rights are fire, hid, tts, hud, virtual, commit, revoke, renew, condition, message, frequency, capture, view, inference, signal, run, delegate_frame",
            ),
            err("triggers[0].rights[3]", "duplicate right `fire`"),
        ]
    );

    let mut trigger = llm_trigger();
    trigger["rights"] = json!([]);
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err("triggers[0].rights", "a Trigger needs `fire`")]
    );

    let macro_trigger = |rights: Option<Value>| {
        let mut trigger = json!({
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "macro", "macro": {"id": 7, "version": 1}}
        });
        if let Some(rights) = rights {
            trigger["rights"] = rights;
        }
        trigger
    };
    let empty_rights = script_doc(json!([macro_trigger(Some(json!([])))]));
    assert_eq!(
        refused(&empty_rights),
        vec![
            err("triggers[0].rights", "a Trigger needs `fire`"),
            err(
                "triggers[0].rights",
                "a program or macro target needs `run`"
            ),
        ]
    );
    let fire_only = script_doc(json!([macro_trigger(Some(json!(["fire"])))]));
    assert_eq!(
        refused(&fire_only),
        vec![err(
            "triggers[0].rights",
            "a program or macro target needs `run`"
        )]
    );
    let resolved = accepted(&script_doc(json!([macro_trigger(None)])));
    assert_eq!(
        resolved.triggers[0].rights,
        Rights::FIRE | Rights::RENEW | Rights::COMMIT | Rights::RUN
    );

    let builtin_trigger = |rights: Option<Value>| {
        let mut trigger = json!({
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "program", "program": {"id": u64::MAX, "function": "capture"}}
        });
        if let Some(rights) = rights {
            trigger["rights"] = rights;
        }
        trigger
    };
    assert_eq!(
        refused(&script_doc(json!([builtin_trigger(None)]))),
        vec![err(
            "triggers[0].rights",
            "the Kernel Program entry `capture` needs the right it names",
        )]
    );
    let builtin_doc = script_doc(json!([builtin_trigger(Some(json!([
        "fire", "run", "view"
    ])))]));
    let resolved = accepted(&builtin_doc);
    assert_eq!(
        resolved.triggers[0].rights,
        Rights::FIRE | Rights::RUN | Rights::VIEW
    );
}

#[test]
fn trigger_identity_anchors_and_grants_pin_exact_validation_errors() {
    let mut trigger = llm_trigger();
    trigger["identity"] = json!({"id": "T9"});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].identity.id",
            "the instance id is assigned at registration; leave it out",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["ring"] = json!("system");
    trigger["identity"] = json!({"ring": "reactor"});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].ring",
            "the host field `ring` and `identity.ring` disagree; keep one",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["identity"] = json!({"ring": "system"});
    let resolved = accepted(&script_doc(json!([trigger])));
    assert_eq!(resolved.triggers[0].ring, Ring::System);
    assert_eq!(
        resolved.triggers[0].config.identity.ring,
        ContractRing::System
    );

    let mut trigger = llm_trigger();
    trigger["owner"] = json!("ops");
    trigger["identity"] = json!({"owner": "dev"});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].owner",
            "the host field `owner` and `identity.owner` disagree; keep one",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["anchor"] = json!("self");
    trigger["context"] = json!({"anchor": "base"});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].anchor",
            "the host field `anchor` and `context.anchor` disagree; keep one",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["anchor"] = json!("T2");
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].anchor",
            "anchor `T2` names no Trigger this configuration registers",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["anchor"] = json!("T1.2");
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].anchor",
            "anchor `T1.2` names no Trigger this configuration registers",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["anchor"] = json!("C12");
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].anchor",
            "anchor `C12` cannot be resolved: this host keeps no checkpoint or node directory",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["anchor"] = json!("T1");
    let resolved = accepted(&script_doc(json!([trigger])));
    assert_eq!(resolved.triggers[0].config.context.anchor, "T1");

    let mut trigger = llm_trigger();
    trigger["root_grants"] = json!([
        {"holder": "nobody", "target": "T9", "right": "read"},
        {"holder": "self", "target": "T9", "right": "read"}
    ]);
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![
            err(
                "triggers[0].root_grants[0].holder",
                "`nobody` names no Trigger this configuration registers",
            ),
            err(
                "triggers[0].root_grants[0].target",
                "`T9` names no Trigger this configuration registers",
            ),
            err(
                "triggers[0].root_grants[1].target",
                "`T9` names no Trigger this configuration registers",
            ),
        ]
    );

    let mut trigger = llm_trigger();
    trigger["root_grants"] = json!([{"holder": "self", "target": "self", "right": " macro "}]);
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].root_grants[0].right",
            "unknown permission `macro`; use a contract verb such as `read`, `fire` or `new`, optionally with a field prefix",
        )]
    );

    let mut a = llm_trigger();
    a["ring"] = json!("reactor");
    a["root_grants"] =
        json!([{"holder": "T1", "target": "T2", "right": "read", "level": "manage"}]);
    let mut b = llm_trigger();
    b["ring"] = json!("supervisor");
    assert_eq!(
        refused(&script_doc(json!([a, b]))),
        vec![err(
            "triggers[0].root_grants[0].holder",
            "Ring reactor may not manage Ring supervisor: the holder's Ring must be at least as high as the target's",
        )]
    );

    let mut a = llm_trigger();
    a["ring"] = json!("supervisor");
    a["root_grants"] = json!([
        {"holder": "T1", "target": "T2", "right": "get"},
        {"holder": "self", "target": "self", "right": "write:source.period_ms", "level": "manage_manage"},
        {"holder": "self", "target": "self", "right": "pause"}
    ]);
    let mut b = llm_trigger();
    b["ring"] = json!("reactor");
    let resolved = accepted(&script_doc(json!([a, b])));
    assert_eq!(resolved.triggers.len(), 2);
    assert_eq!(resolved.triggers[0].id, "T1");
    assert_eq!(resolved.triggers[1].id, "T2");
    let grants = &resolved.triggers[0].grants;
    assert_eq!(grants.len(), 3);
    assert_eq!(
        (
            grants[0].holder.as_str(),
            grants[0].target.as_str(),
            grants[0].op.as_str()
        ),
        ("T1", "T2", "get")
    );
    assert_eq!(
        (
            grants[1].holder.as_str(),
            grants[1].target.as_str(),
            grants[1].op.as_str()
        ),
        ("T1", "T1", "@@write:source.period_ms")
    );
    assert_eq!(
        (
            grants[2].holder.as_str(),
            grants[2].target.as_str(),
            grants[2].op.as_str()
        ),
        ("T1", "T1", "pause")
    );
}

#[test]
fn model_inference_management_and_execution_tiers_pin_exact_rules() {
    let doc = json!({
        "device": {"url": "about:blank"},
        "triggers": [llm_trigger()]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].target.kind",
            "the target is the model but `model` is null; configure a model or target a program",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["inference"] = json!({"model": "other", "provider": "elsewhere"});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![
            err(
                "triggers[0].inference.model",
                "`other` is not the configured model `scripted`",
            ),
            err(
                "triggers[0].inference.provider",
                "`elsewhere` is not the configured provider `scripted`",
            ),
        ]
    );

    let mut model = json!({
        "kind": "http",
        "provider": "opendesign-amr",
        "model": "minimax-m4",
        "key_env": "HRT_KEY",
        "effort": "high"
    });
    let doc = json!({
        "device": {"url": "about:blank"},
        "model": model.clone(),
        "triggers": [llm_trigger()]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].inference.protocol",
            "functions needs tool forwarding for this menu; use compact/symbols or enable model.send_tools on a compatible endpoint",
        )]
    );

    let mut compact = llm_trigger();
    compact["inference"] = json!({"protocol": "compact"});
    let compact_doc = json!({
        "device": {"url": "about:blank"},
        "model": model.clone(),
        "triggers": [compact]
    });
    let resolved = accepted(&compact_doc);
    assert_eq!(resolved.triggers[0].config.inference.effort, Effort::High);

    model["send_tools"] = json!(true);
    let mut explicit = llm_trigger();
    explicit["inference"] = json!({"effort": "none"});
    let explicit_doc = json!({
        "device": {"url": "about:blank"},
        "model": model.clone(),
        "triggers": [explicit]
    });
    assert_eq!(
        refused(&explicit_doc),
        vec![err(
            "triggers[0].inference.effort",
            "effort `none` is not allowed for model `minimax-m4` (allowed: low, medium, high, xhigh, max); set `inference.effort` or `model.effort`",
        )]
    );

    let forwarding_doc = json!({
        "device": {"url": "about:blank"},
        "model": model,
        "triggers": [llm_trigger()]
    });
    let resolved = accepted(&forwarding_doc);
    assert_eq!(resolved.triggers[0].config.inference.effort, Effort::High);

    let mut doc = json!({
        "device": {"url": "about:blank"},
        "model": {"kind": "script", "path": "script.json"},
        "budget": {"model": {"max_output": 50}},
        "triggers": [{
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "llm"},
            "inference": {"max_output": 51}
        }]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].inference.max_output",
            "51 exceeds the model limit 50"
        )]
    );
    doc["triggers"][0]["inference"]["max_output"] = json!(50);
    let resolved = accepted(&doc);
    assert_eq!(resolved.triggers[0].config.inference.max_output, Some(50));

    let manager = json!({
        "ring": "supervisor",
        "management": true,
        "source": {"kind": "once", "at_ms": 0},
        "limits": {"max_fires": 1},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"}
    });
    let resolved = accepted(&script_doc(json!([manager.clone()])));
    assert!(resolved.triggers[0].management);
    assert_eq!(resolved.triggers[0].ring, Ring::Supervisor);

    let mut reactor = manager.clone();
    reactor["ring"] = json!("reactor");
    assert_eq!(
        refused(&script_doc(json!([reactor]))),
        vec![err(
            "triggers[0].management",
            "the complete management grammar is only available to a Ring 1 (`supervisor`) Trigger; Ring 0 already has it and Ring 2 only renews",
        )]
    );

    let mut macro_target = manager.clone();
    macro_target["target"] = json!({"kind": "macro", "macro": {"id": 7, "version": 1}});
    assert_eq!(
        refused(&script_doc(json!([macro_target]))),
        vec![err(
            "triggers[0].management",
            "the management grammar needs a model round: `target.kind` must be `llm`",
        )]
    );

    let mut compact = manager.clone();
    compact["inference"] = json!({"protocol": "compact"});
    assert_eq!(
        refused(&script_doc(json!([compact]))),
        vec![err(
            "triggers[0].management",
            r#"the management grammar needs `inference.protocol: "functions"` so the `tg` tool is offered"#
        )]
    );

    let mut no_core = manager.clone();
    no_core["input"] = json!({"tools": {"core": false}});
    assert_eq!(
        refused(&script_doc(json!([no_core]))),
        vec![err(
            "triggers[0].management",
            "the management grammar needs `input.tools.core: true` so the `tg` tool is offered",
        )]
    );

    let pure = json!({
        "ring": "reactor",
        "execution": "macro_only",
        "source": {"kind": "external", "external": {"channel": "r2"}},
        "limits": {"max_fires": 5, "expires_at_us": 9000000},
        "target": {"kind": "llm"},
        "inference": {"protocol": "symbols"},
        "input": {
            "blocks": [{"kind": "text", "text": "only macros"}],
            "tools": {"core": false, "tail": []}
        },
        "output": {"actions": ["click"], "macros": ["T2.A"], "free_text": false}
    });
    let resolved = accepted(&script_doc(json!([pure.clone()])));
    assert_eq!(resolved.triggers[0].execution, ExecutionMode::MacroOnly);

    let mut supervisor = pure.clone();
    supervisor["ring"] = json!("supervisor");
    assert_eq!(
        refused(&script_doc(json!([supervisor]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier is only available to a Ring 2 (`reactor`) Trigger",
        )]
    );

    let mut macro_target = pure.clone();
    macro_target["target"] = json!({"kind": "macro", "macro": {"id": 7, "version": 1}});
    assert_eq!(
        refused(&script_doc(json!([macro_target]))),
        vec![
            err(
                "triggers[0].execution",
                "the pure-macro execution tier needs a model round: `target.kind` must be `llm`",
            ),
            err(
                "triggers[0].inference.protocol",
                "inference settings only apply to a model target (inference.llm_only)",
            ),
        ]
    );

    let mut functions = pure.clone();
    functions["inference"] = json!({"protocol": "functions"});
    assert_eq!(
        refused(&script_doc(json!([functions]))),
        vec![err(
            "triggers[0].execution",
            r#"the pure-macro execution tier needs `inference.protocol: "symbols"`: a Symbols round has no function tools and no tg"#
        )]
    );

    let mut core = pure.clone();
    core["input"]["tools"]["core"] = json!(true);
    assert_eq!(
        refused(&script_doc(json!([core]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier requires `input.tools.core: false`",
        )]
    );

    let mut tail = pure.clone();
    tail["input"]["tools"]["tail"] = json!(["click"]);
    assert_eq!(
        refused(&script_doc(json!([tail]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier requires an empty `input.tools.tail`",
        )]
    );

    let mut tools_block = pure.clone();
    tools_block["input"]["blocks"] = json!([
        {"kind": "text", "text": "only macros"},
        {"kind": "tools", "params": {"names": ["tap"]}}
    ]);
    assert_eq!(
        refused(&script_doc(json!([tools_block]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier forbids enabled `tools` input blocks: static symbols are not macro actions",
        )]
    );

    let mut free_text = pure.clone();
    free_text["output"]["free_text"] = json!(true);
    assert_eq!(
        refused(&script_doc(json!([free_text]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier requires `output.free_text: false`",
        )]
    );

    let mut empty_macros = pure.clone();
    empty_macros["output"]["macros"] = json!([]);
    assert_eq!(
        refused(&script_doc(json!([empty_macros]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier requires a non-empty `output.macros` allowlist of the macros it may run",
        )]
    );

    let selector = json!({
        "ring": "reactor",
        "execution": "macro_selector",
        "source": {"kind": "external", "external": {"channel": "r2"}},
        "limits": {"max_fires": 5, "expires_at_us": 9000000},
        "target": {"kind": "llm"},
        "inference": {"protocol": "functions"},
        "input": {
            "blocks": [{"kind": "text", "text": "only macros"}],
            "tools": {"core": false, "tail": []}
        },
        "output": {"actions": ["click"], "macros": ["fast"], "free_text": false}
    });
    let resolved = accepted(&script_doc(json!([selector.clone()])));
    assert_eq!(resolved.triggers[0].execution, ExecutionMode::MacroSelector);

    let mut selector_supervisor = selector.clone();
    selector_supervisor["ring"] = json!("supervisor");
    assert_eq!(
        refused(&script_doc(json!([selector_supervisor]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier is only available to a Ring 2 (`reactor`) Trigger",
        )]
    );

    let mut selector_symbols = selector.clone();
    selector_symbols["inference"] = json!({"protocol": "symbols"});
    assert_eq!(
        refused(&script_doc(json!([selector_symbols]))),
        vec![err(
            "triggers[0].execution",
            r#"the macro_selector tier needs `inference.protocol: "functions"`: its only tool is `run`"#
        )]
    );

    let mut selector_empty = selector.clone();
    selector_empty["output"]["macros"] = json!([]);
    assert_eq!(
        refused(&script_doc(json!([selector_empty]))),
        vec![err(
            "triggers[0].execution",
            "the pure-macro execution tier requires a non-empty `output.macros` allowlist of the macros it may run",
        )]
    );
}

#[test]
fn budget_program_targets_and_block_sources_pin_admission_and_program_errors() {
    let voice = || {
        json!({
            "source": {"kind": "external", "external": {"channel": "r2"}},
            "limits": {"max_fires": 5, "budget": {"rpm_class": "voice"}},
            "target": {"kind": "llm"}
        })
    };
    assert_eq!(
        refused(&script_doc(json!([voice()]))),
        vec![err(
            "triggers[0].limits.budget",
            "the budget fields need kernel.admission: this host has no model quota to reserve or raise",
        )]
    );

    let burst = |count: u32, ttl: Option<u64>| {
        let mut value = json!({
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1, "budget": {"burst": count}},
            "target": {"kind": "llm"}
        });
        if let Some(ttl) = ttl {
            value["limits"]["budget"]["burst_ttl_ms"] = json!(ttl);
        }
        value
    };
    assert_eq!(
        refused(&script_doc(json!([burst(5, None)]))),
        vec![err(
            "triggers[0].limits.budget",
            "the budget fields need kernel.admission: this host has no model quota to reserve or raise",
        )]
    );

    let admission = json!({"base_rpm": 60, "hard_rpm": 90});
    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"admission": admission.clone()},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [voice()]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].limits.budget.rpm_class",
            "rpm_class=voice needs kernel.admission.voice_slots and voice_rpm above zero",
        )]
    );

    let voice_admission = json!({
        "base_rpm": 60,
        "hard_rpm": 90,
        "voice_rpm": 10,
        "voice_slots": 1
    });
    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"admission": voice_admission.clone()},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [voice()]
    });
    let resolved = accepted(&doc);
    assert_eq!(
        resolved.triggers[0].config.limits.budget.rpm_class,
        RpmClass::Voice
    );

    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"admission": voice_admission},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [voice(), voice()]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[1].limits.budget.rpm_class",
            "only one Trigger may own the reserved voice lane; `triggers[0]` already declares rpm_class=voice",
        )]
    );

    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"admission": admission.clone()},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [burst(31, None)]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].limits.budget.burst",
            "burst exceeds kernel.admission.hard_rpm - base_rpm",
        )]
    );

    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"admission": admission.clone()},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [burst(30, Some(500))]
    });
    let resolved = accepted(&doc);
    assert_eq!(resolved.triggers[0].config.limits.budget.burst, Some(30));
    assert_eq!(
        resolved.triggers[0].config.limits.budget.burst_ttl_ms,
        Some(500)
    );

    let doc = json!({
        "device": {"url": "about:blank"},
        "kernel": {"admission": admission},
        "model": {"kind": "script", "path": "script.json"},
        "triggers": [burst(5, None), burst(5, None)]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[1].limits.budget.burst",
            "only one Trigger may hold the temporary raise; `triggers[0]` already declares limits.budget.burst",
        )]
    );

    let program = |id: u64, function: &str| {
        json!({
            "source": {"kind": "once", "at_ms": 0},
            "limits": {"max_fires": 1},
            "target": {"kind": "program", "program": {"id": id, "function": function}}
        })
    };
    let doc = json!({
        "device": {"url": "about:blank"},
        "triggers": [program(7, "work")]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].target.program.id",
            "program 7 is not installed by this host (installed: 18446744073709551615)",
        )]
    );

    let doc = json!({
        "device": {"url": "about:blank"},
        "programs": {"trusted": ["any_click"]},
        "triggers": [program(1u64 << 62, "tap")]
    });
    assert_eq!(
        refused(&doc),
        vec![err(
            "triggers[0].target.program.function",
            "the tool program 4611686018427387904 exports only `click`",
        )]
    );
    let doc = json!({
        "device": {"url": "about:blank"},
        "programs": {"trusted": ["any_click"]},
        "triggers": [program(1u64 << 62, "click")]
    });
    let resolved = accepted(&doc);
    assert!(!resolved.triggers[0].managed);

    let doc = json!({
        "device": {"url": "about:blank"},
        "programs": {
            "managed": {
                "id_base": 100,
                "submissions": [{"source": "a.rs", "language": "rust", "trust": "trusted"}]
            }
        },
        "triggers": [program(100, "work")]
    });
    let resolved = accepted(&doc);
    assert!(resolved.triggers[0].managed);
    assert_eq!(resolved.triggers[0].config.target.kind, TargetKind::Program);

    let mut trigger = llm_trigger();
    trigger["input"] = json!({"blocks": [{"kind": "program", "source": "program:7.work"}]});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![err(
            "triggers[0].input.blocks[0].source",
            "program 7 is not installed by this host (installed: 18446744073709551615)",
        )]
    );

    let mut trigger = llm_trigger();
    trigger["input"] = json!({"blocks": [{"kind": "program", "source": "program:7"}]});
    assert_eq!(
        refused(&script_doc(json!([trigger]))),
        vec![
            err(
                "triggers[0].input.blocks[0].source",
                "expected feed:<id>, program:<id>.<name>, sql:<name>, receipts or signal (input.blocks.source.syntax)",
            ),
            err(
                "triggers[0].input.blocks[0].source",
                "expected `program:<id>.<name>`",
            ),
        ]
    );

    let mut trigger = llm_trigger();
    trigger["input"] =
        json!({"blocks": [{"kind": "program", "source": format!("program:{}.capture", u64::MAX)}]});
    let resolved = accepted(&script_doc(json!([trigger])));
    assert_eq!(resolved.triggers.len(), 1);
}
