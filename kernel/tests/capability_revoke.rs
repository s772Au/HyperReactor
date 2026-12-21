//! `revoke <Tn> <caps>`: a model takes kernel capability bits away from an
//! instance and keeps everything else. The three-argument `revoke`, `stop
//! fire`, `stop all` and `delete` keep their meaning.
use hyperreactor_kernel::{
    Handle, Kernel, Rights, Ring, Turn,
    admission::Limits,
    contract::{
        ConfigEventKind, TriggerConfig,
        config::{BlockKind, BlockSpec, ExternalSpec, ProgramRef, SourceKind, TargetKind},
        perm::Verb,
    },
    entries::{Access, Builtin, Entry},
    programs,
    harness::{Error, Harness, HarnessEvent, schema},
    inference::Protocol,
    prompt::{CachePoint, Offer},
    timing::Window,
    tools::Status,
    triggers::Event,
};
use serde_json::{Value, json};
use std::sync::Arc;

const CAPS: &[Verb] = &[
    Verb::Hid,
    Verb::Tts,
    Verb::Hud,
    Verb::Virtual,
    Verb::View,
    Verb::Run,
    Verb::Signal,
    Verb::Commit,
    Verb::Renew,
    Verb::Revoke,
    Verb::DelegateFrame,
];

fn bit(verb: Verb) -> Rights {
    match verb {
        Verb::Hid => Rights::HID,
        Verb::Tts => Rights::TTS,
        Verb::Hud => Rights::HUD,
        Verb::Virtual => Rights::VIRTUAL,
        Verb::View => Rights::VIEW,
        Verb::Run => Rights::RUN,
        Verb::Signal => Rights::SIGNAL,
        Verb::Commit => Rights::COMMIT,
        Verb::Renew => Rights::RENEW,
        Verb::Revoke => Rights::REVOKE,
        Verb::DelegateFrame => Rights::DELEGATE_FRAME,
        other => panic!("{other} is not a capability"),
    }
}
fn names(verbs: &[Verb]) -> Vec<&'static str> {
    verbs.iter().map(|v| v.as_str()).collect()
}

fn kernel() -> Kernel {
    Kernel::with_limits(
        8,
        Limits {
            base_rpm: 600,
            hard_rpm: 600,
            voice_rpm: 0,
            concurrency: 8,
            voice_slots: 0,
        },
    )
    .expect("valid limits")
}
fn instance(channel: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(3_600_000_000);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c.input.blocks = vec![
        BlockSpec {
            kind: BlockKind::Text,
            text: channel.to_string(),
            ..Default::default()
        },
        BlockSpec {
            kind: BlockKind::Tools,
            params: json!({"names": ["click", "speak"]})
                .as_object()
                .cloned()
                .expect("an object"),
            ..Default::default()
        },
    ];
    c
}
fn point(tag: &str) -> Arc<CachePoint> {
    CachePoint::committed(
        vec![json!({"role": "system", "content": tag})],
        vec![schema()],
        Protocol::Functions,
    )
    .expect("a committed prefix")
}

/// An instance whose rounds run a program entry, not a model.
fn program_instance(channel: &str) -> TriggerConfig {
    let mut c = instance(channel);
    c.target.kind = TargetKind::Program;
    c.target.program = Some(ProgramRef {
        id: 17,
        version: None,
        function: "predict".into(),
    });
    c
}
fn install_program(k: &mut Kernel, id: u64) {
    assert!(k.install_program(
        id,
        programs::Limits {
            concurrency: 4.try_into().unwrap(),
            pending_per_trigger: 8.try_into().unwrap(),
            default: programs::Policy::Ordered,
            rights: Rights::ALL,
        }
    ));
    assert!(
        k.export(
            id,
            "predict",
            Entry {
                access: Access::Concurrent(2.try_into().unwrap()),
                default: programs::Policy::Ordered,
                rights: Rights::ALL,
            },
        )
        .is_some()
    );
}

/// Three contract model instances, one per Ring, and one program instance,
/// each with every kernel bit and a prompt that offers a direct click.
struct World {
    h: Harness,
    root: Handle,
    sup: Handle,
    leaf: Handle,
    prog: Handle,
    clock: u64,
}
impl World {
    fn new() -> Self {
        let mut k = kernel();
        k.define_tool("click", Offer::Direct(Builtin::Click));
        k.define_tool("speak", Offer::Direct(Builtin::Speak));
        install_program(&mut k, 17);
        let mut register = |slot: usize, ring: Ring, channel: &str| {
            let h = k
                .register_config(slot, ring, Rights::ALL, Arc::new(instance(channel)), 0)
                .unwrap();
            assert!(k.bind_config_prompt(h, point(channel)));
            h
        };
        let root = register(0, Ring::System, "host");
        let sup = register(1, Ring::Supervisor, "sup");
        let leaf = register(2, Ring::Reactor, "leaf");
        let prog = k
            .register_config(
                3,
                Ring::Reactor,
                Rights::ALL,
                Arc::new(program_instance("prog")),
                0,
            )
            .unwrap();
        let mut w = World {
            h: Harness::new(k),
            root,
            sup,
            leaf,
            prog,
            clock: 0,
        };
        // The root may take every capability away from T2 and from itself.
        for cap in CAPS {
            w.h.allow(w.root, w.sup, cap.as_str()).unwrap();
            w.h.allow(w.root, w.root, cap.as_str()).unwrap();
        }
        // The registrations the host did are not part of what a test looks at.
        w.h.drain_events();
        w
    }
    fn channel(who: Handle) -> &'static str {
        match who.slot() {
            0 => "host",
            1 => "sup",
            2 => "leaf",
            _ => "prog",
        }
    }
    /// One round of an instance on a channel of its own.
    fn turn_on(&mut self, who: Handle, channel: &str, now: u64) -> Turn {
        self.h
            .kernel_mut()
            .trigger(
                who,
                Event::ExternalChannel {
                    channel: channel.to_string(),
                },
                now,
                || true,
            )
            .expect("the round starts")
    }
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn turn(&mut self, who: Handle, now: u64) -> Turn {
        self.h
            .kernel_mut()
            .trigger(
                who,
                Event::ExternalChannel {
                    channel: Self::channel(who).to_string(),
                },
                now,
                || true,
            )
            .expect("the round starts")
    }
    /// One command in its own round, which is then collected and finished.
    fn tg(&mut self, who: Handle, line: &str) -> Result<Value, Error> {
        let now = self.tick();
        let mut t = self.turn(who, now);
        let out = self.h.tg(&mut t, line, now);
        let k = self.h.kernel_mut();
        let s = k.open_stream(t, now).unwrap();
        k.close_stream(s, now).unwrap();
        let mut t = k.collect_stream(s, &mut Window::new(1)).unwrap().unwrap();
        k.commit_branch(&mut t, vec![json!({"role": "assistant", "content": "done"})]);
        k.fail(t);
        out
    }
    /// The configuration events since the last drain, as `(kind, note)`.
    fn events(&mut self) -> Vec<(ConfigEventKind, Option<String>)> {
        self.h
            .drain_events()
            .into_iter()
            .filter_map(|e| match e {
                HarnessEvent::Config(c) => Some((c.kind, c.note)),
                _ => None,
            })
            .collect()
    }
}

#[test]
fn every_capability_can_be_taken_away_alone() {
    for cap in CAPS {
        let mut w = World::new();
        let now = w.tick();
        let mut t = w.turn(w.root, now);
        let receipt = w
            .h
            .tg(&mut t, &format!("revoke T2 {}", cap.as_str()), now)
            .unwrap();
        assert_eq!(receipt, json!({"ok": true, "id": "T2", "revoked": [cap.as_str()]}));
        assert!(!w.h.kernel().permits(w.sup, bit(*cap)), "{cap}");
        // Every other capability, and every bit that is not a capability, stays.
        for other in CAPS.iter().filter(|v| *v != cap) {
            assert!(w.h.kernel().permits(w.sup, bit(*other)), "{cap}: {other}");
        }
        assert!(w.h.kernel().permits(w.sup, Rights::FIRE), "{cap}");
        // One event says which capability went.
        assert_eq!(
            w.events(),
            [(ConfigEventKind::Revoked, Some(cap.as_str().to_string()))],
            "{cap}"
        );
        // The instance keeps running and the host root is untouched.
        assert!(w.h.has(w.root, w.sup, cap.as_str()), "{cap}");
        w.h.kernel_mut().fail(t);
        let now = w.tick();
        assert!(w.turn(w.sup, now).source() == w.sup, "{cap}");
    }
}

#[test]
fn several_capabilities_go_in_one_command() {
    let mut w = World::new();
    let caps = [Verb::Hid, Verb::Tts, Verb::View];
    let receipt = w.tg(w.root, "revoke T2 hid,tts,view").unwrap();
    assert_eq!(receipt, json!({"ok": true, "id": "T2", "revoked": ["hid", "tts", "view"]}));
    for cap in CAPS {
        assert_eq!(
            w.h.kernel().permits(w.sup, bit(*cap)),
            !caps.contains(cap),
            "{cap}"
        );
    }
    assert_eq!(
        w.events(),
        [(ConfigEventKind::Revoked, Some("hid,tts,view".to_string()))]
    );
    // Another Trigger keeps every bit.
    for cap in CAPS {
        assert!(w.h.kernel().permits(w.leaf, bit(*cap)), "{cap}");
    }
}

#[test]
fn one_missing_grant_refuses_the_whole_command() {
    let mut w = World::new();
    w.h.withdraw(w.root, w.sup, "tts");
    let instances = w.h.kernel().live_instances();
    let before = w.tg(w.root, "perms T2").unwrap();
    w.h.drain_events();
    // `hid` is granted, `tts` is not: nothing is taken away.
    assert_eq!(w.tg(w.root, "revoke T2 hid,tts"), Err(Error::Denied));
    assert!(w.h.kernel().permits(w.sup, Rights::HID));
    assert!(w.h.kernel().permits(w.sup, Rights::TTS));
    assert!(w.events().is_empty());
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert_eq!(w.tg(w.root, "perms T2").unwrap()["grants"], before["grants"]);
    // With the grant the same command goes through.
    w.h.allow(w.root, w.sup, "tts").unwrap();
    assert!(w.tg(w.root, "revoke T2 hid,tts").is_ok());
    assert!(!w.h.kernel().permits(w.sup, Rights::HID));
    assert!(!w.h.kernel().permits(w.sup, Rights::TTS));
}

#[test]
fn a_caller_without_authority_learns_nothing() {
    let mut w = World::new();
    // T3 holds nothing on T2, and T2 holds nothing on T1.
    for line in ["revoke T2 hid", "revoke T9 hid", "revoke T1 hid,tts"] {
        assert_eq!(w.tg(w.leaf, line), Err(Error::Denied), "{line}");
        assert_eq!(w.tg(w.sup, line), Err(Error::Denied), "{line}");
    }
    for cap in CAPS {
        assert!(w.h.kernel().permits(w.sup, bit(*cap)), "{cap}");
        assert!(w.h.kernel().permits(w.root, bit(*cap)), "{cap}");
    }
    // A lower Ring never gets there, whatever it holds: the host API itself
    // refuses the grant, so the answer is the same permission error.
    assert_eq!(w.h.allow(w.sup, w.root, "hid"), Err(Error::Denied));
    assert_eq!(w.tg(w.sup, "revoke T1 hid"), Err(Error::Denied));
}

#[test]
fn a_caller_without_the_kernel_revoke_bit_is_refused() {
    let mut w = World::new();
    // A Supervisor that may fire, renew and commit, and nothing else.
    let mut c = instance("weak");
    c.source.external = Some(ExternalSpec {
        channel: "weak".to_string(),
    });
    let weak = w
        .h
        .kernel_mut()
        .register_config(
            4,
            Ring::Supervisor,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT,
            Arc::new(c),
            0,
        )
        .unwrap();
    assert!(w.h.kernel_mut().bind_config_prompt(weak, point("weak")));
    w.h.allow(weak, w.leaf, "hid").unwrap();
    let now = w.tick();
    let mut t = w
        .h
        .kernel_mut()
        .trigger(
            weak,
            Event::ExternalChannel {
                channel: "weak".into(),
            },
            now,
            || true,
        )
        .unwrap();
    // It holds the grant, but not the bit the kernel asks of a caller.
    assert!(w.h.has(weak, w.leaf, "hid"));
    assert!(!w.h.kernel().permits(weak, Rights::REVOKE));
    assert_eq!(w.h.tg(&mut t, "revoke T3 hid", now), Err(Error::Denied));
    assert!(w.h.kernel().permits(w.leaf, Rights::HID));
    w.h.kernel_mut().fail(t);
}

#[test]
fn unknown_duplicate_and_empty_names_are_invalid() {
    let mut w = World::new();
    w.h.drain_events();
    for line in [
        "revoke T2 nope",
        "revoke T2 hid,hid",
        "revoke T2 tts,tts,hid",
        "revoke T2 ,",
        "revoke T2 hid,",
        "revoke T2 ,hid",
        "revoke T2 fire",
        "revoke T2 all",
        "revoke T2 hid,all",
        "revoke T2 capture",
        "revoke T2 inference",
        "revoke T2 HID",
        "revoke T2",
        "revoke T2 hid tts",
    ] {
        assert_eq!(w.tg(w.root, line), Err(Error::Invalid), "{line}");
    }
    for cap in CAPS {
        assert!(w.h.kernel().permits(w.sup, bit(*cap)), "{cap}");
    }
    assert!(w.events().is_empty());
    assert!(w.h.resolve("T2").is_ok());
}

#[test]
fn effects_that_follow_in_the_same_round_are_refused() {
    let mut w = World::new();
    let now = w.tick();
    let t = w.turn(w.root, now);
    let s = w.h.kernel_mut().open_stream(t, now).unwrap();
    // On the stream the round takes its own HID away.
    let mut t = w.h.kernel_mut().take_stream_turn(s).unwrap();
    assert_eq!(w.h.tg(&mut t, "revoke T1 hid", now), Ok(json!({"ok": true, "id": "T1", "revoked": ["hid"]})));
    w.h.kernel_mut().restore_stream_turn(s, t).unwrap();
    // A click that arrives later in the same stream is refused at dispatch.
    w.h.kernel_mut()
        .tool_chunk(
            s,
            1,
            r#"{"action":{"click":{"x":1,"y":2}}}"#.as_bytes(),
            true,
            now + 1,
        )
        .unwrap();
    assert!(w.h.kernel_mut().next_job(now + 1).unwrap().is_none());
    assert_eq!(w.h.kernel_mut().status(s, 1), Some(Status::Denied));
    // A capability nobody took still works in the same round.
    w.h.kernel_mut()
        .tool_chunk(
            s,
            2,
            r#"{"action":{"speak":{"text":"hi"}}}"#.as_bytes(),
            true,
            now + 2,
        )
        .unwrap();
    let job = w.h.kernel_mut().next_job(now + 2).unwrap().expect("speech runs");
    w.h.kernel_mut().job_done(job.ticket, true, now + 3).unwrap();
    w.h.kernel_mut().close_stream(s, now + 4).unwrap();
    let t = w
        .h
        .kernel_mut()
        .collect_stream(s, &mut Window::new(1))
        .unwrap()
        .unwrap();
    w.h.kernel_mut().fail(t);
}

#[test]
fn stop_all_still_works_after_a_capability_revoke() {
    let mut w = World::new();
    w.h.allow(w.root, w.sup, "stop").unwrap();
    w.h.allow(w.root, w.leaf, "delete").unwrap();
    assert!(w.tg(w.root, "revoke T2 hid,run,signal").is_ok());
    assert!(w.h.resolve("T2").is_ok());
    // `stop all` needs neither a capability grant nor a bit that is left.
    assert_eq!(w.tg(w.root, "stop T2 all").unwrap(), json!(true));
    assert_eq!(w.h.resolve("T2"), Err(Error::Denied));
    // `delete` and `stop fire` are what they were.
    assert_eq!(w.tg(w.root, "delete T3").unwrap(), json!(true));
    assert_eq!(w.h.resolve("T3"), Err(Error::Denied));
    assert!(w.tg(w.root, "stop T1 fire").is_ok());
    assert!(w.h.resolve("T1").is_ok());
    assert!(!w.h.kernel().permits(w.root, Rights::FIRE));
}

#[test]
fn get_and_perms_show_the_capabilities_that_are_left() {
    let mut w = World::new();
    w.h.allow(w.root, w.sup, "read").unwrap();
    let all = names(CAPS);
    let got = w.tg(w.root, "get T2").unwrap();
    assert_eq!(got["capabilities"], json!(all));
    let perms = w.tg(w.root, "perms T2").unwrap();
    assert_eq!(perms["capabilities"], json!(all));
    assert!(w.tg(w.root, "revoke T2 hid,tts").is_ok());
    let left: Vec<&str> = all
        .iter()
        .copied()
        .filter(|name| !matches!(*name, "hid" | "tts"))
        .collect();
    assert_eq!(w.tg(w.root, "get T2").unwrap()["capabilities"], json!(left));
    assert_eq!(w.tg(w.root, "perms T2").unwrap()["capabilities"], json!(left));
    // A caller that holds nothing on the target is shown no capabilities.
    let stranger = w
        .h
        .kernel_mut()
        .register_config(4, Ring::System, Rights::ALL, Arc::new(instance("stranger")), 0)
        .unwrap();
    assert!(w.h.kernel_mut().bind_config_prompt(stranger, point("stranger")));
    let now = w.tick();
    let mut t = w
        .h
        .kernel_mut()
        .trigger(
            stranger,
            Event::ExternalChannel {
                channel: "stranger".into(),
            },
            now,
            || true,
        )
        .unwrap();
    let perms = w.h.tg(&mut t, "perms T2", now).unwrap();
    assert!(perms.get("capabilities").is_none());
    w.h.kernel_mut().fail(t);
}

#[test]
fn the_three_argument_revoke_is_unchanged() {
    let mut w = World::new();
    w.h.allow(w.root, w.sup, "@read").unwrap();
    w.h.allow(w.root, w.sup, "@@read").unwrap();
    assert_eq!(w.tg(w.root, "grant T3 T2 read").unwrap(), json!(true));
    assert!(w.h.has(w.leaf, w.sup, "read"));
    // It takes the grant back, not a kernel bit.
    assert_eq!(w.tg(w.root, "revoke T3 T2 read").unwrap(), json!(true));
    assert!(!w.h.has(w.leaf, w.sup, "read"));
    assert!(w.h.kernel().permits(w.sup, Rights::VIEW));
    // A grant somebody else issued is still refused, a level mark still counts.
    w.h.allow(w.root, w.sup, "@text").unwrap();
    w.h.allow(w.root, w.sup, "@@text").unwrap();
    assert_eq!(w.tg(w.root, "grant T3 T2 text @").unwrap(), json!(true));
    assert_eq!(w.tg(w.sup, "revoke T3 T2 text @"), Err(Error::Denied));
    assert_eq!(w.tg(w.root, "revoke T3 T2 text @").unwrap(), json!(true));
    // The three-argument form never reaches a capability name.
    assert_eq!(w.tg(w.root, "revoke T3 T2 hid"), Err(Error::Denied));
    assert!(w.h.kernel().permits(w.sup, Rights::HID));
}

#[test]
fn run_on_a_program_instance_is_stop_all() {
    let mut w = World::new();
    let prog = w.prog;
    w.h.allow(w.root, prog, "run").unwrap();
    let instances = w.h.kernel().live_instances();
    w.h.drain_events();
    // The kernel ends an instance that is not a model target when its RUN bit
    // goes, so the command needs what `stop` needs. With `run` alone it is
    // refused, and nothing changes.
    assert_eq!(w.tg(w.root, "revoke T4 run"), Err(Error::Denied));
    assert_eq!(w.tg(w.root, "revoke T4 run,hid"), Err(Error::Denied));
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert!(w.h.resolve("T4").is_ok());
    assert!(w.h.kernel().permits(prog, Rights::RUN));
    assert!(w.h.kernel().permits(prog, Rights::HID));
    assert!(w.events().is_empty());
    // With `stop` it is `stop all`: the instance ends, its record goes with
    // it, and the list shows no entry for it.
    w.h.allow(w.root, prog, "stop").unwrap();
    let receipt = w.tg(w.root, "revoke T4 run").unwrap();
    assert_eq!(receipt, json!({"ok": true, "id": "T4", "scope": "all"}));
    assert_eq!(w.h.resolve("T4"), Err(Error::Denied));
    let list = w.tg(w.root, "list").unwrap();
    let rows = list.as_array().expect("rows");
    assert!(rows.iter().all(|row| row["id"] != json!("T4")), "{rows:?}");
    assert!(rows.iter().all(|row| row["ring"].as_str().is_some()), "{rows:?}");
    assert_eq!(w.h.kernel().live_instances(), instances - 1);
    assert_eq!(w.events(), [(ConfigEventKind::Stopped, Some("all".to_string()))]);
}

#[test]
fn run_on_a_model_instance_only_clears_the_bit() {
    let mut w = World::new();
    let sup = w.sup;
    let receipt = w.tg(w.root, "revoke T2 run").unwrap();
    assert_eq!(receipt, json!({"ok": true, "id": "T2", "revoked": ["run"]}));
    assert!(!w.h.kernel().permits(sup, Rights::RUN));
    // Everything else, and the instance itself, stays as it was.
    assert!(w.h.kernel().permits(sup, Rights::FIRE));
    assert!(w.h.kernel().permits(sup, Rights::HID));
    assert!(w.h.resolve("T2").is_ok());
    let now = w.tick();
    let t = w.turn(sup, now);
    w.h.kernel_mut().fail(t);
    assert_eq!(
        w.events(),
        [(ConfigEventKind::Revoked, Some("run".to_string()))]
    );
}

#[test]
fn only_the_bits_that_were_held_are_reported() {
    let mut w = World::new();
    assert!(w.tg(w.root, "revoke T2 hid").is_ok());
    w.h.drain_events();
    // T2 no longer holds HID: nothing happened, so nothing is reported.
    let receipt = w.tg(w.root, "revoke T2 hid").unwrap();
    assert_eq!(
        receipt,
        json!({"ok": true, "id": "T2", "revoked": [], "note": "the instance holds none of them"})
    );
    assert!(w.events().is_empty());
    // A mix reports only what went.
    let receipt = w.tg(w.root, "revoke T2 hid,tts").unwrap();
    assert_eq!(receipt["revoked"], json!(["tts"]));
    assert_eq!(w.events(), [(ConfigEventKind::Revoked, Some("tts".to_string()))]);
    // An instance that never held any of the bits it is asked to give up.
    let minimal = w
        .h
        .kernel_mut()
        .register_config(
            5,
            Ring::Reactor,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT,
            Arc::new(instance("min")),
            0,
        )
        .unwrap();
    assert!(w.h.kernel_mut().bind_config_prompt(minimal, point("min")));
    w.h.allow(w.root, minimal, "hid").unwrap();
    w.h.drain_events();
    let receipt = w.tg(w.root, "revoke T6 hid").unwrap();
    assert_eq!(receipt["revoked"], json!([]));
    assert_eq!(receipt["note"], json!("the instance holds none of them"));
    assert!(w.events().is_empty());
}

#[test]
fn an_instance_a_model_created_can_give_up_its_own_capabilities() {
    let mut w = World::new();
    let patch = |channel: &str| {
        json!({
            "identity": {"ring": "system"},
            "source": {"kind": "external", "external": {"channel": channel}, "first_ms": null, "period_ms": null, "at_ms": null, "condition": null, "signal": null},
            "input": {"blocks": [{"kind": "text", "text": channel}]},
        })
        .to_string()
    };
    // Root holds REVOKE, so the instance it creates holds it too, and nothing
    // else is widened.
    let kid_id = w.tg(w.root, &format!("new base {}", patch("kid"))).unwrap();
    let kid = w.h.resolve(kid_id.as_str().unwrap()).unwrap();
    assert!(w.h.kernel().permits(kid, Rights::REVOKE));
    assert!(!w.h.kernel().permits(kid, Rights::HID));
    assert!(!w.h.kernel().permits(kid, Rights::RUN));
    // The child gives up what it holds: its own renewal, then its own REVOKE.
    let now = w.tick();
    let mut t = w.turn_on(kid, "kid", now);
    let receipt = w.h.tg(&mut t, "revoke T5 renew", now).unwrap();
    assert_eq!(receipt["revoked"], json!(["renew"]));
    assert!(!w.h.kernel().permits(kid, Rights::RENEW));
    w.h.allow(kid, kid, "revoke").unwrap();
    assert!(w.h.tg(&mut t, "revoke T5 revoke", now).is_ok());
    assert!(!w.h.kernel().permits(kid, Rights::REVOKE));
    // Without the bit the next one is refused.
    w.h.allow(kid, kid, "tts").unwrap();
    assert_eq!(w.h.tg(&mut t, "revoke T5 tts", now), Err(Error::Denied));
    w.h.kernel_mut().fail(t);
    // A copy inherits the same one bit.
    for verb in ["read", "new", "copy"] {
        w.h.allow(w.root, w.sup, verb).unwrap();
    }
    let copy_id = w.tg(w.root, &format!("copy T2 {}", patch("twin"))).unwrap();
    let copy = w.h.resolve(copy_id.as_str().unwrap()).unwrap();
    assert!(w.h.kernel().permits(copy, Rights::REVOKE));
    assert!(!w.h.kernel().permits(copy, Rights::HID));
    // A creator without REVOKE passes none on.
    let weak = w
        .h
        .kernel_mut()
        .register_config(
            6,
            Ring::System,
            Rights::FIRE | Rights::RENEW | Rights::COMMIT,
            Arc::new(instance("weak")),
            0,
        )
        .unwrap();
    assert!(w.h.kernel_mut().bind_config_prompt(weak, point("weak")));
    let now = w.tick();
    let mut t = w.turn_on(weak, "weak", now);
    let kid_id = w.h.tg(&mut t, &format!("new base {}", patch("kid2")), now).unwrap();
    let kid = w.h.resolve(kid_id.as_str().unwrap()).unwrap();
    assert!(!w.h.kernel().permits(kid, Rights::REVOKE));
    w.h.kernel_mut().fail(t);
}

#[test]
fn run_follows_the_kernel_slot_not_the_parked_configuration() {
    let mut w = World::new();
    let prog = w.prog;
    w.h.allow(w.root, prog, "run").unwrap();
    w.h.allow(w.root, prog, "read").unwrap();
    w.h.allow(w.root, prog, "write:target").unwrap();
    // A round of T4 is in flight, so the replacement of its target is parked:
    // the contract store says "model" from here on, the slot still runs the
    // program.
    let now = w.tick();
    let round = w.turn(prog, now);
    assert_eq!(
        w.tg(w.root, r#"set T4 {"target":{"kind":"llm","program":null}}"#)
            .unwrap(),
        json!(true)
    );
    assert_eq!(
        w.tg(w.root, "get T4 target.kind").unwrap()["config"]["target"]["kind"],
        json!("llm")
    );
    let instances = w.h.kernel().live_instances();
    w.h.drain_events();
    // Only `run`: the kernel would end the instance, so the command needs
    // `stop`. Nothing changes.
    assert_eq!(w.tg(w.root, "revoke T4 run"), Err(Error::Denied));
    assert_eq!(w.h.kernel().live_instances(), instances);
    assert!(w.h.resolve("T4").is_ok());
    assert!(w.h.kernel().permits(prog, Rights::RUN));
    assert!(w.h.kernel().permits(prog, Rights::FIRE));
    assert!(w.events().is_empty());
    let list = w.tg(w.root, "list").unwrap();
    let rows = list.as_array().expect("rows");
    assert!(rows.iter().all(|row| row["ring"].as_str().is_some()), "{rows:?}");
    // With `stop` it is `stop all`: the instance ends, its record goes, and
    // the list shows no entry for it.
    w.h.allow(w.root, prog, "stop").unwrap();
    let receipt = w.tg(w.root, "revoke T4 run").unwrap();
    assert_eq!(receipt, json!({"ok": true, "id": "T4", "scope": "all"}));
    assert_eq!(w.h.resolve("T4"), Err(Error::Denied));
    let list = w.tg(w.root, "list").unwrap();
    let rows = list.as_array().expect("rows");
    assert!(rows.iter().all(|row| row["id"] != json!("T4")), "{rows:?}");
    assert_eq!(w.events(), [(ConfigEventKind::Stopped, Some("all".to_string()))]);
    w.h.kernel_mut().fail(round);
}

#[test]
fn a_parked_program_target_does_not_turn_a_model_into_a_program() {
    let mut w = World::new();
    let sup = w.sup;
    w.h.allow(w.root, sup, "run").unwrap();
    w.h.allow(w.root, sup, "write:target").unwrap();
    // The replacement to a program target is parked: the contract says
    // program, the slot still runs the model.
    let now = w.tick();
    let round = w.turn(sup, now);
    assert_eq!(
        w.tg(
            w.root,
            r#"set T2 {"target":{"kind":"program","program":{"id":17,"function":"predict"}}}"#
        )
        .unwrap(),
        json!(true)
    );
    w.h.drain_events();
    // The kernel ends nothing here: only the RUN bit goes.
    let receipt = w.tg(w.root, "revoke T2 run").unwrap();
    assert_eq!(receipt, json!({"ok": true, "id": "T2", "revoked": ["run"]}));
    assert!(!w.h.kernel().permits(sup, Rights::RUN));
    assert!(w.h.kernel().permits(sup, Rights::FIRE));
    assert!(w.h.resolve("T2").is_ok());
    assert_eq!(w.events(), [(ConfigEventKind::Revoked, Some("run".to_string()))]);
    w.h.kernel_mut().fail(round);
}