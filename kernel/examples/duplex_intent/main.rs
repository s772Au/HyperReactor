//! A local advisory classifier on the formal voice lane while another Trigger
//! is busy. Inputs, redirects and device are replay fixtures. No audio capture.
mod model;

use hyperreactor_kernel::{
    host::{
        Host, HostDeps, ManualClock, VoiceSubmission,
        config::HostConfig,
        registration::GroupSubscriptions,
        testing::{RecordingDevice, RecordingOutput},
    },
    obs::{EventKind, voice::{FinalQueryProgress, final_query_progress}},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::Event,
    voice::{VoiceAckKind, VoiceGate, VoiceIndication},
};
use model::{LABELS, Network, Score};
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

const START: u64 = 1_000_000;
const AGE: u64 = 100_000;
const MAX_EVAL_BYTES: u64 = 8 * 1024 * 1024;

struct Request(ModelRequest, CancelToken, EventSink);
struct Wire(SyncSender<Request>);
impl ModelTransport for Wire {
    fn stream_into(&self, req: ModelRequest, cancel: CancelToken, sink: EventSink) {
        if let Err(e) = self.0.try_send(Request(req, cancel, sink)) {
            let Request(_, _, sink) = match e {
                mpsc::TrySendError::Full(r) | mpsc::TrySendError::Disconnected(r) => r,
            };
            sink.send(TransportEvent::Failed {
                error: "replay unavailable".into(),
            });
        }
    }
}

impl Request {
    fn complete(&self, word: &str) -> [bool; 2] {
        [
            self.2.send(TransportEvent::TextDelta(word.into())),
            self.2.send(TransportEvent::Completed { usage: None }),
        ]
    }

    // The final marker belongs to the trusted local indication. It cannot
    // be inferred from a transcript string or invented by the model.
    fn read_final(&self, expected: &VoiceIndication, now: u64) -> Option<String> {
        if self.1.is_cancelled()
            || !expected.is_final()
            || now.checked_sub(expected.at_us())? >= AGE
        {
            return None;
        }
        let item = self.0.input.last()?;
        let payload: Value = serde_json::from_str(item["content"][0]["text"].as_str()?).ok()?;
        let data = &payload["voice_query"];
        let text = data["text"].as_str()?;
        if data["seq"] != expected.seq()
            || data["utterance_id"] != expected.utterance_id()
            || data["at_us"] != expected.at_us()
            || data["truncated"] != false
            || data["original_bytes"] != text.len()
            || expected.text() != Some(text)
        {
            return None;
        }
        Some(text.to_owned())
    }
}

fn config() -> HostConfig {
    let trigger = |channel: &str, class: &str| {
        json!({
            "ring":"reactor","rights":["fire","renew","commit","inference"],
            "source":{"kind":"external","external":{"channel":channel}},
            "target":{"kind":"llm"},
            "inference":{"protocol":"functions","effort":"none"},
            "input":{"blocks":[{"kind":"text","text":"Observe only."}],"tools":{"core":false}},
            "context":{"follow":false},"output":{"free_text":true},
            "limits":{"max_fires":10,"expires_at_us":100_000_000,"budget":{"rpm_class":class}},
            "lifecycle":{"renew_mode":"auto"}
        })
    };
    HostConfig::from_json_str(
        &json!({
            "device":{"url":"page.html"},
            "model":{"kind":"script","path":"unused.json","model":"local","provider":"local"},
            "kernel":{"slots":8,"admission":{"base_rpm":18,"hard_rpm":20,"voice_rpm":10,
                                            "concurrency":2,"voice_slots":1}},
            "voice":{"enabled":true,"max_pending":4},
            "triggers":[trigger("draft","shared"),trigger("voice","voice")]
        })
        .to_string(),
    )
    .unwrap()
}

fn receive(host: &mut Host, rx: &Receiver<Request>, now: u64) -> Request {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        host.step(now);
        if let Ok(r) = rx.try_recv() {
            return r;
        }
        assert!(Instant::now() < deadline, "model did not start");
        std::thread::yield_now();
    }
}

fn prepare(cfg: HostConfig) -> (Host, Arc<RecordingDevice>, Arc<ManualClock>, Receiver<Request>) {
    let device = Arc::new(RecordingDevice::default());
    let clock = Arc::new(ManualClock::new(START));
    let (tx, rx) = mpsc::sync_channel(3);
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    deps.model = Some(Arc::new(Wire(tx)));
    deps.output = Arc::new(RecordingOutput::new());
    (Host::new(cfg, deps), device, clock, rx)
}

fn fixture() -> (Host, Arc<RecordingDevice>, Arc<ManualClock>, Receiver<Request>) {
    let cfg = config();
    let planned = cfg.resolve(START).unwrap().triggers;
    let (mut host, device, clock, rx) = prepare(cfg);
    host.install_static_group(&planned, GroupSubscriptions::RejectOverlap, START)
        .expect("independent draft and voice channels");
    host.step(START);
    (host, device, clock, rx)
}

fn finish_rounds(host: &mut Host, now: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !host.rounds().is_empty() || !host.llm_rounds().is_empty() {
        host.step(now);
        assert!(Instant::now() < deadline, "rounds did not finish");
        std::thread::yield_now();
    }
}

fn replay(
    partial_text: &str,
    final_text: &str,
    score: impl FnOnce(&str) -> Option<Score>,
) -> Option<Score> {
    let (mut host, device, clock, rx) = fixture();
    let (started, drafts) = host.deliver_with_model_text(
        Event::ExternalChannel {
            channel: "draft".into(),
        },
        START,
    );
    assert_eq!(started, 1);
    let [draft_reply] = &drafts[..] else {
        panic!("expected one draft round");
    };
    let draft = receive(&mut host, &rx, START);
    let gate = VoiceGate::local();
    let old = host.voice_indication(
        gate.query_final(1, 11, "Previous question", None, START)
            .unwrap(),
        START,
    );
    assert_eq!(old.kind, VoiceAckKind::Accepted);
    assert!(old.round.is_some());
    let previous = receive(&mut host, &rx, START);

    // The first transcript arrives while the previous voice round occupies
    // its slot. Only the final correction should reach the readout.
    let at = clock.advance(10_000);
    let partial = gate.query(2, 12, partial_text, None, at).unwrap().with_exact_queue_bounds();
    let at = clock.advance(10_000);
    let latest = gate.query_final(3, 12, final_text, None, at).unwrap().with_exact_queue_bounds();
    let late = gate.query(4, 12, "An obsolete partial", None, at).unwrap();

    // This decision comes from the fixture. No model output calls VoiceGate.
    let redirect = gate.redirect(5, 13, &[11], at).unwrap();
    let control = host.voice_control_handle();
    let indications = [partial.clone(), latest.clone(), late, redirect];
    let receipts = std::thread::spawn(move || {
        indications.map(|ind| match control.submit_with_ack(ind).unwrap() {
            VoiceSubmission::Receipt(rx) => rx,
            _ => panic!("expected a voice receipt"),
        })
    })
    .join()
    .unwrap();
    // A successful post alone says nothing about admission or cancellation.
    for reply in &receipts {
        assert!(matches!(reply.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
    assert!(rx.try_recv().is_err());
    assert!(!previous.1.is_cancelled());
    host.step(at);
    let [queued, closed, refused, ack] = receipts.map(|reply| reply.try_recv().unwrap());
    assert_eq!(queued.kind, VoiceAckKind::Queued);
    assert_eq!(queued.text_bytes, Some(partial_text.len()));
    assert_eq!(queued.original_bytes, Some(partial_text.len()));
    assert!(!queued.truncated);
    assert_eq!(closed.kind, VoiceAckKind::Finalized);
    assert_eq!(closed.text_bytes, Some(final_text.len()));
    assert_eq!(closed.original_bytes, Some(final_text.len()));
    assert!(!closed.truncated);
    assert_eq!(refused.kind, VoiceAckKind::Rejected);
    assert_eq!(refused.reason.as_deref(), Some("utterance_finalized"));
    assert_eq!(ack.kind, VoiceAckKind::Redirected);
    assert_eq!(ack.superseded, [11]);
    assert!(previous.1.is_cancelled());
    // In this replay the redirected round has no outstanding effects.
    // Its receiver is already gone when we observe the redirect receipt.
    assert_eq!(previous.complete("stale"), [false, false]);
    let current = receive(&mut host, &rx, at);
    assert!(!draft.1.is_cancelled());
    assert!(current.read_final(&partial, at).is_none());
    assert!(current.read_final(&latest, at + AGE).is_none());
    assert!(current.read_final(&latest, at - 1).is_none());
    assert!(
        current
            .read_final(&gate.query_final(2, 12, final_text, None, at).unwrap(), at)
            .is_none()
    );
    assert!(
        current
            .read_final(&gate.query_final(3, 99, final_text, None, at).unwrap(), at)
            .is_none()
    );
    let text = current
        .read_final(&latest, at)
        .expect("final transcript unavailable");
    let result = score(&text);
    let advice = result
        .filter(|s| s.accepted)
        .map_or("defer", |s| LABELS[s.label]);
    assert_eq!(current.complete(advice), [true, true]);
    assert_eq!(draft.complete("independent"), [true, true]);

    finish_rounds(&mut host, at);
    assert!(rx.try_recv().is_err());
    assert_eq!(draft_reply.result.try_recv().unwrap().as_deref(), Ok("independent"));
    let events = host.bus().snapshot(0);
    assert_eq!(
        final_query_progress(&old, &events),
        Some(FinalQueryProgress::Aborted(old.round.unwrap()))
    );
    let Some(FinalQueryProgress::Committed(current_round)) = final_query_progress(&closed, &events)
    else {
        panic!("final revision did not commit");
    };
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == EventKind::RoundAborted && e.round == old.round)
            .count(),
        1
    );
    let commits = events
        .iter()
        .filter(|e| e.kind == EventKind::RoundCommitted)
        .collect::<Vec<_>>();
    assert_eq!(commits.len(), 2);
    assert!(commits.iter().any(|e| e.round == Some(current_round)));
    assert_ne!(commits[0].trigger, commits[1].trigger);
    assert_ne!(commits[0].round, commits[1].round);
    assert!(commits.iter().all(|e| e.round != old.round));
    assert!(!events.iter().any(|e| e.kind == EventKind::Estop));
    assert!(device.acts().is_empty());
    println!(
        "{}",
        json!({"advice":advice,"committed":commits.len(),"cancelled":ack.superseded,"effects":0})
    );
    host.shutdown();
    result
}

/// Scores a `label<TAB>text` file with the loaded model and reports decision
/// counts without running a Host. Only accepted predictions count as decisions;
/// threshold defer and turns with no supported features are abstentions
/// (`unsupported_turns` is their subset). The confusion matrix has true rows in
/// `LABELS` order and prediction columns `stop, redirect, query, none, abstain`.
/// `missed_stops` are true `stop` turns answered with another accepted label;
/// `false_interruptions` are non-`stop` turns answered `stop`; `missed_redirects`
/// and `wrong_redirects` are the two redirect error directions. This measures the
/// supplied rows only, not accuracy on other data.
fn evaluate(net: &Network, source: &str) -> Result<Value, &'static str> {
    let mut confusion = [[0u32; 5]; 4];
    let mut turns = 0u32;
    let mut unsupported = 0u32;
    for line in source.lines() {
        if line.is_empty() {
            return Err("empty evaluation row");
        }
        let (label, text) = line
            .split_once('\t')
            .ok_or("evaluation row needs label<TAB>text")?;
        let true_label = LABELS
            .iter()
            .position(|candidate| *candidate == label)
            .ok_or("unknown evaluation label")?;
        let characters = text.chars().count();
        if !(1..=128).contains(&characters)
            || text.chars().any(|character| {
                character.is_control() || ('\u{80}'..='\u{9f}').contains(&character)
            })
        {
            return Err("evaluation text must be 1-128 control-free characters");
        }
        let prediction = match net.score(text) {
            Some(score) if score.accepted => score.label,
            Some(_) => 4,
            None => {
                unsupported += 1;
                4
            }
        };
        confusion[true_label][prediction] += 1;
        turns += 1;
    }
    if turns == 0 {
        return Err("evaluation needs at least one row");
    }
    let missed_stops = confusion[0][1..4].iter().sum::<u32>();
    let false_interruptions = confusion[1..4].iter().map(|row| row[0]).sum::<u32>();
    let missed_redirects = confusion[1][0] + confusion[1][2] + confusion[1][3];
    let wrong_redirects = confusion[0][1] + confusion[2][1] + confusion[3][1];
    let abstentions = confusion.iter().map(|row| row[4]).sum::<u32>();
    let correct = (0..4).map(|label| confusion[label][label]).sum::<u32>();
    Ok(json!({
        "labels": LABELS,
        "predictions": ["stop", "redirect", "query", "none", "abstain"],
        "turns": turns,
        "confusion": confusion,
        "correct": correct,
        "missed_stops": missed_stops,
        "false_interruptions": false_interruptions,
        "missed_redirects": missed_redirects,
        "wrong_redirects": wrong_redirects,
        "abstentions": abstentions,
        "unsupported_turns": unsupported,
    }))
}

fn read_eval(path: &Path) -> Result<String, &'static str> {
    let file = std::fs::File::open(path).map_err(|_| "open evaluation file")?;
    let mut bytes = Vec::new();
    file.take(MAX_EVAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "read evaluation file")?;
    if bytes.len() as u64 > MAX_EVAL_BYTES {
        return Err("evaluation file too large");
    }
    String::from_utf8(bytes).map_err(|_| "expected UTF-8 evaluation file")
}

fn input<const N: usize>(reader: impl Read) -> Result<[String; N], &'static str> {
    let mut bytes = Vec::new();
    // 128 Unicode scalar values and CRLF per line, plus one overflow byte.
    let bound = N * (128 * 4 + 2);
    reader
        .take((bound + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "read replay input")?;
    if bytes.len() > bound {
        return Err("replay input too long");
    }
    let raw = std::str::from_utf8(&bytes).map_err(|_| "expected UTF-8")?;
    let mut lines = raw.lines();
    let mut out = std::array::from_fn(|_| String::new());
    for slot in &mut out {
        let line = lines.next().ok_or("missing replay line")?;
        if line.trim().is_empty()
            || line.chars().count() > 128
            || line
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err("expected nonempty lines of at most 128 characters each");
        }
        *slot = line.to_owned();
    }
    if lines.next().is_some() {
        return Err("extra replay line");
    }
    Ok(out)
}

fn main() -> Result<(), &'static str> {
    const USAGE: &str = "usage: duplex_intent [WEIGHTS] [--stdin | --revisions]\n       duplex_intent WEIGHTS --evaluate FILE";
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    let (weights, mode) = match first {
        Some(flag) if flag == "--revisions" || flag == "--stdin" || flag == "--evaluate" => {
            (None, Some(flag))
        }
        path => (path, args.next()),
    };
    let evaluate_path = match &mode {
        Some(flag) if flag.to_str() == Some("--evaluate") => Some(args.next().ok_or(USAGE)?),
        _ => None,
    };
    if args.next().is_some() {
        return Err(USAGE);
    }
    let net = weights
        .map(PathBuf::from)
        .map(|p| Network::load(&p))
        .transpose()?;
    if let Some(path) = evaluate_path {
        let net = net.as_ref().ok_or("evaluation requires weights")?;
        let source = read_eval(Path::new(&path))?;
        println!("{}", evaluate(net, &source)?);
        return Ok(());
    }
    let [partial, message] = match mode {
        None => ["Stop".to_owned(), "Don't stop, keep explaining.".to_owned()],
        Some(m) if m == "--stdin" => {
            let [message] = input(io::stdin().lock())?;
            ["Stop".to_owned(), message]
        }
        Some(m) if m == "--revisions" => input(io::stdin().lock())?,
        _ => return Err(USAGE),
    };
    let result = replay(&partial, &message, |text| net.as_ref()?.score(text));
    if let Some(s) = result {
        println!(
            "{}",
            json!({"candidate":LABELS[s.label],"probability":s.probability})
        );
    }
    Ok(())
}

#[test]
fn static_voice_group_validates_its_own_members_before_taking_slots() {
    use hyperreactor_kernel::host::registration::StaticGroupError;

    let mut cfg = config();
    cfg.triggers[0]["root_grants"] = json!([{"holder":"self","target":"T2","right":"get"}]);
    let mut plans = cfg.resolve(START).unwrap().triggers;
    let (mut host, device, _, rx) = prepare(cfg);
    let before = host.live_handles();
    let policy = GroupSubscriptions::RejectOverlap;
    // A subset must not borrow a similarly named instance in the host.
    let peer = host.register_planned(&plans[1], START).unwrap();
    assert!(matches!(
        host.install_static_group(&plans[..1], policy, START),
        Err(StaticGroupError::Grant { index: 0, position: 0, .. })
    ));
    plans[1].managed = true;
    assert_eq!(
        host.install_static_group(&plans, policy, START),
        Err(StaticGroupError::Managed { index: 1 })
    );
    plans[1].managed = false;
    plans[1].id = plans[0].id.clone();
    assert_eq!(
        host.install_static_group(&plans, policy, START),
        Err(StaticGroupError::InvalidId { index: 1 })
    );
    assert_eq!(host.kernel().voice_binding(), Some(peer));
    assert_eq!(host.live_handles().len(), before.len() + 1);
    assert!(rx.try_recv().is_err() && device.acts().is_empty());
}

#[test]
fn a_refused_root_releases_the_voice_group_for_immediate_reuse() {
    use hyperreactor_kernel::host::registration::StaticGroupError;

    let mut cfg = config();
    cfg.triggers[0]["root_grants"] = json!([
        {"holder":"self","target":"T2","right":"get","level":"manage"},
        {"holder":"T2","target":"self","right":"read"}
    ]);
    let mut plans = cfg.resolve(START).unwrap().triggers;
    let (mut host, device, _, rx) = prepare(cfg);
    let before = host.live_handles();
    let policy = GroupSubscriptions::RejectOverlap;
    let original = std::mem::replace(&mut plans[0].grants[1].op, "unknown".into());
    assert!(matches!(
        host.install_static_group(&plans, policy, START),
        Err(StaticGroupError::Grant { index: 0, position: 1, .. })
    ));
    assert_eq!(host.live_handles(), before);
    assert_eq!(host.kernel().voice_binding(), None);

    // No Host step or budget cleanup by the caller. Configuration IDs still
    // point to this install after a retry in reverse slice order.
    plans[0].grants[1].op = original;
    plans.reverse();
    let handles = host.install_static_group(&plans, policy, START).unwrap();
    let (voice, draft) = (handles[0], handles[1]);
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    assert!(host.harness().has(draft, voice, "@get"));
    assert!(host.harness().has(voice, draft, "read"));
    assert!(!host.harness().has(voice, draft, "@read"));
    host.step(START);
    assert_eq!(host.kernel().voice_binding(), Some(voice));
    assert!(host.harness().has(draft, voice, "@get"));
    let created: Vec<_> = host.bus().snapshot(0).into_iter()
        .filter(|event| event.kind == EventKind::TriggerCreated)
        .filter_map(|event| event.trigger)
        .filter(|h| h.slot() == voice.slot() || h.slot() == draft.slot())
        .collect();
    assert_eq!(created.len(), 4);
    assert_eq!(&created[2..], &[voice, draft]);
    assert_ne!(created[0], draft);
    assert_ne!(created[1], voice);
    assert!(!host.harness().has(created[0], created[1], "@get"), "refused group kept a grant");
    assert!(rx.try_recv().is_err() && device.acts().is_empty());
}

#[test]
fn the_final_turn_cannot_be_silently_cut_or_joined() {
    assert_eq!(input::<1>("先别停。\r\n".as_bytes()).unwrap(), ["先别停。"]);
    for bad in [
        "\n".to_string(),
        "a\nb".into(),
        "a\u{2028}b".into(),
        "a\u{2029}b".into(),
        "a\0b".into(),
        "a".repeat(129),
        "说".repeat(129),
        "🗨".repeat(129),
    ] {
        assert!(input::<1>(bad.as_bytes()).is_err());
    }
    assert!(input::<1>([0xff].as_slice()).is_err());
    assert!(input::<1>("🗨".repeat(128).as_bytes()).is_ok());
}

#[test]
fn advice_is_data_while_a_trusted_redirect_only_cancels_the_old_voice_round() {
    let s = replay("Stop", "A final correction.", |text| {
        assert_eq!(text, "A final correction.");
        Some(Score {
            label: 0,
            probability: 1.,
            accepted: true,
        })
    })
    .unwrap();
    assert!(s.accepted);
}

#[test]
fn revisions_need_two_complete_bounded_lines() {
    let wide = "🗨".repeat(128);
    let limit = format!("{wide}\r\n{wide}\r\n");
    assert_eq!(input::<2>(limit.as_bytes()).unwrap(), [wide.clone(), wide]);
    for bad in [
        "one".to_owned(),
        "one\n".into(),
        "one\ntwo\n\n".into(),
        "one\ntwo\nthree".into(),
        "one\ntwo\r".into(),
        "one\r\r\ntwo".into(),
        " \ntwo".into(),
        "one\n \n".into(),
        "one\ntwo\u{2028}three".into(),
        format!("{}\ntwo", "a".repeat(129)),
        format!("one\n{}", "说".repeat(129)),
        format!("{limit}x"),
    ] {
        assert!(input::<2>(bad.as_bytes()).is_err());
    }
    assert!(input::<2>(b"one\n\xff".as_slice()).is_err());
}

#[test]
fn the_same_partial_can_lead_to_opposite_final_meanings() {
    for expected in ["先停一下。", "先停一下这句话是例子，请继续。"] {
        let source = format!("先停一下\r\n{expected}");
        let [start, end] = input(source.as_bytes()).unwrap();
        let mut calls = 0;
        replay(&start, &end, |delivered| {
            calls += 1;
            assert_eq!(delivered, expected);
            None
        });
        assert_eq!(calls, 1);
    }
}

#[test]
fn evaluation_counts_directions_and_abstentions_without_running_the_host() {
    const WIDTH: usize = 16_384;
    const HEADER: usize = 24;
    let weights = |label: usize, threshold: f32| -> Network {
        let n = (WIDTH + 1) * 4;
        let mut bytes = b"HRTI0001".to_vec();
        bytes.extend((WIDTH as u32).to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(1f32.to_le_bytes());
        bytes.extend(threshold.to_le_bytes());
        bytes.resize(HEADER + 4 * n, 0);
        let at = HEADER + 4 * (WIDTH * 4 + label);
        bytes[at..at + 4].copy_from_slice(&20f32.to_le_bytes());
        Network::parse(&bytes).expect("valid synthetic linear weights")
    };

    let query = weights(2, 0.5);
    let report = evaluate(
        &query,
        "stop\tpause\nredirect\tswitch\nquery\twhat\nnone\tok\n",
    )
    .unwrap();
    assert_eq!(report["turns"], json!(4));
    assert_eq!(report["correct"], json!(1));
    assert_eq!(report["missed_stops"], json!(1));
    assert_eq!(report["missed_redirects"], json!(1));
    assert_eq!(report["wrong_redirects"], json!(0));
    assert_eq!(report["false_interruptions"], json!(0));
    assert_eq!(report["abstentions"], json!(0));
    assert_eq!(report["unsupported_turns"], json!(0));
    assert_eq!(
        report["confusion"],
        json!([
            [0, 0, 1, 0, 0],
            [0, 0, 1, 0, 0],
            [0, 0, 1, 0, 0],
            [0, 0, 1, 0, 0]
        ])
    );

    let stop = weights(0, 0.5);
    let report = evaluate(&stop, "stop\tpause\nquery\tstop now\nnone\t…\n").unwrap();
    assert_eq!(report["correct"], json!(1));
    assert_eq!(report["false_interruptions"], json!(1));
    assert_eq!(report["abstentions"], json!(1));
    assert_eq!(report["unsupported_turns"], json!(1));
    assert_eq!(
        report["confusion"],
        json!([
            [1, 0, 0, 0, 0],
            [0, 0, 0, 0, 0],
            [1, 0, 0, 0, 0],
            [0, 0, 0, 0, 1]
        ])
    );

    let redirect = weights(1, 0.5);
    let report = evaluate(&redirect, "query\texplain\nnone\tyes\n").unwrap();
    assert_eq!(report["wrong_redirects"], json!(2));
    assert_eq!(report["missed_stops"], json!(0));

    let default_threshold = weights(0, 1.0);
    let report = evaluate(&default_threshold, "stop\tpause\n").unwrap();
    assert_eq!(report["correct"], json!(0));
    assert_eq!(report["missed_stops"], json!(0));
    assert_eq!(report["abstentions"], json!(1));
}

#[test]
fn evaluation_rejects_malformed_rows_and_reads_bounded_files() {
    let net = {
        const WIDTH: usize = 16_384;
        const HEADER: usize = 24;
        let n = (WIDTH + 1) * 4;
        let mut bytes = b"HRTI0001".to_vec();
        bytes.extend((WIDTH as u32).to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(1f32.to_le_bytes());
        bytes.extend(1f32.to_le_bytes());
        bytes.resize(HEADER + 4 * n, 0);
        Network::parse(&bytes).unwrap()
    };
    for bad in [
        "",
        "stop\n",
        "\tpause\n",
        "stop\t\n",
        "unknown\tpause\n",
        "stop\tpause\textra\n",
        "stop\tpause\rx\n",
        "stop\tbad\u{0000}text\n",
    ] {
        assert!(evaluate(&net, bad).is_err(), "must reject {bad:?}");
    }
    let long = format!("query\t{}\n", "a".repeat(129));
    assert!(evaluate(&net, &long).is_err());
    let punctuation = evaluate(&net, "query\t?!\n").unwrap();
    assert_eq!(punctuation["abstentions"], json!(1));
    assert_eq!(punctuation["unsupported_turns"], json!(1));

    let path =
        std::env::temp_dir().join(format!("hr-duplex-intent-eval-{}.tsv", std::process::id()));
    std::fs::write(&path, "stop\tpause\nquery\tstop now\n").unwrap();
    let source = read_eval(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(source.lines().count(), 2);
    assert!(read_eval(Path::new("missing-duplex-intent-eval.tsv")).is_err());
}

#[test]
fn an_idle_slot_can_dispatch_a_partial_before_the_correction() {
    for post_partial in [true, false] {
        let (mut host, device, clock, rx) = fixture();
        let gate = VoiceGate::local();
        let start = gate.query(1, 12, "先停一下", None, START).unwrap();
        if post_partial {
            assert_eq!(host.voice_indication(start, START).kind, VoiceAckKind::Accepted);
        }
        let now = clock.advance(10_000);
        let end = gate.query_final(2, 12, "先停一下这句话是例子，请继续。", None, now).unwrap();
        let ack = host.voice_indication(end.clone(), now);
        let mut request = receive(&mut host, &rx, now);
        if post_partial {
            assert_eq!(ack.kind, VoiceAckKind::Duplicate);
            assert!(request.read_final(&end, now).is_none());
        } else {
            assert_eq!(ack.kind, VoiceAckKind::Accepted);
            assert_eq!(request.read_final(&end, now).as_deref(), end.text());
            let field = &mut request.0.input.last_mut().unwrap()["content"][0]["text"];
            let mut body: Value = serde_json::from_str(field.as_str().unwrap()).unwrap();
            body["voice_query"]["original_bytes"] = json!(end.text().unwrap().chars().count());
            *field = Value::String(body.to_string());
            assert!(request.read_final(&end, now).is_none());
        }
        assert_eq!(request.complete("defer"), [true, true]);
        finish_rounds(&mut host, now);
        let events = host.bus().snapshot(0);
        let progress = final_query_progress(&ack, &events);
        if post_partial {
            assert_eq!(progress, None);
        } else {
            assert_eq!(progress, Some(FinalQueryProgress::Committed(ack.round.unwrap())));
        }
        assert_eq!(events.iter().filter(|e| e.kind == EventKind::RoundCommitted).count(), 1);
        assert!(rx.try_recv().is_err());
        assert!(device.acts().is_empty());
        host.shutdown();
    }
}
