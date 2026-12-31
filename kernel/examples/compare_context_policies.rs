//! Compare three history policies at the same correction in a scripted stream.
//! Run with cargo run --offline --locked --example compare_context_policies.
//! Append `-- --repeat` to correct the schedule again and measure the fifth
//! request. Both byte counts cover serialized input, including tool receipts.
//! Use `--input selective repeat` for just the fifth synthetic input as JSON.
//! Use `--input selective receipts` to preserve the earlier edit and its result.
use hyperreactor_kernel::{
    Rights, Ring,
    contract::config::Protocol,
    host::{
        Host, HostDeps, ManualClock,
        config::HostConfig,
        testing::{RecordingDevice, perf},
    },
    obs::EventKind,
    transport::{
        ModelRequest, TransportEvent,
        testing::{ScriptedTransport, Step},
    },
    triggers::Event,
};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const ORDER: &str = "Order R7";
const DETAIL: &str = "Keep cartons upright. Use the east entrance.";
const OLD: &str = "Tentative pickup at dock 2.";
const NEW: &str = "Confirmed pickup at dock 5.";
const FINAL: &str = "Final pickup at dock 8.";
const PROMPT: &str = "Read the next update.";
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    Append,
    Summarize,
    Selective,
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Single,
    Repeat,
    LeaveResult,
    KeepReceipt,
}

fn scripts(policy: Policy, notes: usize, scenario: Scenario) -> ScriptedTransport {
    let reply = |text: &str| Step::Event(TransportEvent::TextDelta(text.into()));
    let done = || Step::Event(TransportEvent::Completed { usage: None });
    let correction = |id: &str, replace: usize, summary: &str, text: &str| {
        let mut steps = vec![reply("Update received. ")];
        let edit = match policy {
            Policy::Append => None,
            Policy::Summarize => Some(json!([{"Edit":[replace,format!("{ORDER}. {summary}")]}])),
            Policy::Selective if scenario == Scenario::KeepReceipt && id == "reschedule" => {
                // The obsolete assistant message sits between the previous
                // call and its result. An unspecified suffix stays in place.
                Some(json!([{"Keep":6},{"Delete":1}]))
            }
            Policy::Selective => Some(json!([{"Keep":2},{"Edit":[replace,summary]}])),
        };
        if let Some(ops) = edit {
            steps.push(Step::Event(TransportEvent::FunctionArgsDone {
                name: "edit".into(),
                call_id: id.into(),
                arguments: ops.to_string(),
            }));
        }
        steps.extend([reply(text), done()]);
        steps
    };
    let mut schedule = OLD.to_owned();
    for n in 0..notes {
        schedule.push_str(&format!(" Scan {n}: awaiting dispatch."));
    }
    let mut rounds = vec![
        vec![reply(&format!("{ORDER}. {DETAIL}")), done()],
        vec![reply(&schedule), done()],
        correction("correct", if policy == Policy::Selective { 2 } else { 4 },
            "Discard the tentative schedule.", NEW),
    ];
    if scenario != Scenario::Single {
        // A summary and five newly committed items end in the edit result.
        // Replacing only five of the six would strand that result.
        let replace = if scenario == Scenario::LeaveResult {
            5
        } else {
            6
        };
        rounds.push(correction("reschedule", replace, "Only the latest pickup applies.", FINAL));
    }
    rounds.push(vec![reply("Received."), done()]);
    ScriptedTransport::new(rounds)
}

// Fix the timestamp seen in each request. The wall clock only bounds the
// wait for the producer thread and the archive writer.
fn drive(host: &mut Host, clock: &ManualClock, done: impl Fn(&Host) -> bool) {
    let stop = host.stop_handle();
    let until = Instant::now() + TIMEOUT;
    loop {
        let seen = stop.generation();
        host.step(clock.now());
        if done(host) {
            return;
        }
        assert!(Instant::now() < until, "the scripted round did not settle");
        stop.wait(Some(Duration::from_millis(1)), seen);
        clock.advance(1);
    }
}

fn edit_receipt(items: &[Value], id: &str) -> Value {
    let mut tools = items.iter().filter(|item| item["type"].is_string());
    let call = tools.next().unwrap();
    let result = tools.next().unwrap();
    assert!(tools.next().is_none());
    assert_eq!(call["type"], "function_call");
    assert_eq!(call["name"], "edit");
    assert_eq!(call["call_id"], id);
    assert_eq!(result["type"], "function_call_output");
    assert_eq!(result["call_id"], call["call_id"]);
    serde_json::from_str(result["output"].as_str().unwrap()).unwrap()
}

fn run(policy: Policy, notes: usize, scenario: Scenario) -> Vec<ModelRequest> {
    let transport = Arc::new(scripts(policy, notes, scenario));
    let clock = Arc::new(ManualClock::new(1_000_000));
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.clock = clock.clone();
    deps.model = Some(transport.clone());
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let mut host = Host::new(config, deps);
    drive(&mut host, &clock, |h| h.scene().observed);

    let mut trigger = perf::model_trigger(
        None,
        "board",
        Protocol::Functions,
        "script",
        vec![],
        1,
        PROMPT,
    );
    trigger.context.follow = true;
    trigger.input.tools.core = true;
    trigger.input.tools.tail.clear();
    trigger.output.free_text = true;
    let rights = Rights::FIRE | Rights::INFERENCE | Rights::RENEW | Rights::COMMIT;
    let handle = host
        .register(0, Ring::System, rights, Arc::new(trigger), clock.now())
        .unwrap();
    let mut heads = Vec::new();
    let rounds = if scenario == Scenario::Single { 4 } else { 5 };
    for round in 1..=rounds {
        clock.set(1_000_000 + round * 1_000_000);
        let event = Event::ExternalChannel {
            channel: "board".into(),
        };
        assert_eq!(host.deliver(event, clock.now()), 1);
        drive(&mut host, &clock, |h| {
            h.rounds().is_empty() && h.llm_rounds().is_empty()
        });
        assert!(host.archive().await_writes(TIMEOUT));
        heads.push(host.archive().head(Some(handle)).unwrap());
    }
    let events = host.bus().snapshot(0);
    let commits: Vec<_> = events
        .iter()
        .filter(|e| e.trigger == Some(handle) && e.kind == EventKind::RoundCommitted)
        .collect();
    assert_eq!(commits.len() as u64, rounds);
    for commit in commits {
        assert_eq!(commit.data["branch"], true);
        assert_eq!(commit.data["cache_receipt"], false);
        assert!(commit.data["cache_hit_tokens"].is_null());
    }
    let requests = transport.requests();
    assert_eq!(requests.len() as u64, rounds);
    check_corrections(&host, &heads, &requests, policy, scenario);
    requests
}

fn check_corrections(
    host: &Host,
    heads: &[i64],
    requests: &[ModelRequest],
    policy: Policy,
    scenario: Scenario,
) {
    let before = &requests[2].input;
    // Re-open the earlier point after the correction. Its content must still
    // match the immutable prefix of the request that issued the edit.
    let original = host.archive().prefix(heads[1]).unwrap();
    assert_eq!(before.len(), 5);
    assert!(original.items().eq(before[..4].iter()));
    assert!(in_messages(&before[3..4], OLD));
    for i in 3..requests.len() {
        let input = &requests[i].input;
        let first = i == 3;
        let (call_id, current, ms) = if first { ("correct", NEW, 5000) } else { ("reschedule", FINAL, 6000) };
        let (tail, history) = input.split_last().unwrap();
        assert!(host.archive().prefix(heads[i - 1]).unwrap().items().eq(history));
        assert_eq!(tail, &json!({"role":"user","content":[
            {"type":"input_text","text":PROMPT},
            {"type":"input_text","text":format!("[HR_CLOCK] now_ms={ms}")}
        ]}));
        assert!(in_messages(history, current));
        assert!(in_messages(history, ORDER));
        assert_eq!(in_messages(history, DETAIL), policy != Policy::Summarize);
        assert_eq!(in_messages(history, "dock 2"), policy == Policy::Append);
        if first {
            assert!(!in_messages(history, FINAL));
        } else {
            let retained = policy == Policy::Append || scenario == Scenario::LeaveResult;
            assert_eq!(in_messages(history, "dock 5"), retained);
        }
        let previous = &requests[i - 1].input;
        let previous = &previous[..previous.len() - 1];
        if policy == Policy::Append {
            assert!(history.starts_with(previous));
            assert!(history.iter().all(|item| !item["type"].is_string()));
            continue;
        }
        if !first && scenario == Scenario::LeaveResult {
            assert!(history.starts_with(previous));
            let receipt = edit_receipt(&history[previous.len()..], call_id);
            assert!(receipt["error"].as_str().unwrap().contains("together"));
            assert!(receipt.get("node").is_none());
            assert!(receipt.get("moved").is_none());
            continue;
        }
        let retain_pair = !first && scenario == Scenario::KeepReceipt;
        let (receipt, count) = if retain_pair {
            assert_eq!(previous.len(), 8);
            assert!(in_messages(&previous[6..7], NEW));
            let (kept, added) = history.split_at(7);
            assert_eq!(&kept[..6], &previous[..6]);
            assert_eq!(kept[6], previous[7]);
            assert_eq!(
                edit_receipt(kept, "correct"),
                edit_receipt(previous, "correct")
            );
            (edit_receipt(added, call_id), kept.len())
        } else {
            let count = if policy == Policy::Selective { 3 } else { 1 };
            (edit_receipt(history, call_id), count)
        };
        assert_eq!(receipt["moved"], true);
        let edited = host.archive().prefix(receipt["node"].as_i64().unwrap()).unwrap();
        assert_eq!(receipt["prefix_items"], count);
        assert!(edited.items().eq(&history[..count]));
        assert_eq!(history.len(), count + 5);
        if retain_pair {
            continue;
        }
        assert_eq!(&history[..count - 1], &before[..count - 1]);
        let suffix = if first {
            "Discard the tentative schedule."
        } else {
            "Only the latest pickup applies."
        };
        let summary = if count == 1 { format!("Order R7. {suffix}") } else { suffix.to_owned() };
        assert_eq!(history[count - 1], json!({"role":"user","content":summary}));
    }
}

// Tool arguments may repeat an order number even when the actual summary
// omitted it. Count them for bytes, never as a retained user/assistant fact.
fn in_messages(input: &[Value], fact: &str) -> bool {
    input.iter().any(|item| {
        if !matches!(item["role"].as_str(), Some("user" | "assistant")) {
            return false;
        }
        match &item["content"] {
            Value::String(text) => text.contains(fact),
            Value::Array(parts) => parts.iter().any(|part| {
                part["text"]
                    .as_str()
                    .is_some_and(|text| text.contains(fact))
            }),
            _ => false,
        }
    })
}

fn compare(notes: usize, scenario: Scenario) -> [usize; 3] {
    let mut baseline = None;
    [Policy::Append, Policy::Summarize, Policy::Selective].map(|policy| {
        let requests = run(policy, notes, scenario);
        assert_eq!(baseline.get_or_insert_with(|| requests[..3].to_vec()), &requests[..3]);
        let next = &requests[3].input;
        let repeated = requests.get(4).map(|r| {
            format!(" repeated_input_json_bytes={}", serde_json::to_vec(&r.input).unwrap().len())
        }).unwrap_or_default();
        let retained = requests[2].input.iter().take(4).zip(next)
            .take_while(|(a, b)| a == b).count();
        let bytes = serde_json::to_vec(next).unwrap().len();
        let detail = in_messages(next, DETAIL);
        let obsolete = in_messages(next, OLD);
        assert_eq!(detail, policy != Policy::Summarize);
        assert_eq!(obsolete, policy == Policy::Append);
        assert_eq!(retained, match policy {
            Policy::Append => 4,
            Policy::Summarize => 0,
            Policy::Selective => 2,
        });
        println!(
            "notes={notes} policy={policy:?} input_json_bytes={bytes}{repeated} \
             unchanged_history_items={retained} detail={detail} obsolete={obsolete} cached_tokens=unknown"
        );
        bytes
    })
}

enum Command {
    Compare(Scenario),
    Input(Policy, Scenario, usize),
}

fn command(args: &[&str]) -> Option<Command> {
    match args {
        [] => Some(Command::Compare(Scenario::Single)),
        ["--repeat"] => Some(Command::Compare(Scenario::Repeat)),
        ["--input", policy, stage] => {
            let policy = match *policy {
                "append" => Policy::Append,
                "summary" => Policy::Summarize,
                "selective" => Policy::Selective,
                _ => return None,
            };
            // The edit in request three first appears in request four.
            let (scenario, index) = match *stage {
                "before" => (Scenario::Single, 2),
                "after" => (Scenario::Single, 3),
                "repeat" => (Scenario::Repeat, 4),
                "receipts" if policy == Policy::Selective => (Scenario::KeepReceipt, 4),
                _ => return None,
            };
            Some(Command::Input(policy, scenario, index))
        }
        _ => None,
    }
}

// Give an independent reader exactly one input from the long fixture.
// A later request, policy label or expected answer would spoil the comparison.
fn input_json(policy: Policy, scenario: Scenario, index: usize) -> String {
    let requests = run(policy, 32, scenario);
    serde_json::to_string(&requests[index].input).unwrap()
}

fn main() -> std::process::ExitCode {
    let raw: Vec<_> = std::env::args_os().skip(1).collect();
    let args: Vec<_> = raw.iter().map(|s| s.to_str().unwrap_or_default()).collect();
    match command(&args) {
        Some(Command::Compare(scenario)) => {
            for notes in [0, 32] {
                compare(notes, scenario);
            }
        }
        Some(Command::Input(policy, scenario, index)) => {
            println!("{}", input_json(policy, scenario, index));
        }
        None => {
            eprintln!(
                "usage: compare_context_policies [--repeat | --input append|summary|selective before|after|repeat | --input selective receipts]"
            );
            return std::process::ExitCode::from(2);
        }
    }
    std::process::ExitCode::SUCCESS
}

#[test]
fn one_input_contains_only_the_requested_snapshot() {
    for (name, expected) in [
        ("append", Policy::Append),
        ("summary", Policy::Summarize),
        ("selective", Policy::Selective),
    ] {
        let requests = run(expected, 32, Scenario::Repeat);
        for (stage, reference) in ["before", "after", "repeat"]
            .into_iter()
            .zip(&requests[2..])
        {
            let Some(Command::Input(policy, scenario, index)) = command(&["--input", name, stage])
            else {
                panic!("missing snapshot");
            };
            let line = input_json(policy, scenario, index);
            assert_eq!(line, serde_json::to_string(&reference.input).unwrap());
        }
    }
}

#[test]
fn ambiguous_requests_never_select_a_default_snapshot() {
    for args in [
        &["--input"][..],
        &["--input", "append"],
        &["--input", "other", "before"],
        &["--input", "selective", "later"],
        &["--input", "append", "receipts"],
        &["--input", "summary", "receipts"],
        &["--input", "summary", "before", "--repeat"],
        &["--repeat", "--repeat"],
    ] {
        assert!(command(args).is_none());
    }
}

#[test]
fn a_second_edit_cannot_remove_just_the_call_of_an_earlier_pair() {
    run(Policy::Selective, 0, Scenario::LeaveResult);
}

#[test]
fn remove_the_superseded_message_between_a_call_and_its_result() {
    let Some(Command::Input(policy, scenario, index)) =
        command(&["--input", "selective", "receipts"])
    else {
        panic!("missing receipt comparison");
    };
    for notes in [0, 32] {
        let kept = run(policy, notes, scenario);
        let replaced = run(policy, notes, Scenario::Repeat);
        assert_eq!(&kept[..4], &replaced[..4]);
        let next = &kept[index].input;
        assert_eq!(next.len(), 13);
        let bytes = |input: &[Value]| serde_json::to_vec(input).unwrap().len();
        assert!(bytes(next) > bytes(&replaced[4].input));
    }
}

#[test]
fn mentioning_a_fact_in_an_edit_is_not_enough_to_retain_it() {
    let input = [
        json!({"role": "user", "content": "Schedule updated."}),
        json!({"type":"function_call", "name":"edit", "arguments":ORDER}),
        json!({"type":"function_call_output", "output":ORDER}),
    ];
    assert!(!in_messages(&input, ORDER));
}

#[test]
fn the_same_selective_edit_has_overhead_and_can_remove_a_long_obsolete_tail() {
    for scenario in [Scenario::Single, Scenario::Repeat] {
        let [short, _, edited_short] = compare(0, scenario);
        let [long, _, edited_long] = compare(32, scenario);
        assert!(short < edited_short);
        assert!(edited_long < long);
        assert_eq!(edited_short, edited_long);
    }
}
