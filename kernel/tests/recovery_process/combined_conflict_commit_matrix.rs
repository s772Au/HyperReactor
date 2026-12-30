//! Table-driven combined hard-kill regression for the archive-conflict refusal timing.
//!
//! A winner round commits its archive branch and a terminal Applied device receipt while
//! one or more earlier overlapping rounds stay open. Late rounds then receive terminal
//! device receipts (Applied / Rejected / Uncertain, one, two or three clicks) and complete their
//! model streams; a late round can also be text-only without any click, either alone or
//! alongside a click round. A single text-only late round sits in `Draining` on the step
//! before the archive conflict refusal; click rounds (and mixed text-only/click rounds) sit
//! in `Committing`. The child is hard-killed (exit 74) inside that window. Reopening only
//! durable files must keep every receipt's outcome and attribution, report coarse
//! `model_round` interruptions without pending device descriptors, preserve the winner
//! archive prefix without late output, replay nothing on resume, and give a fresh delivery
//! only the winner prefix plus one new click.
//!
//! The 25 scenarios are data rows in `SCENARIOS`: late-round count (1, 2 or 3), per-round or
//! per-click terminal outcome combinations (including a `NoClick` text-only round mixed with
//! a click round), the single-round text-only window, open-point labels, worker env keys,
//! temp-dir tags and the original parent test names. One generic worker runs the child window
//! selected by its env key; every original parent test keeps its exact name and spawns a real
//! child process through `spawn_child` (exit 74 + owner lock marker).
use super::*;
use hyperreactor_kernel::{checkpoint::DeviceOutcome, host::llm::ModelState, host::testing::ActScript, obs::EventKind};

const WORKER: &str = "combined_conflict_commit_matrix::hard_kill_worker";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictOutcome {
    Applied,
    Rejected,
    Uncertain,
    /// Multi-round row entry marking a late round that completes text-only with no click.
    NoClick,
}

impl ConflictOutcome {
    fn raw(self) -> &'static str {
        match self {
            ConflictOutcome::Applied => "applied",
            ConflictOutcome::Rejected => "rejected",
            ConflictOutcome::Uncertain => "uncertain",
            ConflictOutcome::NoClick => unreachable!("NoClick has no terminal outcome"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            ConflictOutcome::Applied => "Applied",
            ConflictOutcome::Rejected => "Rejected",
            ConflictOutcome::Uncertain => "Uncertain",
            ConflictOutcome::NoClick => unreachable!("NoClick has no terminal outcome"),
        }
    }

    fn device(self) -> DeviceOutcome {
        match self {
            ConflictOutcome::Applied => DeviceOutcome::Applied,
            ConflictOutcome::Rejected => DeviceOutcome::Rejected,
            ConflictOutcome::Uncertain => DeviceOutcome::Uncertain,
            ConflictOutcome::NoClick => unreachable!("NoClick has no terminal outcome"),
        }
    }
}

#[derive(Clone, Copy)]
struct ConflictScenario {
    test_name: &'static str,
    env_key: &'static str,
    label: &'static str,
    temp_tag: &'static str,
    /// Number of earlier overlapping model rounds (1, 2 or 3); the winner is round + 1.
    late_rounds: u8,
    /// For one late round this is the list of clicks on that round (empty for the
    /// Draining text-only window); for multiple late rounds it has one entry per late
    /// round in round order, where `NoClick` marks a text-only round without a click.
    late_outcomes: &'static [ConflictOutcome],
    text_only: bool,
}

const SCENARIOS: &[ConflictScenario] = &[
    // Single late round, one click (and the text-only Draining window).
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_DIR", label: "combined", temp_tag: "conflict",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_rejected_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_REJECTED_DIR", label: "combined-conflict-rejected", temp_tag: "conflict-rej",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_UNCERTAIN_DIR", label: "combined-conflict-uncertain", temp_tag: "conflict-unc",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Uncertain], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_text_only_completed_draining_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TEXT_ONLY_DIR", label: "combined-conflict-text-only", temp_tag: "conflict-text-only",
        late_rounds: 1, late_outcomes: &[], text_only: true,
    },
    // Single late round with two clicks: nine terminal outcome combinations.
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_two_applied_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_DIR", label: "combined-conflict-two", temp_tag: "conflict-two",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_applied_rejected_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_REJ_DIR", label: "combined-conflict-rejected", temp_tag: "conflict-rej",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_applied_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_UNC_DIR", label: "combined-conflict-uncertain", temp_tag: "conflict-unc",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Uncertain], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_rejected_applied_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_REJ_APP_DIR", label: "combined-conflict-rejected-applied", temp_tag: "conflict-rej-app",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Rejected, ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_rejected_rejected_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_REJ_REJ_DIR", label: "combined-conflict-rejected-rejected", temp_tag: "conflict-rej-rej",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Rejected, ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_rejected_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_REJ_UNC_DIR", label: "combined-conflict-rejected-uncertain", temp_tag: "conflict-rej-unc",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Rejected, ConflictOutcome::Uncertain], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_uncertain_applied_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_UNC_APP_DIR", label: "combined-conflict-uncertain-applied", temp_tag: "conflict-unc-app",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Uncertain, ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_uncertain_rejected_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_UNC_REJ_DIR", label: "combined-conflict-uncertain-rejected", temp_tag: "conflict-unc-rej",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Uncertain, ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_late_completed_uncertain_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_UNC_UNC_DIR", label: "combined-conflict-uncertain-uncertain", temp_tag: "conflict-unc-unc",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Uncertain, ConflictOutcome::Uncertain], text_only: false,
    },
    // Single late round with three clicks: the #517 terminal Applied/Uncertain/Rejected window.
    ConflictScenario {
        test_name: "combined_winner_committed_late_three_clicks_committing_hardkill_recovers_coarse_model_round_without_replay",
        env_key: "HR_COMBINED_CONFLICT_THREE_CLICKS_DIR", label: "combined-conflict-three-clicks", temp_tag: "conflict-three-clicks",
        late_rounds: 1, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Uncertain, ConflictOutcome::Rejected], text_only: false,
    },
    // Two late rounds, one click each: all nine terminal outcome combinations.
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_applied_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_DIR", label: "combined-conflict-two-late", temp_tag: "conflict-two-late",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Uncertain], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_applied_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_AA_DIR", label: "combined-conflict-two-late-aa", temp_tag: "conflict-two-late-aa",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_applied_rejected_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_AR_DIR", label: "combined-conflict-two-late-ar", temp_tag: "conflict-two-late-ar",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_rejected_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_RA_DIR", label: "combined-conflict-two-late-ra", temp_tag: "conflict-two-late-ra",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Rejected, ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_rejected_rejected_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_RR_DIR", label: "combined-conflict-two-late-rr", temp_tag: "conflict-two-late-rr",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Rejected, ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_rejected_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_RU_DIR", label: "combined-conflict-two-late-ru", temp_tag: "conflict-two-late-ru",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Rejected, ConflictOutcome::Uncertain], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_uncertain_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_UA_DIR", label: "combined-conflict-two-late-ua", temp_tag: "conflict-two-late-ua",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Uncertain, ConflictOutcome::Applied], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_uncertain_rejected_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_UR_DIR", label: "combined-conflict-two-late-ur", temp_tag: "conflict-two-late-ur",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Uncertain, ConflictOutcome::Rejected], text_only: false,
    },
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_uncertain_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_UU_DIR", label: "combined-conflict-two-late-uu", temp_tag: "conflict-two-late-uu",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::Uncertain, ConflictOutcome::Uncertain], text_only: false,
    },
    // Three late rounds (Applied, Uncertain, Rejected), one click each.
    ConflictScenario {
        test_name: "combined_winner_committed_with_three_late_rounds_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_THREE_LATE_DIR", label: "combined-conflict-three-late", temp_tag: "conflict-three-late",
        late_rounds: 3, late_outcomes: &[ConflictOutcome::Applied, ConflictOutcome::Uncertain, ConflictOutcome::Rejected], text_only: false,
    },
    // Two late rounds where round 1 is text-only (no click) and round 2 has an Applied click.
    ConflictScenario {
        test_name: "combined_winner_committed_with_two_late_rounds_text_and_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay",
        env_key: "HR_COMBINED_CONFLICT_TWO_LATE_TEXT_APPLIED_DIR", label: "combined-conflict-two-late-text-applied", temp_tag: "conflict-two-late-text-applied",
        late_rounds: 2, late_outcomes: &[ConflictOutcome::NoClick, ConflictOutcome::Applied], text_only: false,
    },
];

struct ExpectedReceipt {
    label: &'static str,
    round: u64,
    effect_id: u64,
    outcome: ConflictOutcome,
}

fn click_phrase(s: &ConflictScenario, idx: usize) -> &'static str {
    if s.late_rounds == 1 && s.late_outcomes.len() == 1 {
        "late"
    } else {
        match idx {
            0 => "first late",
            1 => "second late",
            2 => "third late",
            _ => "late",
        }
    }
}

fn late_label(s: &ConflictScenario, idx: usize) -> &'static str {
    if s.late_rounds == 1 && s.late_outcomes.len() == 1 { "late" } else { click_phrase(s, idx) }
}

fn click_id(s: &ConflictScenario, idx: usize) -> String {
    if s.late_rounds == 1 {
        if s.late_outcomes.len() == 1 { "late-click".into() } else { format!("late-click-{}", idx + 1) }
    } else {
        format!("late-{}-click", idx + 1)
    }
}

fn click_round(s: &ConflictScenario, idx: usize) -> u64 {
    if s.late_rounds == 1 { 1 } else { idx as u64 + 1 }
}

fn click_effect(s: &ConflictScenario, idx: usize) -> u64 {
    if s.late_rounds == 1 { idx as u64 + 1 } else { 1 }
}

fn click_stream_index(s: &ConflictScenario, idx: usize) -> usize {
    if s.late_rounds == 1 { 0 } else { idx }
}

fn late_text(s: &ConflictScenario, idx: usize) -> String {
    if s.late_rounds == 1 { "uncommitted-late".into() } else { format!("uncommitted-late-{}", idx + 1) }
}

fn is_late_round(s: &ConflictScenario, round: Option<u64>) -> bool {
    matches!(round, Some(r) if r >= 1 && r <= s.late_rounds as u64)
}

fn act_script(outcome: ConflictOutcome, phrase: &str) -> ActScript {
    match outcome {
        ConflictOutcome::Applied => ActScript::applied(),
        ConflictOutcome::Rejected => ActScript::rejected(&format!("device rejected the {phrase} click")),
        ConflictOutcome::Uncertain => ActScript::uncertain(&format!("device returned uncertain for the {phrase} click")),
        ConflictOutcome::NoClick => unreachable!("NoClick has no device script"),
    }
}

fn expected_receipts(s: &ConflictScenario) -> Vec<ExpectedReceipt> {
    let mut receipts = vec![ExpectedReceipt {
        label: "winner",
        round: s.late_rounds as u64 + 1,
        effect_id: 1,
        outcome: ConflictOutcome::Applied,
    }];
    for (idx, outcome) in s.late_outcomes.iter().enumerate() {
        if *outcome == ConflictOutcome::NoClick {
            continue;
        }
        receipts.push(ExpectedReceipt {
            label: late_label(s, idx),
            round: click_round(s, idx),
            effect_id: click_effect(s, idx),
            outcome: *outcome,
        });
    }
    receipts
}

fn find_raw<'a>(records: &'a [serde_json::Value], expected: &ExpectedReceipt) -> &'a serde_json::Value {
    records
        .iter()
        .find(|r| r["round"] == json!(expected.round) && r["effect_id"] == json!(expected.effect_id))
        .unwrap_or_else(|| panic!("{} {} receipt persisted (round {}, effect {}): {records:?}", expected.label, expected.outcome.raw(), expected.round, expected.effect_id))
}

macro_rules! conflict_window_tests {
    ($($name:ident),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                run_case(stringify!($name));
            }
        )*
    };
}

conflict_window_tests!(
    combined_winner_committed_late_completed_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_rejected_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_text_only_completed_draining_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_two_applied_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_applied_rejected_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_applied_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_rejected_applied_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_rejected_rejected_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_rejected_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_uncertain_applied_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_uncertain_rejected_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_completed_uncertain_uncertain_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_late_three_clicks_committing_hardkill_recovers_coarse_model_round_without_replay,
    combined_winner_committed_with_two_late_rounds_applied_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_applied_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_applied_rejected_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_rejected_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_rejected_rejected_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_rejected_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_uncertain_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_uncertain_rejected_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_uncertain_uncertain_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_three_late_rounds_committing_hardkill_recovers_coarse_model_rounds_without_replay,
    combined_winner_committed_with_two_late_rounds_text_and_applied_committing_hardkill_recovers_coarse_model_rounds_without_replay,
);

#[test]
fn hard_kill_worker() {
    let Some((scenario, dir)) = SCENARIOS.iter().find_map(|s| {
        std::env::var(s.env_key).ok().map(|dir| (s, PathBuf::from(dir)))
    }) else {
        return;
    };
    run_worker(scenario, dir);
}

fn run_worker(s: &ConflictScenario, dir: PathBuf) {
    let late_rounds = s.late_rounds as usize;
    let winner_round = late_rounds as u64 + 1;
    let device = Arc::new(RecordingDevice::new(scene("https://example.com/combined", 1, 1)));
    device.hold_acts(true);
    let streams = Arc::new(Streams::default());
    let mut host = open_point(&dir, s.label, registry(), Some(streams.clone()), device.clone());
    let mut cfg = llm_flow_trigger(&["click"], "observe");
    cfg.schedule.max_inflight = Some(1 + s.late_rounds as u32);
    host.register(0, Ring::Reactor, Rights::ALL, Arc::new(cfg), NOW).unwrap();
    until(&mut host, NOW + 1, |h| h.scene().observed);

    // Late rounds start first and stay open while the winner round commits.
    let launch_gap = if s.late_rounds == 3 { 3 } else { 4 };
    let mut late_streams = Vec::new();
    for idx in 0..late_rounds {
        let launch_at = NOW + 10 + idx as u64 * launch_gap;
        deliver_flow(&mut host, launch_at);
        until(&mut host, launch_at + 1, |_| streams.0.lock().unwrap().len() == idx + 1);
        let late = streams.0.lock().unwrap()[idx].clone();
        assert!(late.send(TransportEvent::TextDelta(late_text(s, idx).into())));
        late_streams.push(late);
    }

    // Winner is the last overlapping round with an actual Applied click.
    deliver_flow(&mut host, NOW + 20);
    until(&mut host, NOW + 21, |_| streams.0.lock().unwrap().len() == late_rounds + 1);
    let winner = streams.0.lock().unwrap()[late_rounds].clone();
    assert!(winner.send(TransportEvent::TextDelta("committed-winner".into())));
    click_tool(&winner, "winner-click", 11, 21);
    assert!(winner.send(TransportEvent::Completed { usage: None }));
    until(&mut host, NOW + 22, |_| device.held_tickets().len() == 1);
    let winner_ticket = device.held_tickets()[0];
    assert!(device.answer_held(winner_ticket, ActScript::applied()), "answer winner held click as applied");
    until(&mut host, NOW + 23, |h| {
        h.bus().snapshot(0).iter().any(|e| e.kind == EventKind::RoundCommitted && e.round == Some(winner_round))
            && h.device_receipts().any(|r| r.outcome == DeviceOutcome::Applied && r.round == Some(winner_round))
    });
    assert!(host.archive_mut().await_writes(Duration::from_secs(5)), "winner archive branch writes visible before kill");
    assert_eq!(device.acts().len(), 1, "winner's applied click is the only action so far");

    // Late clicks receive their terminal device receipts; one late round with two
    // clicks reuses the same stream/round with effect ids 1 and 2, while multiple
    // late rounds use one stream per round and each round's own effect id 1.
    let late_click_count = s.late_outcomes.iter().filter(|o| **o != ConflictOutcome::NoClick).count();
    let mut tickets = vec![winner_ticket];
    for (idx, outcome) in s.late_outcomes.iter().enumerate() {
        let outcome = *outcome;
        if outcome == ConflictOutcome::NoClick {
            continue;
        }
        let phrase = click_phrase(s, idx);
        let click_at = NOW + 30 + idx as u64 * 2;
        let extra_same_round = s.late_rounds == 1 && late_click_count > 1;
        click_tool(&late_streams[click_stream_index(s, idx)], &click_id(s, idx), 11, 21);
        until(&mut host, click_at, |h| {
            h.pending_device_effects() == 1
                && device.held_tickets().len() == 1
                && (!extra_same_round || (
                    device.acts().len() == 2 + idx
                        && h.device_receipts().count() == 2 + idx
                        && h.device_receipts().any(|r| r.round == Some(1) && r.effect_id == idx as u64 + 1 && r.outcome == DeviceOutcome::Pending)
                ))
        });
        let ticket = device.held_tickets()[0];
        for prior in &tickets {
            assert_ne!(*prior, ticket, "distinct adapter tickets for winner and {phrase} clicks");
        }
        tickets.push(ticket);
        assert!(device.answer_held(ticket, act_script(outcome, phrase)), "answer {phrase} held click as {}", outcome.raw());
        let expected_round = click_round(s, idx);
        let expected_effect = click_effect(s, idx);
        until(&mut host, click_at + 1, |h| {
            h.pending_device_effects() == 0
                && h.device_receipts().any(|r| {
                    r.outcome == outcome.device()
                        && r.round == Some(expected_round)
                        && r.effect_id == expected_effect
                })
                && (!extra_same_round
                    || (device.held_tickets().is_empty() && h.device_receipts().count() == idx + 2))
        });
    }
    for (idx, late) in late_streams.iter().enumerate() {
        let label = late_label(s, idx);
        assert!(late.send(TransportEvent::Completed { usage: None }), "{label} model stream completes");
    }

    // First normal step drains Completed into Draining and clears granular
    // model_request descriptors; the next step collects the settled turns into
    // Committing. Text-only has no held click and is killed in Draining instead.
    let late_units = s.late_rounds.max(late_click_count as u8) as u64;
    let drain_at = NOW + 30 + 2 * late_units;
    if s.text_only {
        host.step(drain_at);
        for round in 1..=late_rounds as u64 {
            assert!(
                host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Draining),
                "late round {round} enters Draining after Completed: {:?}",
                host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
            );
        }
        assert!(
            !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && is_late_round(s, e.round)),
            "late round is not yet committed or aborted after draining Completed: {:?}",
            host.bus().snapshot(0).iter().filter(|e| is_late_round(s, e.round)).map(|e| e.kind.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(host.pending_device_effects(), 0, "text-only late round has no pending device effect");
        assert_eq!(device.acts().len(), 1, "only the winner click reached the device");
        assert!(!host.checkpoint_failed(), "checkpoint with only the winner Applied receipt and the Draining late round is valid");
        std::process::exit(74);
    }
    host.step(drain_at);
    for round in 1..=late_rounds as u64 {
        assert!(
            host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Draining),
            "late round {round} enters Draining after Completed: {:?}",
            host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
        );
    }
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && is_late_round(s, e.round)),
        "late rounds are not yet committed or aborted after draining Completed"
    );
    host.step(drain_at + 1);
    for round in 1..=late_rounds as u64 {
        assert!(
            host.llm_rounds().iter().any(|r| r.id.get() == round && r.state == ModelState::Committing),
            "late round {round} waits in Committing before the archive conflict refusal: {:?}",
            host.llm_rounds().iter().map(|r| (r.id.get(), r.state)).collect::<Vec<_>>()
        );
    }
    assert!(
        !host.bus().snapshot(0).iter().any(|e| (e.kind == EventKind::RoundAborted || e.kind == EventKind::RoundCommitted) && is_late_round(s, e.round)),
        "late rounds are still unaborted at the kill: {:?}",
        host.bus().snapshot(0).iter().filter(|e| is_late_round(s, e.round)).map(|e| (e.round, e.kind.to_string())).collect::<Vec<_>>()
    );
    assert_eq!(device.acts().len(), 1 + late_click_count, "winner and late clicks reached the device exactly once");
    assert!(!host.checkpoint_failed(), "checkpoint with terminal receipts and Committing late rounds is valid");
    // Exit without Drop/final flush or receipt: real hard kill after a normal
    // end-of-step write-ahead checkpoint containing the contested state.
    std::process::exit(74);
}

fn run_case(test_name: &str) {
    let scenario = SCENARIOS.iter().find(|s| s.test_name == test_name)
        .unwrap_or_else(|| panic!("unknown combined conflict scenario: {test_name}"));
    run_scenario(scenario);
}

fn run_scenario(s: &ConflictScenario) {
    let dir = temp_dir(s.temp_tag);
    spawn_child(WORKER, s.env_key, &dir, ChildExit::HardKillWindow);

    // Only durable state files are read here.
    let raw: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join("state.json")).expect("read durable state"),
    ).unwrap();
    let raw_records = raw["payload"]["pending"]["device_records"].as_array().expect("durable device_records").clone();
    let expected = expected_receipts(s);
    assert_eq!(raw_records.len(), expected.len(), "durable receipts before recovery: {raw_records:?}");
    let raw_all: Vec<&serde_json::Value> = expected.iter().map(|e| find_raw(&raw_records, e)).collect();
    let raw_winner = raw_all[0];
    let expected_session = raw_winner["id"]["session"].clone();
    for (raw_rec, exp) in raw_all.iter().zip(expected.iter()) {
        assert_eq!(raw_rec["outcome"], json!(exp.outcome.raw()), "{} click was answered {} before the kill: {raw_rec:?}", exp.label, exp.outcome.label());
        assert!(raw_rec["ticket"].as_u64().is_some(), "{} receipt has ticket: {raw_rec:?}", exp.label);
        assert_eq!(raw_rec["invocation"], serde_json::Value::Null);
        assert_eq!(raw_rec["effect_id"], json!(exp.effect_id), "{} effect id", exp.label);
        assert_eq!(raw_rec["id"]["session"], expected_session, "same host lineage session");
    }
    if expected.iter().all(|e| e.outcome == ConflictOutcome::Applied) {
        assert!(raw_records.iter().all(|r| r["outcome"] == "applied"), "all {} receipts are durable Applied records: {raw_records:?}", expected.len());
    }
    for i in 0..raw_all.len() {
        for j in (i + 1)..raw_all.len() {
            assert_ne!(raw_all[i]["ticket"], raw_all[j]["ticket"], "distinct adapter tickets");
            assert_ne!(raw_all[i]["id"], raw_all[j]["id"], "action ids differ by stream/round");
        }
    }

    // Each completed stream cleared its granular model_request descriptor, so every
    // still-live late round is persisted once as a coarse model_round.
    let raw_models = raw["payload"]["pending"]["model_rounds"].as_array().expect("durable model_rounds");
    assert_eq!(raw_models.len(), s.late_rounds as usize, "coarse pending model rounds at the kill: {raw_models:?}");
    for round in 1..=s.late_rounds as u64 {
        let raw_round = raw_models.iter().find(|m| m["round"] == json!(round))
            .unwrap_or_else(|| panic!("coarse model_round for round {round}: {raw_models:?}"));
        assert_eq!(raw_round["kind"], json!("model_round"));
        assert_eq!(raw_round["id"], json!(format!("round:{round}")));
        assert_eq!(raw_round["round"], json!(round));
        assert_eq!(raw_round["round_root"], json!(round));
        assert_eq!(raw_round["epoch"], json!(round));
        assert!(raw_round["trigger"].is_object(), "coarse model_round carries trigger attribution: {raw_models:?}");
    }
    let raw_dispatches = raw["payload"]["pending"]["dispatches"].as_array().expect("durable dispatches");
    assert!(raw_dispatches.iter().all(|d| d["kind"] != "model_request"), "completed stream cleared its model_request descriptor: {raw_dispatches:?}");
    let raw_effects = raw["payload"]["pending"]["device_effects"].as_array().expect("durable device_effects");
    assert!(raw_effects.is_empty(), "terminal effects settled, no pending device descriptor: {raw_effects:?}");

    let transport = Arc::new(ScriptedTransport::new(vec![vec![
        Step::Event(TransportEvent::FunctionArgsDone { call_id: "fresh-click".into(), name: "click".into(), arguments: r#"{"x":31,"y":41}"#.into() }),
        Step::Event(TransportEvent::Completed { usage: None }),
    ]]));
    let device = Arc::new(RecordingDevice::default());
    let mut host = open_point(&dir, s.label, registry(), Some(transport.clone()), device.clone());
    let t1 = host.harness().resolve("T1").expect("stable restored Trigger label");
    let report = host.recovery_report().expect("recover only durable files").clone();
    assert!(report.recovered && report.revision >= 1, "{report:?}");
    assert_eq!(host.kernel().state(t1).unwrap().status(), hyperreactor_kernel::contract::Status::Paused, "restored Trigger paused");

    // Winner archive head/chain survived durably and contains only winner text;
    // no completed late output was accepted into the archive.
    let head = host.archive().head(Some(t1)).expect("winner archived head durable");
    let prefix = serde_json::to_string(&host.archive().prefix(head).unwrap().items().collect::<Vec<_>>()).unwrap();
    assert!(prefix.contains("committed-winner"), "winner output in restored archive prefix: {prefix}");
    for idx in 0..s.late_rounds as usize {
        let late = late_text(s, idx);
        assert!(!prefix.contains(&late), "late completed output {late} is absent from restored archive prefix: {prefix}");
    }

    // Durable receipts keep their outcomes and original attribution.
    let records: Vec<_> = host.device_receipts().collect();
    assert_eq!(records.len(), expected.len(), "exactly winner + late receipts: {records:?}");
    let mut recs = Vec::new();
    for (i, exp) in expected.iter().enumerate() {
        let rec = records.iter()
            .find(|r| r.round == Some(exp.round) && r.effect_id == exp.effect_id)
            .unwrap_or_else(|| panic!("{} {} record round{} effect{}", exp.label, exp.outcome.raw(), exp.round, exp.effect_id));
        assert_eq!(rec.outcome, exp.outcome.device(), "{} {} receipt must stay {} after restart", exp.label, exp.outcome.label(), exp.outcome.label());
        assert_eq!(json!(rec.id), raw_all[i]["id"], "{} action_id unchanged by recovery", exp.label);
        assert_eq!(rec.ticket, raw_all[i]["ticket"].as_u64());
        assert_eq!(json!(rec.trigger), raw_all[i]["trigger"], "{} trigger attribution preserved", exp.label);
        assert_eq!(rec.effect_id, exp.effect_id);
        assert_eq!(rec.invocation, None);
        assert_eq!(rec.round, Some(exp.round));
        assert_eq!(rec.trigger, report.restored_triggers[0]);
        recs.push(rec);
    }
    let old_session = recs[0].id.session;
    for rec in &recs {
        assert_eq!(rec.id.session, old_session, "same host lineage session");
    }
    for i in 0..recs.len() {
        for j in (i + 1)..recs.len() {
            assert_ne!(recs[i].id, recs[j].id, "action ids distinct");
            assert_ne!(recs[i].ticket, recs[j].ticket, "adapter tickets distinct");
        }
    }

    // Recovery descriptors: each completed-but-uncommitted late round is reported
    // once as a coarse model_round; no receipt becomes a pending uncertain item.
    assert!(report.abandoned.is_empty(), "no abandoned items in combined window: {report:?}");
    assert!(report.uncertain.is_empty(), "terminal receipts never become pending uncertain items: {report:?}");
    assert_eq!(report.interrupted.len(), s.late_rounds as usize, "completed late model rounds interrupted: {report:?}");
    for round in 1..=s.late_rounds as u64 {
        let item = report.interrupted.iter().find(|i| i.round == Some(round))
            .unwrap_or_else(|| panic!("interrupted round {round}: {report:?}"));
        assert_eq!(item.kind, "model_round", "coarse model_round descriptor, not granular model_request: {item:?}");
        assert_eq!(item.id, format!("round:{round}"));
        assert_eq!(item.round, Some(round));
        assert_eq!(item.round_root, Some(round));
        assert_eq!(item.epoch, Some(round));
        assert_eq!(item.trigger, Some(report.restored_triggers[0].clone()));
    }

    // Paused recovery and explicit resume issue no action/model request.
    assert_eq!(host.pending_device_effects(), 0, "no old device effect rehydrated");
    assert!(host.rounds().is_empty() && host.llm_rounds().is_empty(), "no old rounds restored");
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 50_000), 0, "paused recovery ignores new delivery");
    host.step(NOW + 51_000);
    until(&mut host, NOW + 51_000, |h| h.scene().observed);
    assert_eq!(transport.requests().len(), 0, "paused step issues no model request");
    assert!(device.acts().is_empty(), "paused step issues no device action");
    assert_eq!(host.device_receipts().count(), expected.len(), "still exactly winner + late receipts");
    host.resume_recovered(t1).unwrap();
    host.step(NOW + 52_000);
    assert_eq!(transport.requests().len(), 0, "resume alone issues no model request/replay");
    assert!(device.acts().is_empty(), "resume alone issues no device action/replay");
    assert_eq!(host.device_receipts().count(), expected.len());

    // Fresh delivery: request prefix has winner and no completed late output; one
    // fresh action executes with a new action_id.session.
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "flow".into() }, NOW + 60_000), 1, "resumed Trigger accepts new delivery");
    wait_until(&mut host, NOW + 61_000, |h| {
        transport.requests().len() == 1
            && h.rounds().is_empty()
            && h.llm_rounds().is_empty()
            && h.device_receipts().count() == expected.len() + 1
            && device.acts().len() == 1
    }, "fresh delivery settles with one new applied click");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1, "only fresh model request; old model work not replayed");
    let input = serde_json::to_string(&requests[0].input).unwrap();
    assert!(input.contains("committed-winner"), "fresh request carries committed winner prefix: {input}");
    for idx in 0..s.late_rounds as usize {
        let late = late_text(s, idx);
        assert!(!input.contains(&late), "fresh request excludes late completed output {late}: {input}");
    }
    assert_eq!(device.acts().len(), 1, "only the fresh click executes");
    let after: Vec<_> = host.device_receipts().collect();
    assert_eq!(after.len(), expected.len() + 1, "old receipts retained plus one fresh receipt: {after:?}");
    for (rec, exp) in recs.iter().zip(expected.iter()) {
        assert!(after.contains(*rec), "old {} {} receipt remains queryable unchanged", exp.label, exp.outcome.raw());
    }
    let fresh = after.iter()
        .find(|r| !recs.iter().any(|old| old.id == r.id))
        .expect("new receipt distinct from old actions");
    assert_eq!(fresh.outcome, DeviceOutcome::Applied, "fresh action applied once: {fresh:?}");
    assert!(fresh.id.session > old_session, "new action_id.session > old lineage session");
    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Guard the convergence decision (issue #513): archive-conflict windows are rows in this
/// matrix, never new standalone files, and shared recovery helpers stay in support.rs.
/// This test runs with the existing recovery_process target in CI (`npm test`), so a new
/// per-combination file or duplicated local helper fails the normal test suite.
#[test]
fn recovery_matrix_guard_rejects_standalone_conflict_files_and_local_helpers() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/recovery_process");
    let mut conflict_files: Vec<String> = std::fs::read_dir(&dir)
        .expect("recovery_process directory must be readable")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("combined_conflict_commit") && name.ends_with(".rs"))
        .collect();
    conflict_files.sort();
    assert_eq!(
        conflict_files,
        vec!["combined_conflict_commit_matrix.rs".to_string()],
        "archive-conflict scenarios must extend SCENARIOS in combined_conflict_commit_matrix.rs, not add standalone files (issue #513)"
    );

    // These two legacy files predate the shared support/matrix harness; PR #525/rebases track
    // their migration. Every other recovery file must use support.rs or the matrix runner.
    let legacy = ["device_dispatch.rs", "combined_macro_step_then_applied_open.rs"];
    let helper_names = ["until", "wait_until", "deliver_flow", "click_tool", "temp_dir", "spawn_child"];
    let mut duplicates = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("recovery_process directory must be readable").filter_map(Result::ok) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue; };
        if !path.is_file() || !name.ends_with(".rs") || name == "support.rs" || legacy.contains(&name) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        for (line_no, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") { continue; }
            let Some(fn_pos) = trimmed.find("fn ") else { continue; };
            let rest = trimmed[fn_pos + 3..].trim_start();
            let name_end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
            let fname = &rest[..name_end];
            if helper_names.contains(&fname) && rest[name_end..].starts_with('(') {
                duplicates.push(format!("{name}:{}: {fname}", line_no + 1));
            }
        }
    }
    assert!(
        duplicates.is_empty(),
        "shared recovery helpers belong in support.rs; local copies found (issue #513): {duplicates:?}"
    );
}
