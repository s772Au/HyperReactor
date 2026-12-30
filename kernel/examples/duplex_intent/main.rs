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
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

const START: u64 = 1_000_000;
const AGE: u64 = 100_000;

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

fn replay(final_text: &str, score: impl FnOnce(&str) -> Option<Score>) -> Option<Score> {
    let device = Arc::new(RecordingDevice::default());
    let clock = Arc::new(ManualClock::new(START));
    let (tx, rx) = mpsc::sync_channel(3);
    let mut deps = HostDeps::new(device.clone());
    deps.clock = clock.clone();
    deps.model = Some(Arc::new(Wire(tx)));
    deps.output = Arc::new(RecordingOutput::new());
    let cfg = config();
    let planned = cfg.resolve(START).unwrap().triggers;
    let mut host = Host::new(cfg, deps);
    host.register_planned_group(&planned, GroupSubscriptions::RejectOverlap, START)
        .expect("independent draft and voice channels");
    host.step(START);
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
    let partial = gate.query(2, 12, "Stop", None, at).unwrap().with_exact_queue_bounds();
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
    assert_eq!(queued.text_bytes, Some("Stop".len()));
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while !host.rounds().is_empty() || !host.llm_rounds().is_empty() {
        host.step(at);
        assert!(Instant::now() < deadline, "rounds did not finish");
        std::thread::yield_now();
    }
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

fn input(reader: impl Read) -> Result<String, &'static str> {
    let mut bytes = Vec::new();
    // 128 Unicode scalar values, optional CRLF and one overflow byte.
    reader
        .take(515)
        .read_to_end(&mut bytes)
        .map_err(|_| "read replay input")?;
    let raw = std::str::from_utf8(&bytes).map_err(|_| "expected UTF-8")?;
    let line = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(raw);
    if line.trim().is_empty()
        || line.chars().count() > 128
        || line
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err("expected one nonempty line of at most 128 characters");
    }
    Ok(line.to_owned())
}

fn main() -> Result<(), &'static str> {
    let mut args = std::env::args_os().skip(1);
    let net = args
        .next()
        .map(PathBuf::from)
        .map(|p| Network::load(&p))
        .transpose()?;
    let message = match args.next() {
        None => "Don't stop, keep explaining.".to_owned(),
        Some(mode) if mode == "--stdin" && args.next().is_none() => input(io::stdin().lock())?,
        _ => return Err("usage: duplex_intent [WEIGHTS [--stdin]]"),
    };
    let result = replay(&message, |text| net.as_ref()?.score(text));
    if let Some(s) = result {
        println!(
            "{}",
            json!({"candidate":LABELS[s.label],"probability":s.probability})
        );
    }
    Ok(())
}

#[test]
fn the_final_turn_cannot_be_silently_cut_or_joined() {
    assert_eq!(input("先别停。\r\n".as_bytes()).unwrap(), "先别停。");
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
        assert!(input(bad.as_bytes()).is_err());
    }
    assert!(input([0xff].as_slice()).is_err());
    assert!(input("🗨".repeat(128).as_bytes()).is_ok());
}

#[test]
fn advice_is_data_while_a_trusted_redirect_only_cancels_the_old_voice_round() {
    let s = replay("A final correction.", |text| {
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
