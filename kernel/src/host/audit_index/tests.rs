use super::*;
use crate::obs::EventKind;

fn event(kind: EventKind, data: Value) -> ObsEvent {
    ObsEvent::new(1_000, kind).with_data(data)
}

#[test]
fn raw_sensitive_text_never_enters_the_projection() {
    let canary = "CANARY_SECRET_PAGE_TEXT_9f3d";
    let key = concat!("sk-", "CANARY-SECRET-KEY-123456");
    let event = event(
        EventKind::TriggerConfigChanged,
        json!({
            "version": 7,
            "actor": "T1",
            "changes": [{"path": "source.period_ms", "before": canary, "after": key}],
            "reason": format!("provider failed with {key} and {canary}"),
            "error": key,
            "tool_args": {"text": canary},
            "raw_output": canary,
        }),
    );
    let record = project(&event);
    let encoded = serde_json::to_string(&record).unwrap();
    assert!(!encoded.contains(canary), "{encoded}");
    assert!(!encoded.contains(key), "{encoded}");
    assert_eq!(record.data["paths"], json!(["source.period_ms"]));
    assert_eq!(record.data["reason"], json!("provider"));
    assert_eq!(record.data["error"], json!("other"));
    assert!(record.config_change);
    assert!(record.data.get("tool_args").is_none());
}

#[test]
fn outcome_and_reason_are_closed_categories() {
    assert_eq!(outcome_category("Failed(Timeout)"), "Failed");
    assert_eq!(outcome_category("Done({text: secret})"), "Done");
    assert_eq!(outcome_category("CANARY secret with spaces"), "CANARY");
    assert_eq!(outcome_category("!non_ident"), "other");
    assert_eq!(outcome_category(&"A".repeat(40)), "A".repeat(32));
    assert_eq!(reason_category("stale edit: CANARY"), "stale");
    assert_eq!(reason_category("Request TIMED OUT mid-turn"), "timeout");
    assert_eq!(reason_category("HTTP 502 from gateway"), "transport");
    assert_eq!(reason_category("CANARY w/ spaces"), "other");
    assert!(is_reason_category("other"));
    for (_, category) in REASON_TABLE {
        assert!(is_reason_category(category), "missing category {category}");
    }
}

#[test]
fn macro_failure_keeps_attribution_but_never_payload_or_detail() {
    let canary = "CANARY_MACRO_RESULT_PAYLOAD_71ac";
    let event = event(
        crate::obs::EventKind::Other("macro.finished".to_owned()),
        json!({
            "invocation": 9,
            "id": "click_t2",
            "version": 3,
            "kind": "program",
            "value": {"text": canary},
            "outcome": "Failed(Timeout)",
            "direct": false,
            "origin": "macro",
            "root_round": 11,
            "parent_round": 14,
            "started_us": 100,
            "outcome_us": 200,
            "device_end_us": 250,
            "finished_us": 260,
            "drained": true,
            "steps": [{"id": "secret-step", "reason": canary}],
            "reason": format!("timeout while reading {canary}"),
            "uncertain": false,
            "caller_round": 14,
        }),
    );
    let record = project(&event);
    assert!(record.failure);
    assert_eq!(record.data["outcome"], "Failed");
    assert_eq!(record.data["invocation"], 9);
    assert_eq!(record.data["root_round"], 11);
    assert_eq!(record.data["parent_round"], 14);
    assert_eq!(record.data["origin"], "macro");
    assert_eq!(record.data["id"], "click_t2");
    assert_eq!(record.data["reason"], "timeout");
    assert_eq!(record.data["version"], 3);
    assert!(record.data.get("value").is_none());
    assert!(record.data.get("steps").is_none());
    let text = serde_json::to_string(&record).unwrap();
    assert!(
        !text.contains(canary) && !text.contains("secret-step"),
        "{text}"
    );
}

#[test]
fn macro_step_keeps_safe_token_and_ticket_while_preserving_legacy_scalar() {
    let valid = project(&event(
        crate::obs::EventKind::EffectQueued,
        json!({
            "effect_id": 1,
            "op": "click",
            "origin": "macro_step",
            "root_round": 3,
            "parent_round": 4,
            "invocation": 7,
            "step": "click_ok",
            "step_ticket": 42,
            "stream": [2, 5],
        }),
    ));
    assert_eq!(valid.data["step"], "click_ok");
    assert_eq!(valid.data["step_ticket"], 42);
    assert!(validate_redacted_record(&valid).is_ok());

    let unsafe_step = project(&event(
        crate::obs::EventKind::EffectQueued,
        json!({
            "effect_id": 2,
            "op": "click",
            "invocation": 7,
            "step": "raw page text with spaces",
            "step_ticket": 43,
        }),
    ));
    assert!(unsafe_step.data.get("step").is_none());
    assert_eq!(unsafe_step.data["step_ticket"], 43);
    assert!(validate_redacted_record(&unsafe_step).is_ok());

    let mut forged = valid.clone();
    forged.data["step"] = json!("raw page text with spaces");
    assert!(validate_redacted_record(&forged).is_err());
    forged.data["step"] = json!(1.5);
    assert!(validate_redacted_record(&forged).is_err());

    let mut legacy = valid;
    legacy.data["step"] = json!(3);
    assert!(validate_redacted_record(&legacy).is_ok());
}

#[test]
fn anymatching_quarantine_reason_and_failure_survive_audit_projection() {
    for reason in [
        "uncertain",
        "success_without_device_success",
        "no_device_report",
        "unconfirmed",
    ] {
        let quarantined = event(
            EventKind::Other("tool.quarantined".to_owned()),
            json!({
                "task_scope": 7u64,
                "task_id": 99u64,
                "member_namespace": 1u64,
                "member_object": 42u64,
                "member_generation": 3u64,
                "quarantine_reason": reason,
                "since_us": 1234u64,
            }),
        );
        let record = project(&quarantined);
        assert!(record.failure, "quarantine is an uncertain outcome: {reason}");
        assert_eq!(record.data["quarantine_reason"], json!(reason));
        assert!(
            record.data.get("reason").is_none(),
            "the dedicated cause is not re-routed through generic reason: {record:?}"
        );
        assert_eq!(record.data["task_scope"], json!(7));
        assert_eq!(record.data["member_object"], json!(42));
        assert_eq!(record.data["since_us"], json!(1234));
        assert_eq!(validate_redacted_record(&record), Ok(()));

        let resolved = event(
            EventKind::Other("tool.quarantine_resolved".to_owned()),
            json!({
                "actor": "operator-a",
                "task_scope": 7u64,
                "task_id": 99u64,
                "member_namespace": 1u64,
                "member_object": 42u64,
                "member_generation": 3u64,
                "resolution": "released",
                "quarantine_reason": reason,
                "since_us": 1234u64,
            }),
        );
        let record = project(&resolved);
        assert!(!record.failure, "an explicit resolution is not itself a failure: {reason}");
        assert_eq!(record.data["quarantine_reason"], json!(reason));
        assert_eq!(record.data["resolution"], json!("released"));
        assert_eq!(record.data["actor"], json!("operator-a"));
        assert_eq!(record.data["since_us"], json!(1234));
        assert_eq!(validate_redacted_record(&record), Ok(()));
    }

    // Projection itself enforces the same closed enum as readback: a
    // forged raw token is not a merely-safe generic field and is omitted
    // before it can poison a durable journal line.
    let invalid_raw = project(&event(
        EventKind::Other("tool.quarantined".to_owned()),
        json!({
            "task_id": 5u64,
            "quarantine_reason": "guessed",
            "since_us": 1u64,
        }),
    ));
    assert!(invalid_raw.failure, "the event kind remains an uncertain failure");
    assert!(invalid_raw.data.get("quarantine_reason").is_none());
    assert_eq!(invalid_raw.data["task_id"], json!(5));
    assert_eq!(validate_redacted_record(&invalid_raw), Ok(()));
    let non_string = project(&event(
        EventKind::Other("tool.quarantined".to_owned()),
        json!({"quarantine_reason": 7, "since_us": 1u64}),
    ));
    assert!(non_string.data.get("quarantine_reason").is_none());
    assert_eq!(validate_redacted_record(&non_string), Ok(()));

    // The validator additionally rejects a hand-edited durable record that
    // already carries an invented token, even with a valid checksum.
    let valid = project(&event(
        EventKind::Other("tool.quarantined".to_owned()),
        json!({"quarantine_reason": "uncertain", "since_us": 1u64}),
    ));
    let mut invented = valid.clone();
    invented.data["quarantine_reason"] = json!("guessed");
    assert!(validate_redacted_record(&invented).is_err());
}

#[test]
fn operator_refusal_and_access_redact_with_correct_failure_classification() {
    let refused = project(&event(
        EventKind::Other("operator.refused".to_owned()),
        json!({
            "operation": "release",
            "reason": "InFlight",
            "authenticated": true,
            "actor": "operator-a",
            "task_scope": 7u64,
            "task_id": 99u64,
            "token": "must-not-leak",
            "authorization": "Bearer must-not-leak",
        }),
    ));
    assert!(refused.failure, "an operator refusal is a failure audit record");
    assert_eq!(refused.kind, "operator.refused");
    assert_eq!(refused.data["operation"], json!("release"));
    assert_eq!(refused.data["authenticated"], json!(true));
    assert_eq!(refused.data["actor"], json!("operator-a"));
    assert_eq!(refused.data["task_scope"], json!(7));
    assert_eq!(refused.data["task_id"], json!(99));
    let text = serde_json::to_string(&refused).unwrap();
    assert!(!text.contains("must-not-leak"), "{text}");
    assert_eq!(validate_redacted_record(&refused), Ok(()));

    let access = project(&event(
        EventKind::Other("operator.access".to_owned()),
        json!({
            "operation": "confirm",
            "actor": "operator-a",
            "result": "ok",
            "decision": "Confirmed",
            "task_scope": 7u64,
            "task_id": 99u64,
            "authorization": "Bearer must-not-leak",
        }),
    ));
    assert!(!access.failure, "an allowed operator action is not itself a failure");
    assert_eq!(access.kind, "operator.access");
    assert_eq!(access.data["operation"], json!("confirm"));
    assert_eq!(access.data["decision"], json!("Confirmed"));
    assert_eq!(access.data["result"], json!("ok"));
    let text = serde_json::to_string(&access).unwrap();
    assert!(!text.contains("must-not-leak"), "{text}");
    assert_eq!(validate_redacted_record(&access), Ok(()));
}

#[test]
fn ring_is_bounded_and_counts_evictions() {
    let mut index = AuditIndex::new(2);
    for seq in 1..=5 {
        let mut event = event(EventKind::RoundStarted, json!({"target": "llm"}));
        event.seq = seq;
        index.record(&event);
    }
    let stats = index.stats();
    assert_eq!(stats.capacity, 2);
    assert_eq!(stats.retained, 2);
    assert_eq!(stats.recorded, 5);
    assert_eq!(stats.dropped, 3);
    assert_eq!(stats.oldest_seq, Some(4));
    assert_eq!(stats.latest_seq, Some(5));
    let snap = index.snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].seq, 4);
}
