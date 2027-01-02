//! The `tg` grammar: every command, malformed input, Ring exposure, the
//! lexer and the generated documentation.

use hyperreactor_kernel::contract::config::Ring;
use hyperreactor_kernel::contract::docgen::render;
use hyperreactor_kernel::contract::perm::{Level, Right, Verb};
use hyperreactor_kernel::contract::tg::{
    Anchor, COMMANDS, ErrorCode, Exposure, MAX_LINE_LEN, MAX_MESSAGE_LEN, Op, StopScope, TgCommand,
    TgError, parse, trigger_id,
};
use serde_json::json;

#[path = "test_helpers/path.rs"]
mod test_path;

use test_path::path;

const DOC_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/CONTRACT.md");

fn full() -> Exposure {
    Exposure::complete(Ring::System)
}

fn parse_code(line: &str) -> ErrorCode {
    parse(line, full()).expect_err("must be refused").code()
}

/// Every command of the grammar with one positive example.
fn positive_cases() -> Vec<(&'static str, TgCommand)> {
    vec![
        ("+", TgCommand::Renew { target: None }),
        ("T1+", TgCommand::Renew { target: Some("T1".into()) }),
        ("T12.3+", TgCommand::Renew { target: Some("T12.3".into()) }),
        ("renew T1", TgCommand::Renew { target: Some("T1".into()) }),
        ("list", TgCommand::List),
        ("get T2", TgCommand::Get { target: "T2".into(), path: None }),
        (
            "get T2 source.period_ms",
            TgCommand::Get { target: "T2".into(), path: Some(path("source.period_ms")) },
        ),
        (
            "get T1.2 input.blocks[0].text",
            TgCommand::Get { target: "T1.2".into(), path: Some(path("input.blocks[0].text")) },
        ),
        (
            "get T2 input.blocks",
            TgCommand::Get { target: "T2".into(), path: Some(path("input.blocks")) },
        ),
        (
            "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":100}}",
            TgCommand::New {
                anchor: Anchor::Base,
                patch: json!({"source": {"kind": "periodic", "period_ms": 100}}),
            },
        ),
        (
            "new self {\"limits\":{\"max_fires\":5}}",
            TgCommand::New {
                anchor: Anchor::SelfAnchor,
                patch: json!({"limits": {"max_fires": 5}}),
            },
        ),
        (
            "new T1 {\"inference\":{\"effort\":\"low\"}}",
            TgCommand::New {
                anchor: Anchor::Trigger("T1".into()),
                patch: json!({"inference": {"effort": "low"}}),
            },
        ),
        (
            "new C12 {\"inference\":{\"effort\":\"low\"}}",
            TgCommand::New {
                anchor: Anchor::Checkpoint(12),
                patch: json!({"inference": {"effort": "low"}}),
            },
        ),
        ("copy T2", TgCommand::Copy { target: "T2".into(), patch: None }),
        (
            "copy T2 {\"source\":{\"period_ms\":200}}",
            TgCommand::Copy {
                target: "T2".into(),
                patch: Some(json!({"source": {"period_ms": 200}})),
            },
        ),
        (
            "set T2 {\"source\":{\"period_ms\":200}}",
            TgCommand::Set { target: "T2".into(), patch: json!({"source": {"period_ms": 200}}) },
        ),
        (
            "set T2 {\"v\":3,\"inference\":{\"effort\":\"high\"}}",
            TgCommand::Set {
                target: "T2".into(),
                patch: json!({"v": 3, "inference": {"effort": "high"}}),
            },
        ),
        ("pause T2", TgCommand::Pause { target: "T2".into() }),
        (
            "pause group:watch",
            TgCommand::Pause {
                target: "group:watch".into(),
            },
        ),
        ("resume T2", TgCommand::Resume { target: "T2".into() }),
        (
            "resume group:watch",
            TgCommand::Resume {
                target: "group:watch".into(),
            },
        ),
        ("delete T2", TgCommand::Delete { target: "T2".into() }),
        ("stop T2", TgCommand::Stop { target: "T2".into(), scope: StopScope::Fire }),
        ("stop T2 fire", TgCommand::Stop { target: "T2".into(), scope: StopScope::Fire }),
        ("stop T2 all", TgCommand::Stop { target: "T2".into(), scope: StopScope::All }),
        ("sleep 250", TgCommand::Sleep { delay_ms: 250, patch: None }),
        (
            "sleep 800 {\"inference\":{\"effort\":\"low\"}}",
            TgCommand::Sleep {
                delay_ms: 800,
                patch: Some(json!({"inference": {"effort": "low"}})),
            },
        ),
        (
            "extend T2 {\"limits\":{\"max_fires\":50}}",
            TgCommand::Extend { target: "T2".into(), patch: json!({"limits": {"max_fires": 50}}) },
        ),
        (
            "reincarnate T2 {\"identity\":{\"scope\":\"private\"}}",
            TgCommand::Reincarnate {
                target: "T2".into(),
                patch: json!({"identity": {"scope": "private"}}),
            },
        ),
        (
            "reincarnate T2 {\"v\":4,\"identity\":{\"ring\":\"reactor\"}}",
            TgCommand::Reincarnate {
                target: "T2".into(),
                patch: json!({"v": 4, "identity": {"ring": "reactor"}}),
            },
        ),
        (
            "grant T3 T2 text",
            TgCommand::Grant {
                holder: "T3".into(),
                target: "T2".into(),
                right: Right::parse("text").unwrap(),
                level: Level::Use,
            },
        ),
        (
            "grant T3 T2 write:source.period_ms @",
            TgCommand::Grant {
                holder: "T3".into(),
                target: "T2".into(),
                right: Right::write(path("source.period_ms")),
                level: Level::Manage,
            },
        ),
        (
            "grant T3 T2 pause @@",
            TgCommand::Grant {
                holder: "T3".into(),
                target: "T2".into(),
                right: Right::whole(Verb::Pause),
                level: Level::ManageManage,
            },
        ),
        (
            "revoke T3 T2 read:source @",
            TgCommand::Revoke {
                holder: "T3".into(),
                target: "T2".into(),
                right: Right::read(path("source")),
                level: Level::Manage,
            },
        ),
        ("perms", TgCommand::Perms { target: None }),
        ("perms T2", TgCommand::Perms { target: Some("T2".into()) }),
    ]
}

#[test]
fn every_command_has_a_positive_example() {
    for (line, expected) in positive_cases() {
        assert_eq!(parse(line, full()).expect(line), expected, "{line}");
    }

    // The table covers every command kind, the short renewals included.
    let mut seen: Vec<Op> = positive_cases().iter().map(|(_, command)| command.op()).collect();
    seen.sort_by_key(|op| op.as_str());
    seen.dedup();
    let mut all: Vec<Op> = Op::ALL.to_vec();
    all.sort_by_key(|op| op.as_str());
    assert_eq!(seen, all);

    // Whitespace around and between tokens is free.
    let expected = TgCommand::Set { target: "T2".into(), patch: json!({"source": {"period_ms": 1}}) };
    for line in [
        "  set T2 {\"source\":{\"period_ms\":1}}  ",
        "set\tT2\t{\"source\":{\"period_ms\":1}}",
        "set   T2   { \"source\" : { \"period_ms\" : 1 } }",
    ] {
        assert_eq!(parse(line, full()).expect(line), expected, "{line}");
    }
}

#[test]
fn malformed_lines_get_their_stable_code() {
    let syntax = [
        // Missing arguments.
        "",
        "   ",
        "get",
        "set T1",
        "new",
        "new base",
        "copy",
        "pause",
        "resume",
        "delete",
        "stop",
        "renew",
        "extend T1",
        "reincarnate",
        "reincarnate T1",
        "reincarnate T1 x",
        "reincarnate T1 {\"a\":1",
        "reincarnate T1 {\"a\":1} x",
        "reincarnate t1 {\"a\":1}",
        "grant T2 T1",
        "perms T1 T2",
        // Extra tokens.
        "+ x",
        "T1+ x",
        "list x",
        "get T1 a b",
        "get T1 {\"a\":1}",
        "copy T1 x",
        "pause T1 x",
        "resume T1 x",
        "delete T1 x",
        "stop T1 half",
        "stop T1 fire all",
        "renew T1 T2",
        "grant T2 T1 text x",
        "grant T2 T1 text @@@",
        "grant T2 T1 text @ @",
        "grant T2 T1 text a b c d",
        // Not JSON objects.
        "set T1 [1,2]",
        "set T1 null",
        "set T1 \"text\"",
        "set T1 12",
        // Broken JSON.
        "set T1 {\"a\":1",
        "set T1 {\"a\":1}}",
        "set T1 {\"a\":}",
        "set T1 {a:1}",
        "set T1 {\"a\":1} x",
        "set T1 {\"a\":1} {\"b\":2}",
        "set T1 {\"text\":\"open}",
        "set T1 {\"text\":\"escaped\\\"}",
        "set T1 {",
        "copy T1 {",
        "new base {",
        "extend T1 {",
        "set T1 x{\"a\":1}",
        // Not canonical ids, anchors or paths.
        "T0+",
        "T01+",
        "T1.0+",
        "T1.+",
        "T1.2.3+",
        "t1+",
        "1+",
        "get t1",
        "get 1",
        "get T1 Source",
        "get T1 source..period",
        "new node:7 {\"limits\":{\"max_fires\":1}}",
        "new BASE {\"limits\":{\"max_fires\":1}}",
        "new C {\"limits\":{\"max_fires\":1}}",
        "new Cx {\"limits\":{\"max_fires\":1}}",
        "grant T2 T1 dance",
        "grant T2 T1 pause:source",
        "grant T2 T1 :source",
        // A command line starts with a word.
        "{\"a\":1}",
    ];
    for line in syntax {
        assert_eq!(parse_code(line), ErrorCode::Syntax, "{line:?}");
    }

    let unknown_command = ["frobnicate", "LIST", "Set T1 {}", "tg", "run P17.predict", "new()"];
    for line in unknown_command {
        assert_eq!(parse_code(line), ErrorCode::UnknownCommand, "{line:?}");
    }

    let unknown_field = [
        "get T1 nope",
        "get T1 source.nope",
        "grant T2 T1 write:nowhere",
        "grant T2 T1 read:source.nope",
    ];
    for line in unknown_field {
        assert_eq!(parse_code(line), ErrorCode::UnknownField, "{line:?}");
    }

    // An empty patch and a patch that only carries the version are no-ops.
    for line in ["set T1 {}", "set T1 {\"v\":2}", "extend T1 {}", "new base {}", "copy T1 {}", "reincarnate T1 {}", "reincarnate T1 {\"v\":2}"] {
        assert_eq!(parse_code(line), ErrorCode::Invalid, "{line:?}");
    }

    // Limits.
    let long = format!("set T1 {{\"text\":\"{}\"}}", "x".repeat(MAX_LINE_LEN));
    assert_eq!(parse_code(&long), ErrorCode::Syntax);
    let deep = format!("set T1 {}{}", "{\"a\":".repeat(17), "1".to_string() + &"}".repeat(17));
    assert_eq!(parse_code(&deep), ErrorCode::Syntax);
    assert_eq!(parse_code("grant a b c d e f g"), ErrorCode::Syntax);
}

#[test]
fn the_json_token_is_the_last_token_and_respects_strings() {
    let line = "set T1 {\"input\":{\"blocks\":[{\"text\":\"a } b { c \\\"d\\\" \\\\\"}]}}";
    let TgCommand::Set { patch, .. } = parse(line, full()).expect("parses") else {
        panic!("expected set");
    };
    assert_eq!(patch["input"]["blocks"][0]["text"], "a } b { c \"d\" \\");

    // A brace inside a string does not close the object.
    let line = "set T1 {\"input\":{\"blocks\":[{\"text\":\"}{\"}]}}";
    let TgCommand::Set { patch, .. } = parse(line, full()).expect("parses") else {
        panic!("expected set");
    };
    assert_eq!(patch["input"]["blocks"][0]["text"], "}{");

    // A JSON string is a word to every other command.
    assert_eq!(parse_code("list {\"a\":1}"), ErrorCode::Syntax);
    assert_eq!(parse_code("+ {\"a\":1}"), ErrorCode::Syntax);

    // Sixteen levels are fine, seventeen are not.
    let ok = format!("set T1 {}{}", "{\"a\":".repeat(16), "1".to_string() + &"}".repeat(16));
    assert!(parse(&ok, full()).is_ok());
}

#[test]
fn generic_exposure_profiles_are_agent_neutral() {
    let managed = Exposure::managed_subset();
    assert_eq!(managed.label(), "managed");
    assert!(!managed.is_complete());
    assert!(managed.allows(Op::Set) && !managed.allows(Op::New));
    assert_eq!(parse("list", managed).unwrap(), TgCommand::List);

    let narrowed = Exposure::renewal_only();
    assert!(narrowed.is_renewal_only());
    assert_eq!(narrowed.grammar(), "+");
    let error = parse("list", narrowed).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Ring);
    assert!(
        error.message().contains("renewal-only"),
        "{}",
        error.message()
    );

    let full = Exposure::full();
    assert!(full.is_complete());
    assert_eq!(full.label(), "full");
    assert!(parse("list", full).is_ok());
}

#[test]
fn ring_two_only_renews() {
    let reactor = Exposure::for_ring(Ring::Reactor);
    assert_eq!(reactor.grammar(), "+");
    assert!(!reactor.is_complete());
    assert!(!Exposure::complete(Ring::Reactor).is_complete());

    assert_eq!(parse("+", reactor).unwrap(), TgCommand::Renew { target: None });
    assert_eq!(
        parse("T1+", reactor).unwrap(),
        TgCommand::Renew { target: Some("T1".into()) }
    );
    assert_eq!(
        parse("  T12.3+  ", reactor).unwrap(),
        TgCommand::Renew { target: Some("T12.3".into()) }
    );

    // Every other line, well formed or not, known or not, is a Ring error:
    // the exposure is decided before any syntax is looked at.
    let mut lines: Vec<String> = positive_cases()
        .iter()
        .map(|(line, _)| line.to_string())
        .filter(|line| line != "+" && !line.starts_with('T') || !line.ends_with('+'))
        .collect();
    lines.extend(
        [
            "set T1 {",
            "set T1 {}",
            "grant T2 T1 text @",
            "perms",
            "delete T1",
            "frobnicate",
            "list x",
            "{\"a\":1}",
            // Not a renewal, however it ends.
            "x+",
            "list+",
            "grant+",
            "T0+",
            "T01+",
            "T1.2.3+",
            "+ x",
            "T1+ x",
            "T1 +",
            "",
            "   ",
            "T1+ {",
        ]
        .map(String::from),
    );
    lines.push(format!("set T1 {{\"text\":\"{}\"}}", "x".repeat(MAX_LINE_LEN)));
    lines.push(" ".repeat(MAX_LINE_LEN + 1) + "+");
    for line in lines {
        let error = parse(&line, reactor).expect_err("Ring 2 refuses it");
        assert_eq!(error.code(), ErrorCode::Ring, "{line:?}");
        assert!(error.message().contains("reactor"), "{line:?}");
    }
    // Even the complete exposure cannot widen Ring 2.
    let complete = Exposure::complete(Ring::Reactor);
    assert_eq!(parse("list", complete).unwrap_err().code(), ErrorCode::Ring);
}

#[test]
fn ring_one_is_restricted_until_the_host_opens_the_complete_grammar() {
    let default = Exposure::for_ring(Ring::Supervisor);
    let complete = Exposure::complete(Ring::Supervisor);
    assert_eq!(default.grammar(), "+ Tn+ list get set pause resume renew stop");
    assert!(!default.is_complete() && complete.is_complete());

    for (line, command) in positive_cases() {
        let allowed = matches!(
            command.op(),
            Op::Renew | Op::List | Op::Get | Op::Set | Op::Pause | Op::Resume | Op::Stop
        );
        assert_eq!(default.allows(command.op()), allowed, "{line}");
        assert_eq!(parse(line, default).is_ok(), allowed, "{line}");
        assert_eq!(parse(line, complete).expect(line), command, "{line}");
    }
    for line in ["new base {}", "copy T1", "delete T1", "extend T1 {}", "reincarnate T1 {}", "grant T2 T1 text", "revoke T2 T1 text", "perms"] {
        assert_eq!(parse(line, default).unwrap_err().code(), ErrorCode::Ring, "{line}");
    }
    // A malformed line of a command the Ring does not expose is still a Ring error.
    assert_eq!(parse("grant T2", default).unwrap_err().code(), ErrorCode::Ring);
    // An unknown word is not a command at all.
    assert_eq!(parse("frobnicate", default).unwrap_err().code(), ErrorCode::UnknownCommand);

    let system = Exposure::for_ring(Ring::System);
    assert!(!system.is_complete());
    for (line, command) in positive_cases() {
        assert_eq!(parse(line, system).expect(line), command, "{line}");
        assert!(system.allows(command.op()));
    }
}

#[test]
fn errors_carry_a_stable_code_and_a_short_message() {
    let expected = [
        (ErrorCode::Syntax, "syntax"),
        (ErrorCode::UnknownCommand, "unknown_command"),
        (ErrorCode::Ring, "ring"),
        (ErrorCode::Permission, "permission"),
        (ErrorCode::UnknownField, "unknown_field"),
        (ErrorCode::Immutable, "immutable"),
        (ErrorCode::VersionConflict, "version_conflict"),
        (ErrorCode::Budget, "budget"),
        (ErrorCode::NotFound, "not_found"),
        (ErrorCode::Invalid, "invalid"),
    ];
    assert_eq!(ErrorCode::ALL.len(), expected.len());
    for (code, text) in expected {
        assert_eq!(code.as_str(), text);
        assert_eq!(serde_json::to_value(code).unwrap(), json!(text));
        assert_eq!(serde_json::from_value::<ErrorCode>(json!(text)).unwrap(), code);
    }

    let error = parse("set T1 {\"a\":1", full()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Syntax);
    assert_eq!(error.message(), "unterminated JSON object");
    assert_eq!(error.json(), json!({"error": "syntax", "message": "unterminated JSON object"}));
    assert_eq!(error.short(), "err syntax");
    assert_eq!(error.to_string(), "syntax: unterminated JSON object");

    let long = TgError::new(ErrorCode::Invalid, "x".repeat(500));
    assert_eq!(long.message().chars().count(), MAX_MESSAGE_LEN);
    assert!(long.message().ends_with("..."));
}

#[test]
fn ids_and_anchors_round_trip() {
    for id in ["T1", "T12", "T3.2", "T1.10"] {
        assert_eq!(trigger_id(id).unwrap(), id);
        assert_eq!(Anchor::parse(id), Some(Anchor::Trigger(id.to_string())));
    }
    for bad in ["T0", "T01", "T1.0", "T1.01", "T", "T1.", "T.1", "1", "t1", "T1.2.3", "T-1", "T1 " ] {
        assert!(trigger_id(bad).is_err(), "{bad:?}");
    }
    assert_eq!(Anchor::parse("base"), Some(Anchor::Base));
    assert_eq!(Anchor::parse("self"), Some(Anchor::SelfAnchor));
    assert_eq!(Anchor::parse("C12"), Some(Anchor::Checkpoint(12)));
    assert_eq!(Anchor::parse("node:abc"), Some(Anchor::Node("abc".into())));
    assert_eq!(Anchor::parse("node:"), None);
    assert_eq!(Anchor::parse("C"), None);
    assert_eq!(Anchor::parse("Cx"), None);
    assert_eq!(Anchor::parse("C-1"), None);
    assert_eq!(Anchor::parse("other"), None);
    for anchor in [
        Anchor::Base,
        Anchor::SelfAnchor,
        Anchor::Trigger("T3.2".into()),
        Anchor::Checkpoint(7),
        Anchor::Node("n1".into()),
    ] {
        assert_eq!(Anchor::parse(&anchor.to_string()), Some(anchor));
    }

    assert_eq!(StopScope::default(), StopScope::Fire);
}

#[test]
fn the_contract_document_matches_the_generator() {
    let rendered = render();
    let on_disk = std::fs::read_to_string(DOC_PATH).expect("docs/CONTRACT.md exists");
    assert!(
        on_disk == rendered,
        "docs/CONTRACT.md differs from the generator; regenerate with HR_CONTRACT_DOC_WRITE=1"
    );
}

#[test]
fn the_document_lists_every_verb_level_command_and_error_code() {
    let doc = render();
    for heading in [
        "## 7. 权限模型",
        "### 7.1 三级权限",
        "### 7.2 动词",
        "### 7.3 授权规则",
        "### 7.4 视图",
        "## 8. tg 语法",
        "### 8.1 命令",
        "### 8.2 Ring 暴露",
        "### 8.3 错误码",
        "### 8.4 回执与效果",
    ] {
        assert!(doc.contains(heading), "missing {heading}");
    }
    for verb in Verb::ALL {
        assert!(doc.contains(&format!("| `{}` |", verb.as_str())), "no verb {verb}");
    }
    for level in Level::ALL {
        assert!(doc.contains(&format!("| `{}` |", level.as_str())), "no level {level}");
    }
    for code in ErrorCode::ALL {
        assert!(doc.contains(&format!("| `{}` |", code.as_str())), "no code {code}");
    }
    for (syntax, _) in COMMANDS {
        let row = format!("| `{}` |", syntax.replace('|', "\\|"));
        assert!(doc.contains(&row), "no command {syntax}");
    }
    for ring in [Ring::System, Ring::Supervisor, Ring::Reactor] {
        assert!(doc.contains(&format!("`{}`", Exposure::for_ring(ring).grammar())));
    }
    assert!(doc.contains("不开放"));
    // The table stays a table: no unescaped pipe inside a command cell.
    let stop = doc
        .lines()
        .find(|line| line.starts_with("| `stop Tn"))
        .expect("stop row");
    assert_eq!(stop.replace("\\|", "").matches('|').count(), 3, "{stop}");
}

#[test]
fn sleep_delay_is_strict_decimal_in_range_and_exposure_gated() {
    for line in ["sleep 0", "sleep -1", "sleep +1", "sleep 1.0", "sleep 1e3", "sleep 0x10", "sleep 1_000", "sleep abc", "sleep 3600001", "sleep 99999999999999999999999999"] {
        let error = parse(line, full()).expect_err(line);
        assert_eq!(error.code(), ErrorCode::Invalid, "{line}: {error}");
        assert!(error.message().contains("1..=3600000"), "{line}: {error}");
    }
    for line in ["sleep", "sleep 1 2", "sleep 1 abc"] {
        assert_eq!(parse(line, full()).expect_err(line).code(), ErrorCode::Syntax, "{line}");
    }
    // An empty patch is syntactically a patch but rejected like `new self {}`;
    // a non-object JSON token is a syntax error in the lexer.
    assert_eq!(parse("sleep 1 {}", full()).expect_err("empty patch").code(), ErrorCode::Invalid);
    assert_eq!(parse("sleep 1 []", full()).expect_err("array token").code(), ErrorCode::Syntax);
    for line in ["sleep 1", "sleep 3600000", "sleep 800 {\"inference\":{\"effort\":\"low\"}}"] {
        assert!(parse(line, full()).is_ok(), "{line}");
    }
    // Ring2 never gets sleep, even if its complete grammar is requested.
    assert_eq!(parse("sleep 10", Exposure::complete(Ring::Reactor)).unwrap_err().code(), ErrorCode::Ring);
    assert_eq!(parse("sleep 10", Exposure::for_ring(Ring::Reactor)).unwrap_err().code(), ErrorCode::Ring);
    // Ring1 default (no management) also refuses it as ring; the host opt-in
    // exposes it through the complete grammar.
    assert_eq!(parse("sleep 10", Exposure::for_ring(Ring::Supervisor)).unwrap_err().code(), ErrorCode::Ring);
    assert!(parse("sleep 10", Exposure::complete(Ring::Supervisor)).is_ok());
    assert!(parse("sleep 10", Exposure::for_ring(Ring::System)).is_ok());
    assert!(Exposure::for_ring(Ring::Supervisor).grammar().contains("stop") && !Exposure::for_ring(Ring::Supervisor).grammar().contains("sleep"));
    assert!(Exposure::complete(Ring::Supervisor).grammar().contains("sleep"));
    assert_eq!(Exposure::for_ring(Ring::Reactor).grammar(), "+");
    assert!(!Exposure::complete(Ring::Reactor).allows(Op::Sleep));
}

#[test]
fn pause_and_resume_accept_group_targets_with_bounded_names() {
    for (line, expected) in [
        (
            "pause group:watch",
            TgCommand::Pause {
                target: "group:watch".into(),
            },
        ),
        (
            "resume group:watch",
            TgCommand::Resume {
                target: "group:watch".into(),
            },
        ),
        (
            "  pause   group:工作台-A_1  ",
            TgCommand::Pause {
                target: "group:工作台-A_1".into(),
            },
        ),
    ] {
        assert_eq!(parse(line, full()).expect(line), expected, "{line}");
    }

    // The group name is bounded by 128 UTF-8 bytes, not by character count.
    let longest = "g".repeat(128);
    assert_eq!(
        parse(&format!("pause group:{longest}"), full()).unwrap(),
        TgCommand::Pause {
            target: format!("group:{longest}"),
        }
    );
    let utf8_128 = "é".repeat(64);
    assert_eq!(
        parse(&format!("resume group:{utf8_128}"), full()).unwrap(),
        TgCommand::Resume {
            target: format!("group:{utf8_128}"),
        }
    );
    let too_long = "g".repeat(129);
    let utf8_130 = "é".repeat(65);
    for line in [
        "pause group:".to_owned(),
        "resume group:".to_owned(),
        "pause group".to_owned(),
        "pause groupwatch".to_owned(),
        "pause group:a b".to_owned(),
        "resume group:a\tb".to_owned(),
        format!("pause group:{too_long}"),
        format!("resume group:{utf8_130}"),
        "pause group:bad\u{7f}name".to_owned(),
        "resume group:bad\u{0}name".to_owned(),
        "pause group:watch extra".to_owned(),
    ] {
        assert_eq!(parse_code(&line), ErrorCode::Syntax, "{line:?}");
    }

    // Only pause/resume take a group target; every other command still requires Tn.
    for line in [
        "delete group:watch",
        "stop group:watch",
        "get group:watch",
        "renew group:watch",
        "set group:watch {\"inference\":{\"effort\":\"low\"}}",
        "extend group:watch {\"limits\":{\"max_fires\":5}}",
        "grant T2 group:watch text",
        "revoke T2 group:watch text",
    ] {
        assert_eq!(parse_code(line), ErrorCode::Syntax, "{line}");
    }

    // Ring exposure still decides before syntax: Ring 2 only renews, while the
    // default Ring 1 grammar already exposes pause/resume for group targets.
    let reactor = Exposure::for_ring(Ring::Reactor);
    assert_eq!(
        parse("pause group:watch", reactor).unwrap_err().code(),
        ErrorCode::Ring
    );
    assert_eq!(
        parse("resume group:", reactor).unwrap_err().code(),
        ErrorCode::Ring
    );
    assert_eq!(
        parse("pause group:watch", Exposure::for_ring(Ring::Supervisor)).unwrap(),
        TgCommand::Pause {
            target: "group:watch".into(),
        }
    );
}
