//! Budget closure for `lifecycle.grace`: a confirmation round started from a
//! source event is charged like any other round; only the one-shot event
//! `Event::Grace` after silence stays free. It also pins the authorization
//! boundary that still lets a Ring 1 supervisor with the management switch
//! create such an instance and refuses the same creation to lower Rings.
use hyperreactor_kernel::{
    Decision, Handle, Kernel, Outcome, Rights, Ring, Turn,
    contract::{
        ConfigEventKind, Status, TriggerConfig,
        config::{
            BlockKind, BlockSpec, ConditionSpec, Edge, ExternalSpec, RenewMode, RpmClass,
            SourceKind,
        },
    },
    harness::{Error, Harness, schema},
    inference::Protocol,
    prompt::CachePoint,
    timing::Window,
    triggers::Event,
};
use serde_json::json;
use std::sync::Arc;

const MS: u64 = 1_000;
const HOUR: u64 = 3_600_000_000;

fn external(channel: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(HOUR);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c
}

fn periodic(first_ms: u64, period_ms: u64) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(HOUR);
    c.source.kind = SourceKind::Periodic;
    c.source.first_ms = Some(first_ms);
    c.source.period_ms = Some(period_ms);
    c.limits.budget.rpm_class = RpmClass::Reserved;
    c
}

fn once(at_ms: u64) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(HOUR);
    c.source.kind = SourceKind::Once;
    c.source.at_ms = Some(at_ms);
    c.limits.max_fires = Some(1);
    c
}

fn reg(k: &mut Kernel, slot: usize, config: TriggerConfig) -> Handle {
    k.register_config(slot, Ring::Reactor, Rights::ALL, Arc::new(config), 0)
        .unwrap_or_else(|e| panic!("registration failed: {e}"))
}

fn fire_external(k: &mut Kernel, h: Handle, channel: &str, now: u64) -> Turn {
    k.trigger(
        h,
        Event::ExternalChannel {
            channel: channel.to_string(),
        },
        now,
        || true,
    )
    .expect("the round starts")
}

fn fire_external_opt(k: &mut Kernel, h: Handle, channel: &str, now: u64) -> Option<Turn> {
    k.trigger(
        h,
        Event::ExternalChannel {
            channel: channel.to_string(),
        },
        now,
        || panic!("an exhausted instance must not ask admission for a round"),
    )
}

/// A source event on a `config.lifecycle.grace` instance is a confirmation
/// round, but it is also a charged round: it consumes one fire, records when
/// it fired, and cannot be renewed past the budget.
#[test]
fn config_grace_rounds_are_charged_and_renew_cannot_extend_the_budget() {
    let mut k = Kernel::new(8);
    let mut c = external("host");
    c.lifecycle.grace = true;
    c.limits.max_fires = Some(1);
    let h = reg(&mut k, 0, c);
    let t = fire_external(&mut k, h, "host", 10);
    assert!(t.is_grace(), "config grace keeps the confirmation marking");
    let s = k.state(h).unwrap();
    assert_eq!(s.fires(), 1, "the first confirmation is charged one fire");
    assert_eq!(s.remaining_fires(), Some(0));
    assert_eq!(s.last_fire_us(), Some(10));
    assert_eq!(s.status(), Status::InGrace);
    assert_eq!(
        k.finish(t, Decision::Renew),
        Outcome::Stopped,
        "renewing the last allowed round cannot buy another round"
    );
    let s = k.state(h).expect("the exhausted generation is still observable");
    assert_eq!(s.status(), Status::Exhausted);
    assert_eq!(s.fires(), 1);
    assert_eq!(s.remaining_fires(), Some(0));
    assert_eq!(s.inflight(), 0);
    assert_eq!(k.next_due_us(h), None);
    assert!(
        fire_external_opt(&mut k, h, "host", 11).is_none(),
        "an exhausted instance starts nothing"
    );
    assert!(k.trigger(h, Event::Grace, 11, || true).is_none());
    assert!(k.ready(12, |_| true).is_empty());
    let s = k.state(h).unwrap();
    assert_eq!(s.status(), Status::Exhausted);
    assert_eq!(s.fires(), 1, "a later source event or renewal does not revive it");
    let kinds: Vec<ConfigEventKind> = k.drain_events().into_iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&ConfigEventKind::Exhausted), "{kinds:?}");

    // Renewal still keeps a confirmation instance alive while budget remains;
    // every renewed round is charged, and the last one ends exhausted.
    let mut c = external("host");
    c.lifecycle.grace = true;
    c.limits.max_fires = Some(3);
    let h = reg(&mut k, 1, c);
    for round in 1..=3u64 {
        let now = 10 * round;
        let t = fire_external(&mut k, h, "host", now);
        assert!(t.is_grace());
        let s = k.state(h).unwrap();
        assert_eq!(s.fires(), round, "each confirmation round is charged");
        assert_eq!(s.last_fire_us(), Some(now));
        let outcome = k.finish(t, Decision::Renew);
        if round < 3 {
            assert_eq!(outcome, Outcome::Continued);
            assert_eq!(k.state(h).unwrap().status(), Status::Running);
        } else {
            assert_eq!(outcome, Outcome::Stopped);
            assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
        }
    }
    assert!(fire_external_opt(&mut k, h, "host", 100).is_none());
    assert_eq!(k.state(h).unwrap().fires(), 3);
}

/// A periodic confirmation instance advances its schedule when charged: the
/// same `now` must not re-fire it, and the next round is due one period later.
/// With `max_fires = 1` the first confirmation ends exhausted instead.
#[test]
fn config_grace_periodic_rounds_advance_instead_of_refiring_at_the_same_now() {
    let now = 100 * MS;
    let mut k = Kernel::new(8);
    let mut c = periodic(100, 100);
    c.lifecycle.grace = true;
    c.limits.max_fires = Some(1);
    let h = reg(&mut k, 0, c);
    assert_eq!(k.next_due_us(h), Some(now));
    let mut first = k.ready(now, |_| true);
    assert_eq!(first.len(), 1);
    let t = first.pop().unwrap();
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
    assert_eq!(k.next_due_us(h), None);
    assert!(k.ready(now, |_| true).is_empty());
    assert!(k.ready(now + 100 * MS, |_| true).is_empty());

    let mut c = periodic(100, 100);
    c.lifecycle.grace = true;
    c.limits.max_fires = Some(3);
    let h = reg(&mut k, 1, c);
    assert_eq!(k.next_due_us(h), Some(now));
    let mut first = k.ready(now, |_| true);
    assert_eq!(first.len(), 1);
    let t = first.pop().unwrap();
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    assert_eq!(k.next_due_us(h), Some(now + 100 * MS));
    assert!(k.next_due_us(h).unwrap() > now);
    assert!(k.ready(now, |_| true).is_empty(), "the same now must not re-fire the charged round");
    assert!(k.trigger(h, Event::Timer, now, || true).is_none());
    let mut second = k.ready(now + 100 * MS, |_| true);
    assert_eq!(second.len(), 1, "the next period fires again");
    let t = second.pop().unwrap();
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 2);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    assert_eq!(k.next_due_us(h), Some(now + 200 * MS));
    assert!(k.ready(now + 100 * MS, |_| true).is_empty());
    let mut third = k.ready(now + 200 * MS, |_| true);
    assert_eq!(third.len(), 1);
    let t = third.pop().unwrap();
    assert_eq!(k.state(h).unwrap().fires(), 3);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
    assert!(k.ready(now + 300 * MS, |_| true).is_empty());
}

/// The one free confirmation remains: a normal round that falls silent may
/// schedule one `Event::Grace` round. That round adds no fire and no expiry,
/// renewal returns to Running, and only a new source event charges again.
#[test]
fn event_grace_is_still_a_free_one_shot_confirmation() {
    let mut k = Kernel::new(8);
    let mut c = external("host");
    c.limits.max_fires = Some(3);
    let h = reg(&mut k, 0, c);
    let expires = k.config(h).unwrap().limits.expires_at_us;
    let t = fire_external(&mut k, h, "host", 1);
    assert!(!t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(t, Decision::Silent), Outcome::ScheduleGrace);
    assert_eq!(k.state(h).unwrap().status(), Status::PendingGrace);
    let g = k.trigger(h, Event::Grace, 2, || true).expect("one Grace round");
    assert!(g.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1, "Event::Grace adds no fire");
    assert_eq!(k.state(h).unwrap().last_fire_us(), Some(1));
    assert!(
        k.trigger(h, Event::Grace, 2, || true).is_none(),
        "only one confirmation per silence"
    );
    assert_eq!(k.finish(g, Decision::Renew), Outcome::Continued);
    let s = k.state(h).unwrap();
    assert_eq!(s.status(), Status::Running);
    assert_eq!(s.fires(), 1);
    assert_eq!(k.config(h).unwrap().limits.expires_at_us, expires);
    assert!(
        k.trigger(h, Event::Grace, 2, || true).is_none(),
        "a renewed Grace round does not chain another"
    );
    let t = fire_external(&mut k, h, "host", 3);
    assert_eq!(k.state(h).unwrap().fires(), 2, "the next normal round charges again");
    assert_eq!(k.finish(t, Decision::Silent), Outcome::ScheduleGrace);
    let g = k.trigger(h, Event::Grace, 4, || true).expect("second Grace round");
    assert_eq!(k.state(h).unwrap().fires(), 2);
    assert_eq!(
        k.finish(g, Decision::Silent),
        Outcome::Stopped,
        "silent confirmation stops without adding a fire"
    );
    assert!(k.state(h).is_none(), "silent Grace ends the instance");
    assert!(fire_external_opt(&mut k, h, "host", 5).is_none());
    assert!(k.trigger(h, Event::Grace, 5, || true).is_none());
}

/// One-shot forms stay one round even with `lifecycle.grace`: a `once` source
/// is spent by its charged round, and `renew_mode = once` ends after it.
#[test]
fn once_sources_and_once_renew_mode_stop_after_one_grace_round() {
    let mut k = Kernel::new(8);
    let mut c = once(10);
    c.lifecycle.grace = true;
    let h = reg(&mut k, 0, c);
    assert_eq!(k.next_due_us(h), Some(10 * MS));
    let t = k.trigger(h, Event::Timer, 10 * MS, || true).expect("the one shot fires");
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert_eq!(k.state(h).unwrap().status(), Status::Exhausted);
    assert!(k.trigger(h, Event::Timer, 10 * MS, || true).is_none());
    assert!(k.trigger(h, Event::Grace, 11 * MS, || true).is_none());
    assert!(k.ready(20 * MS, |_| true).is_empty());
    assert_eq!(k.state(h).unwrap().fires(), 1);

    let mut c = external("host");
    c.lifecycle.grace = true;
    c.lifecycle.renew_mode = RenewMode::Once;
    c.limits.max_fires = Some(5);
    let h = reg(&mut k, 1, c);
    let t = fire_external(&mut k, h, "host", 1);
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert!(fire_external_opt(&mut k, h, "host", 2).is_none(), "no second round");
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Stopped);
    assert!(k.state(h).is_none_or(|s| s.status() == Status::Revoked));
    assert!(fire_external_opt(&mut k, h, "host", 3).is_none());
    assert!(k.trigger(h, Event::Grace, 3, || true).is_none());
}

/// The rest of the charged bookkeeping also applies to a config-grace source:
/// a condition cooldown still holds, and expiry still wins.
#[test]
fn config_grace_condition_cooldown_and_expiry_still_apply() {
    let mut k = Kernel::new(8);
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(HOUR);
    c.limits.max_fires = Some(10);
    c.source.kind = SourceKind::Condition;
    c.source.condition = Some(ConditionSpec {
        r#ref: "flag".to_string(),
        edge: Edge::Rising,
        cooldown_ms: 50,
    });
    c.lifecycle.grace = true;
    let h = reg(&mut k, 0, c);
    let flag = |value: bool| Event::ConditionNamed {
        name: "flag".to_string(),
        value,
    };
    let t = k.trigger(h, flag(true), 10 * MS, || true).expect("rising edge");
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 1);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    // The charged round writes the cooldown; a falling value only rearms.
    assert!(k.trigger(h, flag(false), 20 * MS, || true).is_none());
    assert!(k.trigger(h, flag(true), 30 * MS, || true).is_none());
    assert_eq!(k.state(h).unwrap().fires(), 1, "the edge inside cooldown is not charged");
    assert!(k.trigger(h, flag(false), 40 * MS, || true).is_none());
    let t = k.trigger(h, flag(true), 60 * MS, || true).expect("after the cooldown");
    assert!(t.is_grace());
    assert_eq!(k.state(h).unwrap().fires(), 2);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);

    let mut c = external("host");
    c.lifecycle.grace = true;
    c.limits.expires_at_us = Some(100);
    c.limits.max_fires = Some(10);
    let h = reg(&mut k, 1, c);
    let t = fire_external(&mut k, h, "host", 50);
    assert_eq!(k.finish(t, Decision::Renew), Outcome::Continued);
    assert!(fire_external_opt(&mut k, h, "host", 100).is_none());
    assert_eq!(k.state(h).unwrap().status(), Status::Expired);
    assert!(fire_external_opt(&mut k, h, "host", 101).is_none());
}

const VERBS: &[&str] = &[
    "read", "write", "new", "copy", "reincarnate", "pause", "resume", "stop", "delete",
];

fn model_instance(channel: &str, tag: &str) -> TriggerConfig {
    let mut c = TriggerConfig::default();
    c.limits.expires_at_us = Some(HOUR);
    c.source.kind = SourceKind::External;
    c.source.external = Some(ExternalSpec {
        channel: channel.to_string(),
    });
    c.input.blocks = vec![BlockSpec {
        kind: BlockKind::Text,
        text: tag.to_string(),
        ..Default::default()
    }];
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

/// Commit the issuing round, which resolves the `new self` child it staged.
fn commit_turn(h: &mut Harness, t: Turn, now: u64) {
    let k = h.kernel_mut();
    let s = k.open_stream(t, now).expect("the issuing stream opens");
    k.close_stream(s, now).expect("the stream closes");
    let mut t = k
        .collect_stream(s, &mut Window::new(1))
        .expect("the turn returns")
        .expect("the stream had a turn");
    assert!(
        k.commit_branch(&mut t, vec![json!({"role": "assistant", "content": "done"})]).is_some(),
        "the issuing round commits"
    );
    k.fail(t);
}

/// P8: Ring 1 with the host management switch still creates a grace child, but
/// the child's own default RENEW is held to its budget. Ring 2 and a default
/// Ring 1 (no management switch) still cannot create or edit grace.
#[test]
fn ring1_management_creates_a_grace_child_but_its_budget_is_still_enforced() {
    let mut k = Kernel::new(12);
    let sup = k
        .register_config(
            0,
            Ring::Supervisor,
            Rights::ALL,
            Arc::new(model_instance("sup", "sup")),
            0,
        )
        .unwrap();
    let leaf = k
        .register_config(
            1,
            Ring::Reactor,
            Rights::ALL,
            Arc::new(model_instance("leaf", "leaf")),
            0,
        )
        .unwrap();
    assert!(k.bind_config_prompt(sup, point("sup")));
    assert!(k.bind_config_prompt(leaf, point("leaf")));
    let mut h = Harness::new(k);
    for verb in VERBS {
        h.allow(sup, sup, verb).unwrap();
        h.allow(sup, sup, &format!("@@{verb}")).unwrap();
    }
    // `new self` needs NEW on self plus the separate COMMIT right.
    for op in ["commit", "@@commit"] {
        h.allow(sup, sup, op).unwrap();
    }
    let child_patch = json!({
        "source": {"kind": "periodic", "period_ms": 100, "first_ms": null, "at_ms": null, "condition": null, "signal": null, "external": null},
        "limits": {"max_fires": 1, "budget": {"rpm_class": "reserved"}},
        "lifecycle": {"grace": true},
        "input": {"blocks": [{"kind": "text", "text": "grace child"}]},
    })
    .to_string();

    // Ring 2 has only renewal: no creation verb and no set reaches grace.
    let mut leaf_turn = h
        .kernel_mut()
        .trigger(leaf, Event::ExternalChannel { channel: "leaf".into() }, 1, || true)
        .unwrap();
    assert_eq!(
        h.tg(&mut leaf_turn, &format!("new self {child_patch}"), 1),
        Err(Error::Denied)
    );
    assert_eq!(
        h.tg(&mut leaf_turn, &format!("copy T1 {child_patch}"), 1),
        Err(Error::Denied)
    );
    assert_eq!(
        h.tg(&mut leaf_turn, &format!("reincarnate T1 {child_patch}"), 1),
        Err(Error::Denied)
    );
    assert_eq!(
        h.tg(&mut leaf_turn, r#"set T1 {"lifecycle":{"grace":true}}"#, 1),
        Err(Error::Denied)
    );
    h.kernel_mut().fail(leaf_turn);

    // Ring 1 without management: only the default subset is exposed, and a
    // set of grace stays refused as immutable rather than editable.
    let mut sup_turn = h
        .kernel_mut()
        .trigger(sup, Event::ExternalChannel { channel: "sup".into() }, 2, || true)
        .unwrap();
    assert_eq!(
        h.tg(&mut sup_turn, &format!("new self {child_patch}"), 2),
        Err(Error::Denied)
    );
    assert_eq!(
        h.tg(&mut sup_turn, &format!("copy T1 {child_patch}"), 2),
        Err(Error::Denied)
    );
    assert_eq!(
        h.tg(&mut sup_turn, &format!("reincarnate T1 {child_patch}"), 2),
        Err(Error::Denied)
    );
    assert_eq!(
        h.tg(&mut sup_turn, r#"set T1 {"lifecycle":{"grace":true}}"#, 2),
        Err(Error::Invalid)
    );
    h.kernel_mut().fail(sup_turn);

    // Ring 1 with the host management switch creates the child by `new self`
    // once the host grants NEW (+ COMMIT for self).
    assert!(h.kernel_mut().enable_management(sup, true));
    let mut sup_turn = h
        .kernel_mut()
        .trigger(sup, Event::ExternalChannel { channel: "sup".into() }, 3, || true)
        .unwrap();
    let receipt = h
        .tg(&mut sup_turn, &format!("new self {child_patch}"), 3)
        .expect("an authorized Ring 1 manager creates the grace child");
    let id = receipt.as_str().expect("child id").to_string();
    commit_turn(&mut h, sup_turn, 3);
    let child = h.resolve(&id).expect("the committed child is live");
    assert_eq!(id, "T3");
    let cfg = h.kernel().config(child).expect("child config").clone();
    assert!(cfg.lifecycle.grace);
    assert_eq!(cfg.limits.max_fires, Some(1));
    assert!(
        h.kernel().permits(child, Rights::RENEW),
        "a child inherits the default renewal bit"
    );
    let due = h.kernel().next_due_us(child).expect("periodic child has a slot");
    assert!(due > 3);
    let first = h.kernel_mut().ready(due, |_| true);
    assert_eq!(first.len(), 1);
    let mut first = first.into_iter().next().unwrap();
    assert!(first.is_grace());
    assert_eq!(h.kernel().state(child).unwrap().fires(), 1);
    assert_eq!(
        h.tg(&mut first, "+", due),
        Ok(json!(true)),
        "the child may still ask to renew"
    );
    assert_eq!(
        h.finish(first),
        Outcome::Stopped,
        "renewing the last allowed round cannot keep the child alive"
    );
    let s = h.kernel().state(child).unwrap();
    assert_eq!(s.status(), Status::Exhausted);
    assert_eq!(s.fires(), 1);
    assert_eq!(s.remaining_fires(), Some(0));
    assert_eq!(h.kernel().next_due_us(child), None);
    assert!(h.kernel_mut().ready(due, |_| true).is_empty(), "no same-now re-fire");
    assert!(h.kernel_mut().ready(due + 100 * MS, |_| true).is_empty());
    assert!(
        h.kernel_mut()
            .trigger(child, Event::Timer, due, || true)
            .is_none()
    );
    assert!(
        h.kernel_mut()
            .trigger(child, Event::Grace, due, || true)
            .is_none()
    );
    assert_eq!(h.kernel().state(child).unwrap().status(), Status::Exhausted);
    assert_eq!(h.kernel().state(child).unwrap().fires(), 1);
    assert_eq!(h.resolve(&id), Err(Error::Denied));
}
