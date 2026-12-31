//! Run with and without an optional reaction while a draft is streaming.
//! No microphone, provider, browser or OS input. All routing belongs to Host.
use hyperreactor_kernel::{
    Handle, Rights, Ring,
    contract::{
        TriggerConfig,
        config::{EditOp, Protocol, RpmClass, SignalSpec, SourceKind},
    },
    entries::Access,
    host::{
        Host, HostDeps,
        config::{AdmissionConfig, HostConfig, PlannedTrigger},
        program::{Body, EntrySpec, ProgramCtx, ProgramError, ProgramSpec},
        registration::{
            GroupRegistrationError as MountError, GroupRetirementError, GroupSubscriptions,
        },
        testing::{
            RecordingDevice,
            perf::{self, Probe, ProbeClock},
        },
    },
    obs::{EventKind, voice::{FinalQueryProgress, final_query_progress}},
    programs::{Limits, Policy},
    transport::{CancelToken, EventSink, ModelRequest, ModelTransport, TransportEvent},
    triggers::{Event, RegisterError},
    voice::{VoiceAckKind, VoiceGate},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::Duration,
};

const EXCHANGE: [(&str, &str); 3] = [
    ("How far along is the draft?", "Still drafting."),
    ("Can I send another note?", "Yes, the inbox is open."),
    ("Is the indicator back?", "Yes, it is back."),
];
const REPLY_READY: &str = "reply-ready";
const HIGHLIGHT: &str = "highlight";

// The script holds two streams open at explicit boundaries, without sleeps.
#[derive(Default)]
struct Script {
    draft: OnceLock<EventSink>,
    indicator: Mutex<Option<EventSink>>,
    summary: Option<&'static str>,
    first_item: OnceLock<Value>,
    queued: Option<OnceLock<(Value, EventSink)>>,
}

impl ModelTransport for Script {
    fn stream_into(&self, request: ModelRequest, _: CancelToken, sink: EventSink) {
        let input = json!(request.input).to_string();
        if request.model != "input" {
            assert!(
                EXCHANGE
                    .iter()
                    .all(|(q, a)| !input.contains(q) && !input.contains(a))
            );
            assert!(self.summary.is_none_or(|text| !input.contains(text)));
        }
        match request.model.as_str() {
            "draft" => {
                assert!(sink.send(TransportEvent::TextDelta("Chapter one".into())));
                assert!(self.draft.set(sink).is_ok());
            }
            "peer" => {
                assert!(sink.send(TransportEvent::TextDelta("Still active.".into())));
                assert!(sink.send(TransportEvent::Completed { usage: None }));
            }
            "input" => {
                let item = request.input.last().unwrap();
                let data: Value =
                    serde_json::from_str(item["content"][0]["text"].as_str().unwrap()).unwrap();
                let id = data["voice_query"]["utterance_id"].as_u64().unwrap();
                let (question, answer) = EXCHANGE[id as usize - 1];
                assert_eq!(data["voice_query"]["text"], question);
                assert_eq!(
                    input.contains(EXCHANGE[0].1),
                    id >= 2 && self.summary.is_none()
                );
                if let Some(summary) = self.summary {
                    if id == 1 {
                        assert!(!input.contains(summary));
                        self.first_item.set(request.input[0].clone()).unwrap();
                    } else {
                        // The first unit can be reused. The edited unit and
                        // the current input follow it, then the new query.
                        assert_eq!(request.input.len(), 4);
                        let fixed = self.first_item.get().unwrap();
                        assert_eq!(&request.input[0], fixed);
                        assert_eq!(
                            request.input[1],
                            json!({"role": "user", "content": summary})
                        );
                        assert_eq!(&request.input[2], fixed);
                        assert!(!input.contains(EXCHANGE[0].0));
                    }
                }
                if id == 2
                    && let Some(queued) = &self.queued
                {
                    // Keep the second request open while the application handles
                    // the first commit and optionally unloads its listener.
                    assert!(queued.set((json!(request.input), sink)).is_ok());
                    return;
                }
                assert!(sink.send(TransportEvent::TextDelta(answer.into())));
                assert!(sink.send(TransportEvent::Completed { usage: None }));
            }
            "indicator" => {
                assert!(sink.send(TransportEvent::FunctionArgsDone {
                    call_id: "indicator".into(),
                    name: "hold_key".into(),
                    arguments: json!({"text":"Shift"}).to_string(),
                }));
                assert!(self.indicator.lock().unwrap().replace(sink).is_none());
            }
            _ => panic!("unexpected model"),
        }
    }
}

struct LateSignal {
    resume: Mutex<mpsc::Receiver<()>>,
    refused: mpsc::Sender<bool>,
}

fn coordinator(deliveries: Arc<Mutex<Vec<usize>>>, late: Option<LateSignal>) -> ProgramSpec {
    let limits = Limits {
        concurrency: 1.try_into().unwrap(),
        pending_per_trigger: 1.try_into().unwrap(),
        default: Policy::Ordered,
        rights: Rights::FIRE | Rights::RUN | Rights::SIGNAL,
    };
    let rights = limits.rights;
    ProgramSpec::new(17, limits).entry(EntrySpec {
        name: "relay".into(),
        access: Access::Exclusive,
        default: Policy::Ordered,
        rights,
        body: Body::Thread(Arc::new(move |ctx: &mut ProgramCtx| {
            if ctx.sender().is_some() || ctx.args().is_some() {
                return Err("expected a payload-free host event".into());
            }
            let count = ctx
                .signal(HIGHLIGHT, Value::Null)
                .map_err(|e| format!("{e:?}"))?;
            deliveries.lock().unwrap().push(count);
            if let Some(probe) = &late {
                // The application chooses exactly when this invocation retries.
                probe
                    .resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|e| format!("relay was never released: {e}"))?;
                let cancelled = ctx.cancelled();
                let result = ctx.signal(HIGHLIGHT, Value::Null);
                probe
                    .refused
                    .send(cancelled && result == Err(ProgramError::Cancelled))
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })),
    })
}

fn model(name: &str, tool: Option<&str>) -> TriggerConfig {
    let mut c = perf::model_trigger(None, name, Protocol::Functions, name, vec![], 1, name);
    c.input.tools.core = false;
    c.input.tools.tail = tool.into_iter().map(str::to_owned).collect();
    c.output.free_text = true;
    c
}

fn indicator() -> Arc<TriggerConfig> {
    let mut c = model("indicator", Some("hold_key"));
    c.source.kind = SourceKind::Signal;
    c.source.external = None;
    c.source.signal = Some(SignalSpec {
        name: HIGHLIGHT.into(),
    });
    Arc::new(c)
}

fn revoke(host: &mut Host, handle: Handle) -> bool {
    host.kernel_mut()
        .revoke(None, handle, Rights::ALL, |_, _, _| true)
}

fn plan(
    slot: usize,
    ring: Ring,
    rights: Rights,
    config: Arc<TriggerConfig>,
) -> PlannedTrigger {
    PlannedTrigger {
        index: slot,
        slot,
        id: format!("T{}", slot + 1),
        ring,
        rights,
        config,
        grants: vec![],
        managed: false,
        management: false,
        execution: Default::default(),
        clearance: 0,
        content_classes: Default::default(),
    }
}

fn mount_reaction(
    host: &mut Host,
    now: u64,
    policy: GroupSubscriptions,
) -> Result<(Handle, Handle), MountError> {
    let plans = [
        plan(
            2,
            Ring::Supervisor,
            Rights::FIRE | Rights::RUN | Rights::SIGNAL,
            Arc::new(perf::external_program(17, "relay", REPLY_READY, None)),
        ),
        plan(
            3,
            Ring::Reactor,
            Rights::FIRE | Rights::INFERENCE | Rights::HID,
            indicator(),
        ),
    ];
    if policy == GroupSubscriptions::Shared {
        host.check_group_dispatch_order(&plans)?;
    }
    let handles = host.register_planned_group(&plans, policy, now)?;
    Ok((handles[0], handles[1]))
}

// Check both live and accepted pending subscriptions at installation.
// A later edit or install can still change this set.
fn mount_unique(host: &mut Host, now: u64) -> Result<(Handle, Handle), MountError> {
    mount_reaction(host, now, GroupSubscriptions::RejectOverlap)
}

#[derive(PartialEq)]
enum Mode {
    DraftOnly,
    UnloadListener,
    QueueDuringReply,
    InspectQueued { listener: bool },
    UnloadLayer,
    DetachedRelay,
}

fn run(mode: Mode, summary: Option<&'static str>) -> Value {
    let inspect = matches!(mode, Mode::InspectQueued { .. });
    let layered = !matches!(
        mode,
        Mode::DraftOnly | Mode::InspectQueued { listener: false }
    );
    let detached = mode == Mode::DetachedRelay;
    let unload_layer = detached || mode == Mode::UnloadLayer;
    let (resume, wait) = mpsc::channel();
    let (refused, results) = mpsc::channel();
    let script = Arc::new(Script {
        summary,
        queued: inspect.then(OnceLock::new),
        ..Default::default()
    });
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let clock = Probe::new(true);
    let device = Arc::new(RecordingDevice::default());
    let mut deps = HostDeps::new(device.clone());
    deps.clock = Arc::new(ProbeClock(clock.clone()));
    deps.model = Some(script.clone());
    if layered {
        let probe = unload_layer.then(|| LateSignal {
            resume: Mutex::new(wait),
            refused,
        });
        assert!(
            deps.programs
                .install(coordinator(deliveries.clone(), probe))
        );
    }
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.voice.enabled = true;
    config.concurrency.admission = Some(AdmissionConfig {
        voice_slots: 1,
        voice_rpm: 4,
        concurrency: 2 + usize::from(layered),
        ..Default::default()
    });
    let mut host = Host::new(config, deps);
    let until = |host: &mut Host, done: &dyn Fn(&Host) -> bool| {
        assert!(
            perf::drive_until(host, &clock, Duration::from_secs(5), done),
            "timeout: {:?}",
            host.bus().snapshot(0)
        );
    };
    let seen = |h: &Host, source, kind| {
        h.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.trigger == Some(source) && e.kind == kind)
    };
    until(&mut host, &|h| h.scene().observed);
    let rights = Rights::FIRE | Rights::COMMIT | Rights::INFERENCE | Rights::RENEW;
    let draft = host
        .register(
            0,
            Ring::System,
            rights,
            Arc::new(model("draft", None)),
            clock.now_us(),
        )
        .unwrap();
    let mut input = model("input", None);
    input.context.follow = true;
    if let Some(summary) = summary {
        input.context.edit = vec![EditOp::Keep(1), EditOp::Edit(1, summary.into())];
    }
    input.source.external.as_mut().unwrap().channel = "voice".into();
    input.limits.budget.rpm_class = RpmClass::Voice;
    let inbox = host
        .register(1, Ring::Reactor, rights, Arc::new(input), clock.now_us())
        .unwrap();
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "draft".into()
            },
            clock.now_us()
        ),
        1
    );
    until(&mut host, &|h| seen(h, draft, EventKind::RoundFirstToken));

    let mut mounted = layered.then(|| {
        // Force the second registration to fail while a peer owns slot 3.
        let peer = host
            .register(
                3,
                Ring::Reactor,
                rights,
                Arc::new(model("peer", None)),
                clock.now_us(),
            )
            .unwrap();
        assert_eq!(
            mount_unique(&mut host, clock.now_us()),
            Err(MountError::Registration { index: 1, error: RegisterError::Occupied })
        );
        let ready = Event::ExternalChannel {
            channel: REPLY_READY.into(),
        };
        assert_eq!(
            host.deliver(ready, clock.now_us()),
            0,
            "a failed mount left a relay"
        );
        assert_eq!(
            host.deliver(
                Event::ExternalChannel {
                    channel: "peer".into()
                },
                clock.now_us()
            ),
            1
        );
        until(&mut host, &|h| seen(h, peer, EventKind::RoundCommitted));
        assert!(device.acts().is_empty());
        assert!(revoke(&mut host, peer));

        let (relay, owner) = mount_unique(&mut host, clock.now_us()).unwrap();
        assert_ne!(owner, peer);
        assert!(host.allow_root(inbox, relay, "signal").is_err());
        assert_eq!(
            mount_reaction(&mut host, clock.now_us(), GroupSubscriptions::Shared),
            Err(MountError::Registration { index: 0, error: RegisterError::Occupied })
        );
        (relay, owner)
    });
    let gate = VoiceGate::local();
    let queries = if unload_layer { 3 } else { 2 };
    let overlap = mode == Mode::QueueDuringReply || inspect;
    let mut forwarded = 0;
    let mut pending_final = None;
    for id in 1..=queries {
        if id == 3 {
            let (relay, owner) = mounted.unwrap();
            let (new_relay, new_owner) = mount_unique(&mut host, clock.now_us()).unwrap();
            for (old, new) in [(owner, new_owner), (relay, new_relay)] {
                assert_eq!(old.slot(), new.slot());
                assert_ne!(old, new);
                assert!(!revoke(&mut host, old));
                assert!(host.kernel().permits(new, Rights::FIRE));
            }
            if detached {
                // The old thread outlived its terminal receipt. Let it attempt
                // a second signal with the new listener already subscribed.
                resume.send(()).unwrap();
                assert!(results.recv_timeout(Duration::from_secs(5)).unwrap());
            }
            let stale = script.indicator.lock().unwrap().take().unwrap();
            assert!(!stale.send(TransportEvent::Completed { usage: None }));
            mounted = Some((new_relay, new_owner));
        }
        let now = clock.now_us();
        let query = |seq| {
            gate.query(seq, id, EXCHANGE[id as usize - 1].0, None, now)
                .unwrap()
        };
        let round = if overlap && id == 2 {
            // The queued query starts automatically. Never submit it again.
            let ack = pending_final.as_ref().unwrap();
            match final_query_progress(ack, &host.bus().snapshot(0)) {
                Some(FinalQueryProgress::Started(round) | FinalQueryProgress::Committed(round)) => round,
                progress => panic!("queued final did not start: {progress:?}"),
            }
        } else {
            let ack = host.voice_indication(query(id * 2), now);
            assert_eq!(ack.kind, VoiceAckKind::Accepted);
            assert_eq!(
                host.voice_indication(query(id * 2 + 1), now).kind,
                VoiceAckKind::Duplicate
            );
            if overlap {
                assert!(!seen(&host, inbox, EventKind::RoundCommitted));
                let next = gate.query_final(4, 2, EXCHANGE[1].0, None, now).unwrap();
                let queued = host.voice_indication(next, now);
                assert_eq!(queued.kind, VoiceAckKind::Queued);
                assert_eq!(queued.reason.as_deref(), Some("inflight_cap"));
                assert!(queued.round.is_none());
                assert_eq!(
                    final_query_progress(&queued, &host.bus().snapshot(0)),
                    Some(FinalQueryProgress::Finalized)
                );
                pending_final = Some(queued);
            }
            ack.round.unwrap()
        };
        until(&mut host, &|h| {
            h.bus().snapshot(0).iter().any(|e| {
                e.kind == EventKind::RoundCommitted
                    && e.trigger == Some(inbox)
                    && e.round == Some(round)
                    && e.data["branch"] == true
            })
        });
        if overlap && id == 2 {
            assert_eq!(
                final_query_progress(&pending_final.take().unwrap(), &host.bus().snapshot(0)),
                Some(FinalQueryProgress::Committed(round))
            );
        }
        #[cfg(all(test, feature = "sqlite"))]
        if id == 1 && summary.is_some() {
            // Read the source commit of the derived CachePoint, not just
            // the projected request seen by the transport.
            let head = host.archive().head(Some(inbox)).unwrap();
            let archive = host.harness_mut().archive_mut().unwrap();
            let source = archive.node(head).unwrap().unwrap().edited_from.unwrap();
            let original = archive.load(source).unwrap();
            let items: Vec<_> = original.items().collect();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0], script.first_item.get().unwrap());
            assert_eq!(items[1]["content"][0]["text"], EXCHANGE[0].1);
        }
        // Only the application announces the commit. No transcript or model
        // text crosses from the input Trigger to the supervisor.
        let ready = Event::ExternalChannel {
            channel: REPLY_READY.into(),
        };
        let active = mounted.filter(|_| id != 2 || !unload_layer);
        if id == 3 {
            // Neither a late signal nor an old completion may start a replacement.
            let (relay, owner) = active.unwrap();
            for handle in [relay, owner] {
                assert_eq!(host.kernel().state(handle).unwrap().fires(), 0);
            }
            assert_eq!(device.acts().len(), 1);
        }
        assert_eq!(
            host.deliver(ready, clock.now_us()),
            usize::from(active.is_some())
        );
        if let Some((relay, owner)) = active {
            forwarded += 1;
            until(&mut host, &|h| {
                h.programs_busy() == unload_layer && deliveries.lock().unwrap().len() == forwarded
            });
            if id == 1 || unload_layer {
                until(&mut host, &|h| seen(h, owner, EventKind::EffectApplied));
                if unload_layer {
                    assert_eq!(
                        mount_unique(&mut host, clock.now_us()),
                        Err(MountError::LiveSubscriber { index: 0, owner: relay })
                    );
                    for handle in [relay, owner] {
                        assert_eq!(host.kernel().state(handle).unwrap().fires(), 1);
                    }
                }
                let round = host
                    .llm_rounds()
                    .iter()
                    .find(|r| r.source == owner)
                    .unwrap()
                    .id;
                let hold = detached && id == 1;
                if unload_layer {
                    host.retire_group(&[relay, owner]).unwrap();
                    for member in [relay, owner] {
                        assert!(!host.kernel().permits(member, Rights::FIRE));
                    }
                    if hold {
                        // Revocation stops delivery immediately. An active
                        // generation still occupies its slot until it drains.
                        assert!(host.programs_busy());
                        assert!(host.live_handles().contains(&relay));
                        assert_eq!(
                            host.retire_group(&[relay, draft]),
                            Err(GroupRetirementError::Inactive { index: 0 })
                        );
                        assert!(host.kernel().permits(draft, Rights::FIRE));
                        assert_eq!(
                            mount_unique(&mut host, clock.now_us()),
                            Err(MountError::Registration {
                                index: 0,
                                error: RegisterError::Occupied
                            })
                        );
                    } else {
                        resume.send(()).unwrap();
                    }
                } else {
                    host.retire_group(&[owner]).unwrap();
                }
                until(&mut host, &|h| {
                    !h.programs_busy()
                        && seen(h, owner, EventKind::RoundAborted)
                        && h.bus().snapshot(0).iter().any(|e| {
                            e.kind.as_str() == "input.released"
                                && e.round == Some(round.get())
                                && e.data["requested"]
                                    == json!({"keys":["Shift"], "buttons":[], "all":false})
                        })
                });
                if unload_layer {
                    let events = host.bus().snapshot(0);
                    let mut ends = events.iter().filter(|e| {
                        e.kind == EventKind::ProgramFinished && e.trigger == Some(relay)
                    });
                    let end = ends.next().unwrap();
                    assert_eq!(end.data["status"], "cancelled");
                    assert_eq!(end.data["confirmed"], !hold);
                    assert_eq!(end.data["detached"], hold);
                    assert!(ends.next().is_none());
                    if !hold {
                        assert!(results.try_recv().unwrap());
                    }
                }
            }
        }
        if overlap && id == 1 {
            // The listener is gone before we route the second commit.
            if let Some(queued) = &script.queued {
                until(&mut host, &|_| queued.get().is_some());
                let ack = pending_final.as_ref().unwrap();
                assert!(matches!(
                    final_query_progress(ack, &host.bus().snapshot(0)),
                    Some(FinalQueryProgress::Started(_))
                ));
                let (_, sink) = queued.get().unwrap();
                assert!(sink.send(TransportEvent::TextDelta(EXCHANGE[1].1.into())));
                assert!(sink.send(TransportEvent::Completed { usage: None }));
            }
            until(&mut host, &|h| {
                h.kernel().state(inbox).unwrap().fires() == 2 && h.llm_rounds().len() == 1
            });
        }
        assert_eq!(host.llm_rounds().len(), 1);
        assert_eq!(host.llm_rounds()[0].source, draft);
        assert!(!host.llm_rounds()[0].cancel.is_cancelled());
    }
    assert_eq!(
        device.acts().len(),
        usize::from(layered) + usize::from(unload_layer)
    );
    let sink = script.draft.get().unwrap();
    assert!(sink.send(TransportEvent::TextDelta(" and chapter two.".into())));
    assert!(sink.send(TransportEvent::Completed { usage: None }));
    until(&mut host, &|h| h.rounds().is_empty());
    if layered {
        assert_eq!(*deliveries.lock().unwrap(), [1, usize::from(unload_layer)]);
        // Returning after detachment must not add a second terminal receipt.
        let events = host.bus().snapshot(0);
        let finished: Vec<_> = events
            .iter()
            .filter(|e| e.kind == EventKind::ProgramFinished)
            .map(|e| e.data["status"].as_str())
            .collect();
        let status = if unload_layer {
            "cancelled"
        } else {
            "finished"
        };
        assert_eq!(finished, [Some(status); 2]);
    }
    assert!(seen(&host, draft, EventKind::RoundCommitted));
    let replies = host
        .bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::RoundCommitted && e.trigger == Some(inbox))
        .count();
    assert_eq!(replies, queries as usize);
    host.shutdown();
    if let Some(queued) = &script.queued {
        return queued.get().unwrap().0.clone();
    }
    println!(
        "layered={layered} replies={replies} deliveries={:?} draft=committed",
        deliveries.lock().unwrap()
    );
    Value::Null
}

fn queued_input(listener: bool, edit: bool) -> Value {
    run(
        Mode::InspectQueued { listener },
        edit.then_some("The draft is in progress."),
    )
}

fn main() -> Result<(), &'static str> {
    const USAGE: &str = "usage: composable_harness [--queued-input plain|listener follow|edit]";
    let mut args = std::env::args_os().skip(1);
    match args.next() {
        None => {
            run(Mode::DraftOnly, None);
            run(Mode::UnloadListener, None);
        }
        Some(flag) if flag == "--queued-input" => {
            let listener = match args.next().as_deref().and_then(|v| v.to_str()) {
                Some("plain") => false,
                Some("listener") => true,
                _ => return Err(USAGE),
            };
            let edit = match args.next().as_deref().and_then(|v| v.to_str()) {
                Some("follow") => false,
                Some("edit") => true,
                _ => return Err(USAGE),
            };
            if args.next().is_some() {
                return Err(USAGE);
            }
            println!("{}", queued_input(listener, edit));
        }
        _ => return Err(USAGE),
    }
    Ok(())
}

#[test]
fn draft_with_and_without_reactions() {
    run(Mode::DraftOnly, None);
    run(Mode::UnloadListener, None);
}

#[test]
fn queued_final_follows_the_selected_history_with_or_without_the_listener() {
    fn comparable(mut input: Value) -> Value {
        // Compare the two real requests except for their independent clocks.
        // Keep the original array intact in the command-line report.
        let last = input.as_array_mut().unwrap().last_mut().unwrap();
        let parts = last["content"].as_array_mut().unwrap();
        assert_eq!(parts.len(), 2);
        let mut voice: Value = serde_json::from_str(parts[0]["text"].as_str().unwrap()).unwrap();
        let query = &mut voice["voice_query"];
        assert_eq!(query["seq"], 4);
        assert_eq!(query["utterance_id"], 2);
        assert_eq!(query["text"], EXCHANGE[1].0);
        assert!(query["at_us"].is_u64());
        query["at_us"] = Value::Null;
        parts[0]["text"] = voice;
        let ms = parts[1]["text"]
            .as_str()
            .unwrap()
            .strip_prefix("[HR_CLOCK] now_ms=")
            .unwrap();
        assert!(ms.parse::<u64>().is_ok());
        parts[1]["text"] = Value::Null;
        input
    }
    for edit in [false, true] {
        let plain = queued_input(false, edit);
        let layered = queued_input(true, edit);
        let text = plain.to_string();
        assert!(text.contains(EXCHANGE[1].0));
        assert_eq!(text.contains(EXCHANGE[0].1), !edit);
        assert_eq!(text.contains("The draft is in progress."), edit);
        assert_eq!(comparable(plain), comparable(layered));
    }
}

#[test]
fn edit_inbox_history_while_drafting() {
    run(Mode::UnloadListener, Some("The draft is in progress."));
}

#[test]
fn queued_input_follows_the_first_reply_and_routes_after_listener_unload() {
    run(Mode::QueueDuringReply, None);
}

#[test]
fn unload_both_reactions_while_drafting() {
    run(Mode::UnloadLayer, None);
}

#[test]
fn replace_both_reactions_before_the_old_program_retries_its_signal() {
    run(Mode::DetachedRelay, None);
}

#[cfg(test)]
fn multicast_host(now: u64) -> (Host, Arc<hyperreactor_kernel::transport::testing::ScriptedTransport>) {
    use hyperreactor_kernel::transport::testing::{ScriptedTransport, Step};

    let mut cfg = HostConfig::default();
    cfg.tools.enabled = false;
    let script = Arc::new(ScriptedTransport::repeating(vec![Step::Event(
        TransportEvent::Completed { usage: None },
    )]));
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.clock = Arc::new(hyperreactor_kernel::host::ManualClock::new(now));
    deps.model = Some(script.clone());
    (Host::new(cfg, deps), script)
}

#[test]
fn a_retirement_with_one_stale_member_leaves_the_whole_live_layer_intact() {
    use hyperreactor_kernel::host::registration::GroupRetirementError::{Duplicate, Inactive};
    let now = 1_000_000;
    let (mut host, script) = multicast_host(now);
    let listener = |slot| {
        plan(
            slot,
            Ring::Reactor,
            Rights::FIRE | Rights::INFERENCE,
            Arc::new(model("note", None)),
        )
    };
    let plans = [listener(3), listener(1)];
    let install = |host: &mut Host, entries: &[PlannedTrigger]| {
        host.install_static_group(entries, GroupSubscriptions::Shared, now)
            .unwrap()
    };
    let original = install(&mut host, &plans);
    let stale = original[0];
    let other = original[1];
    assert!(revoke(&mut host, stale));
    let new = install(&mut host, &plans[..1])[0];
    assert_eq!(new.slot(), stale.slot());
    assert_ne!(new, stale);

    let before = host.bus().stats().latest_seq;
    host.retire_group(&[]).unwrap();
    assert_eq!(host.retire_group(&original), Err(Inactive { index: 0 }));
    assert_eq!(
        host.retire_group(&[other, stale]),
        Err(Inactive { index: 1 })
    );
    assert_eq!(
        host.retire_group(&[new, other, new]),
        Err(Duplicate {
            index: 2,
            earlier: 0
        })
    );
    assert_eq!(host.bus().stats().latest_seq, before);
    assert!(host.kernel().permits(other, Rights::FIRE));
    assert!(host.kernel().permits(new, Rights::FIRE));
    assert_eq!(
        host.deliver(
            Event::ExternalChannel {
                channel: "note".into()
            },
            now
        ),
        2
    );
    assert_eq!(script.requests().len(), 2);
    host.shutdown();
}

#[test]
fn retirement_checks_host_identity_and_includes_paused_members() {
    let now = 1_000_000;
    let (mut host, _) = multicast_host(now);
    let (mut peer, _) = multicast_host(now);
    let rights = Rights::FIRE | Rights::INFERENCE;
    let mut paused = model("standby", None);
    paused.lifecycle.enabled = false;
    let plans = [
        plan(1, Ring::Reactor, rights, Arc::new(paused)),
        plan(2, Ring::Reactor, rights, Arc::new(model("active", None))),
    ];
    let install = |h: &mut Host| {
        h.install_static_group(&plans, GroupSubscriptions::RejectOverlap, now)
            .unwrap()
    };
    let ours = install(&mut host);
    let theirs = install(&mut peer);
    assert_eq!(ours[0].slot(), theirs[0].slot());
    assert_eq!(
        host.retire_group(&[theirs[0], ours[1]]),
        Err(GroupRetirementError::Inactive { index: 0 })
    );
    assert_eq!(host.live_handles(), ours);
    host.retire_group(&ours).unwrap();
    assert!(host.live_handles().is_empty());
    assert_eq!(peer.live_handles(), theirs);
    let next = install(&mut host);
    assert!(ours.iter().zip(&next).all(|(a, b)| a != b));
    assert_eq!(host.live_handles(), next);
    host.shutdown();
    peer.shutdown();
}

#[test]
fn overlapping_members_fail_before_registration_but_shared_groups_still_multicast() {
    let now = 1_000_000;
    let (mut host, script) = multicast_host(now);
    let rights = Rights::FIRE | Rights::INFERENCE;
    for names in [["note", "*"], ["*", "note"], ["note", "note"]] {
        let entries = [
            plan(3, Ring::Reactor, rights, Arc::new(model(names[0], None))),
            plan(1, Ring::Reactor, rights, Arc::new(model(names[1], None))),
        ];
        assert_eq!(
            host.register_planned_group(&entries, GroupSubscriptions::RejectOverlap, now),
            Err(MountError::GroupSubscriber { index: 1, earlier: 0 })
        );
        // A later entry with equal priority would jump ahead by slot.
        assert_eq!(
            host.check_group_dispatch_order(&entries),
            Err(MountError::GroupSubscriber { index: 1, earlier: 0 })
        );
        assert!(host.live_handles().is_empty());
    }
    let entries = [
        plan(3, Ring::Reactor, rights, Arc::new(model("note", None))),
        plan(1, Ring::Reactor, rights, Arc::new(model("note", None))),
    ];
    let members = host.register_planned_group(&entries, GroupSubscriptions::Shared, now).unwrap();
    assert_eq!(members.iter().map(Handle::slot).collect::<Vec<_>>(), [3, 1]);
    for &h in &members {
        assert_eq!(host.kernel().state(h).unwrap().generation(), 1);
        assert!(host.kernel().has_named_subscription(h, SourceKind::External, "note"));
    }
    assert!(host.rounds().is_empty());
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "note".into() }, now), 2);
    assert_eq!(script.requests().len(), 2);
    assert_eq!(fired(&host), [members[1], members[0]]);
    host.shutdown();
}

#[cfg(test)]
fn fired(host: &Host) -> Vec<Handle> {
    host.bus()
        .snapshot(0)
        .into_iter()
        .filter(|e| e.kind == EventKind::TriggerFired)
        .filter_map(|e| e.trigger)
        .collect()
}

#[test]
fn a_shared_observer_can_follow_an_existing_listener_without_taking_its_place() {
    let now = 1_000_000;
    let (mut host, _) = multicast_host(now);
    let listener = |slot, name: &str, priority| {
        let mut config = model(name, None);
        config.schedule.priority = priority;
        plan(slot, Ring::Reactor, Rights::FIRE | Rights::INFERENCE, Arc::new(config))
    };
    let shared = GroupSubscriptions::Shared;
    let owner = host.install_static_group(&[listener(3, "note", 2)], shared, now).unwrap()[0];
    let seq = host.bus().stats().latest_seq;
    for observer in [listener(4, "*", 3), listener(1, "note", 2)] {
        assert_eq!(
            host.check_group_dispatch_order(&[observer]),
            Err(MountError::LiveSubscriber { index: 0, owner })
        );
    }
    let layer = [listener(4, "note", 2), listener(1, "*", 1)];
    host.check_group_dispatch_order(&layer).unwrap();
    assert_eq!(host.bus().stats().latest_seq, seq);
    assert_eq!(host.live_handles(), [owner]);
    let observers = host.install_static_group(&layer, shared, now).unwrap();
    assert_eq!(host.deliver(Event::ExternalChannel { channel: "note".into() }, now), 3);
    assert_eq!(fired(&host), [owner, observers[0], observers[1]]);
    host.shutdown();
}

#[test]
fn preflight_refuses_overlap_before_consuming_either_slot() {
    use SourceKind::{External, Signal};
    for (kind, name, call_only, paused, conflict) in [
        (External, REPLY_READY, false, false, true),
        (External, "*", false, true, true),
        (Signal, HIGHLIGHT, false, true, true),
        (Signal, "*", false, false, true),
        (External, HIGHLIGHT, false, false, false),
        (Signal, REPLY_READY, false, false, false),
        (Signal, "*", true, false, false),
    ] {
        let now = 1_000_000;
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        assert!(deps.programs.install(coordinator(Default::default(), None)));
        let mut config = HostConfig::default();
        config.tools.enabled = false;
        let mut host = Host::new(config, deps);
        let mut other = model(name, None);
        if kind == Signal {
            other.source.kind = Signal;
            other.source.external = None;
            other.source.signal = Some(SignalSpec { name: name.into() });
            other.source.call_only = Some(call_only);
        }
        other.lifecycle.enabled = !paused;
        let peer = host
            .register(
                0,
                Ring::Reactor,
                Rights::FIRE | Rights::INFERENCE,
                Arc::new(other),
                now,
            )
            .unwrap();
        if paused {
            assert_eq!(
                host.kernel().state(peer).unwrap().status(),
                hyperreactor_kernel::contract::Status::Paused
            );
        }
        if conflict {
            let before = host.bus().stats().latest_seq;
            assert_eq!(
                mount_unique(&mut host, now),
                Err(MountError::LiveSubscriber { index: usize::from(kind == Signal), owner: peer })
            );
            assert_eq!(host.bus().stats().latest_seq, before);
            assert_eq!(host.live_handles(), vec![peer]);
            assert_eq!(host.kernel().state(peer).unwrap().fires(), 0);
            assert!(revoke(&mut host, peer));
        }
        let (relay, listener) = mount_unique(&mut host, now).unwrap();
        for handle in [relay, listener] {
            assert_eq!(host.kernel().state(handle).unwrap().generation(), 1);
        }
    }
}

#[cfg(test)]
fn preflight_host(
    clock: Arc<Probe>,
    script: Arc<Script>,
    deliveries: Arc<Mutex<Vec<usize>>>,
) -> Host {
    let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
    deps.clock = Arc::new(ProbeClock(clock));
    deps.model = Some(script);
    assert!(deps.programs.install(coordinator(deliveries, None)));
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    Host::new(config, deps)
}

#[test]
fn stopped_subscription_releases_the_name_while_its_reply_drains() {
    let clock = Probe::new(true);
    let script = Arc::new(Script::default());
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let mut host = preflight_host(clock.clone(), script.clone(), deliveries.clone());
    let timeout = Duration::from_secs(5);
    let until = |host: &mut Host, done: &dyn Fn(&Host) -> bool| {
        assert!(perf::drive_until(host, &clock, timeout, done));
    };
    until(&mut host, &|h| h.scene().observed);

    let mut old = model("draft", None);
    old.source.external.as_mut().unwrap().channel = REPLY_READY.into();
    let rights = Rights::FIRE | Rights::COMMIT | Rights::INFERENCE | Rights::RENEW;
    let peer = host
        .register(0, Ring::Reactor, rights, Arc::new(old), clock.now_us())
        .unwrap();
    let ready = || Event::ExternalChannel {
        channel: REPLY_READY.into(),
    };
    assert_eq!(host.deliver(ready(), clock.now_us()), 1);
    until(&mut host, &|_| script.draft.get().is_some());
    assert_eq!(host.deliver(ready(), clock.now_us()), 0);
    assert_eq!(host.kernel().event_ledger(peer).unwrap().pending, 1);
    assert_eq!(
        mount_unique(&mut host, clock.now_us()),
        Err(MountError::LiveSubscriber { index: 0, owner: peer })
    );
    assert!(host.kernel_mut().stop_firing(peer));
    let ledger = host.kernel().event_ledger(peer).unwrap();
    assert_eq!((ledger.pending, ledger.dropped), (0, 1));

    let (relay, _) = mount_unique(&mut host, clock.now_us()).unwrap();
    assert_eq!(host.deliver(ready(), clock.now_us()), 1);
    until(&mut host, &|_| script.indicator.lock().unwrap().is_some());
    for sink in [
        script.indicator.lock().unwrap().take().unwrap(),
        script.draft.get().unwrap().clone(),
    ] {
        assert!(sink.send(TransportEvent::Completed { usage: None }));
    }
    until(&mut host, &|h| h.rounds().is_empty() && !h.programs_busy());
    assert_eq!(host.kernel().state(peer).unwrap().fires(), 1);
    assert_eq!(host.kernel().state(relay).unwrap().fires(), 1);
    assert_eq!(*deliveries.lock().unwrap(), [1]);
    assert!(
        host.bus()
            .snapshot(0)
            .iter()
            .any(|e| e.trigger == Some(peer) && e.kind == EventKind::RoundCommitted)
    );
}

#[test]
fn preflight_checks_already_accepted_edits_before_the_draft_drains() {
    use SourceKind::{External, Signal};
    use hyperreactor_kernel::contract::{ConfigVersion, Status};

    for (kind, name, call_only, conflict) in [
        (Signal, HIGHLIGHT, false, true),
        (Signal, "*", false, true),
        (Signal, "*", true, false),
        (Signal, REPLY_READY, false, false),
        (External, REPLY_READY, false, true),
        (External, "*", false, true),
        (External, HIGHLIGHT, false, false),
    ] {
        let clock = Probe::new(true);
        let script = Arc::new(Script::default());
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let mut host = preflight_host(clock.clone(), script.clone(), deliveries.clone());
        let timeout = Duration::from_secs(5);
        let until = |host: &mut Host, done: &dyn Fn(&Host) -> bool| {
            assert!(perf::drive_until(host, &clock, timeout, done));
        };
        until(&mut host, &|h| h.scene().observed);

        // Changing source kind parks the edit behind the current stream.
        let mut draft = model("draft", None);
        let mut next = model("peer", None);
        draft.schedule.priority = 3;
        next.schedule.priority = 1;
        let event = if kind == Signal {
            next.source = indicator().source.clone();
            next.source.signal.as_mut().unwrap().name = name.into();
            next.source.call_only = Some(call_only);
            Event::ExternalChannel {
                channel: "draft".into(),
            }
        } else {
            draft.source = indicator().source.clone();
            draft.source.signal.as_mut().unwrap().name = "draft".into();
            next.source.external.as_mut().unwrap().channel = name.into();
            Event::Signal {
                name: "draft".into(),
            }
        };
        let rights = Rights::FIRE | Rights::COMMIT | Rights::INFERENCE | Rights::RENEW;
        let peer = host
            .register(0, Ring::Reactor, rights, Arc::new(draft), clock.now_us())
            .unwrap();
        assert_eq!(host.deliver(event, clock.now_us()), 1);
        until(&mut host, &|_| script.draft.get().is_some());
        let original = host.kernel().config(peer).unwrap().clone();
        let next = Arc::new(next);
        let v2 = ConfigVersion::FIRST.next().unwrap();
        host.kernel_mut()
            .replace_config(peer, next.clone(), v2, clock.now_us())
            .unwrap();
        assert_eq!(
            host.kernel().state(peer).unwrap().status(),
            Status::Draining
        );
        // The new subscriber falls behind the current draft but ahead
        // of the pending peer. Only a matching pending name can block it.
        let mut observer = if kind == Signal {
            (*indicator()).clone()
        } else {
            model(REPLY_READY, None)
        };
        observer.schedule.priority = 2;
        let layer = [plan(2, Ring::Reactor, rights, Arc::new(observer))];
        if conflict {
            assert_eq!(
                host.check_group_dispatch_order(&layer),
                Err(MountError::LiveSubscriber { index: 0, owner: peer })
            );
            let before = host.bus().stats().latest_seq;
            assert_eq!(
                mount_unique(&mut host, clock.now_us()),
                Err(MountError::LiveSubscriber { index: usize::from(kind == Signal), owner: peer })
            );
            assert_eq!(host.bus().stats().latest_seq, before);
            assert_eq!(host.live_handles(), vec![peer]);
            // Cancel just the pending edit. The draft is still streaming.
            host.kernel_mut()
                .replace_config(peer, original.clone(), v2.next().unwrap(), clock.now_us())
                .unwrap();
        }
        host.check_group_dispatch_order(&layer).unwrap();
        let (relay, listener) = mount_unique(&mut host, clock.now_us()).unwrap();
        for handle in [relay, listener] {
            assert_eq!(host.kernel().state(handle).unwrap().generation(), 1);
        }
        let draft = script.draft.get().unwrap();
        assert!(draft.send(TransportEvent::Completed { usage: None }));
        until(&mut host, &|h| h.rounds().is_empty());
        let expected = if conflict { original } else { next };
        assert_eq!(host.kernel().config(peer).unwrap().source, expected.source);
        let event = Event::ExternalChannel {
            channel: REPLY_READY.into(),
        };
        assert_eq!(host.deliver(event, clock.now_us()), 1);
        until(&mut host, &|_| script.indicator.lock().unwrap().is_some());
        let indicator = script.indicator.lock().unwrap().take().unwrap();
        assert!(indicator.send(TransportEvent::Completed { usage: None }));
        until(&mut host, &|h| h.rounds().is_empty() && !h.programs_busy());
        assert_eq!(*deliveries.lock().unwrap(), [1]);
    }
}

#[cfg(test)]
fn retry_after_conflict(voice: bool) {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    config.concurrency.admission = Some(AdmissionConfig {
        voice_slots: 1,
        voice_rpm: 4,
        ..Default::default()
    });
    let mut host = Host::new(config, HostDeps::new(Arc::new(RecordingDevice::default())));
    let now = 1_000_000;
    let rights = Rights::FIRE | Rights::INFERENCE | Rights::COMMIT | Rights::RENEW;
    let register = |host: &mut Host, slot, c| host.register(slot, Ring::Reactor, rights, c, now);
    let budget = |name: &str, voice: bool| {
        let mut c = model(name, None);
        if voice {
            c.limits.budget.rpm_class = RpmClass::Voice;
        } else {
            c.limits.budget.burst = Some(1);
            c.limits.budget.burst_ttl_ms = Some(5000);
        }
        Arc::new(c)
    };
    let owner = |h: &Host, voice: bool| {
        if voice {
            h.kernel().voice_binding()
        } else {
            h.kernel().active_burst().map(|(owner, _, _)| owner)
        }
    };
    let peer = register(&mut host, 2, budget("peer", !voice)).unwrap();
    let plans = [
        plan(0, Ring::Reactor, rights, Arc::new(model("first", None))),
        plan(1, Ring::Reactor, rights, budget("input", voice)),
        plan(2, Ring::Reactor, rights, Arc::new(model("last", None))),
    ];
    assert_eq!(
        host.register_planned_group(&plans, GroupSubscriptions::RejectOverlap, now),
        Err(MountError::Registration { index: 2, error: RegisterError::Occupied })
    );
    assert_eq!(host.live_handles(), vec![peer]);
    assert_eq!(owner(&host, voice), None);
    assert_eq!(owner(&host, !voice), Some(peer));

    // Retry before any step. Delayed cleanup of the old generation must
    // leave both the new binding and the peer's independent budget intact.
    let next = host.register_planned(&plans[1], now).unwrap();
    host.step(now);
    let input = host.bus().snapshot(0).iter()
        .filter(|e| e.kind == EventKind::TriggerCreated)
        .filter_map(|e| e.trigger)
        .find(|h| h.slot() == next.slot() && *h != next)
        .expect("the rolled-back input was registered before the third member failed");
    assert!(!host.kernel_mut().unbind_voice(input));
    assert!(!host.kernel_mut().withdraw_burst(input));
    assert_eq!(owner(&host, voice), Some(next));
    assert_eq!(owner(&host, !voice), Some(peer));
    assert!(!host.bus().snapshot(0).iter().any(|event| {
        event.kind == EventKind::Other("budget.refused".into())
    }));
    assert!(host.rounds().is_empty());
}

#[test]
fn rollback_frees_the_voice_lane_before_the_next_step() {
    retry_after_conflict(true);
}

#[test]
fn rollback_frees_the_burst_before_the_next_step() {
    retry_after_conflict(false);
}
