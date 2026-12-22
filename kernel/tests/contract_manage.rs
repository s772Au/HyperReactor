//! The management reducer: permissions per leaf, atomic edits, optimistic
//! concurrency, `get` filtering, `copy` and `new` semantics, lifecycle
//! commands, receipts and pending effects.

use std::collections::{BTreeMap, BTreeSet};

use hyperreactor_kernel::contract::config::{
    BlockSpec, FeedSpec, FeedWindow, GuardSpec, LatestWindow, Ring, RpmClass, Scope, SourceKind,
    TargetKind, TriggerConfig,
};
use hyperreactor_kernel::contract::delta::{Reject, apply_delta};
use hyperreactor_kernel::contract::event::{Actor, ConfigEventKind};
use hyperreactor_kernel::contract::field::FieldPath;
use hyperreactor_kernel::contract::manage::{
    BASE_SELF_RIGHTS, Bits, Effect, Host, MAX_HIDDEN_PATHS, MAX_LIST_ROWS, MAX_PERMS_ROWS,
    MAX_RIGHTS_PER_ROW, MAX_SHORT_LEN, Outcome, World, apply, named_leaves,
};
use hyperreactor_kernel::contract::perm::{
    GrantId, GrantView, Level, PermStore, Principal, Right, Rings, Verb,
};
use hyperreactor_kernel::contract::state::{StateParts, Status};
use hyperreactor_kernel::contract::tg::{
    Anchor, ErrorCode, Exposure, TgCommand, TgError, parse,
};
use hyperreactor_kernel::contract::version::ConfigStore;
use serde_json::{Value, json};

struct TestHost {
    rings: BTreeMap<String, Ring>,
    anchors: BTreeSet<String>,
    admit: bool,
    admits_calls: u32,
    next: u32,
    slots: u32,
}

impl Rings for TestHost {
    fn ring(&self, trigger: &str) -> Option<Ring> {
        self.rings.get(trigger).copied()
    }
}

impl Host for TestHost {
    fn admits(&mut self, _config: &TriggerConfig) -> bool {
        self.admits_calls += 1;
        self.admit
    }

    fn resolve_anchor(&mut self, anchor: &Anchor, _operator: &str) -> Option<String> {
        let text = anchor.to_string();
        self.anchors.contains(&text).then_some(text)
    }

    fn allocate_id(&mut self) -> Option<String> {
        if self.slots == 0 {
            return None;
        }
        self.slots -= 1;
        let id = format!("T{}", self.next);
        self.next += 1;
        Some(id)
    }
}

fn path(text: &str) -> FieldPath {
    FieldPath::parse(text).expect("path parses")
}

fn periodic_llm() -> TriggerConfig {
    let mut config = TriggerConfig::default();
    config.source.kind = SourceKind::Periodic;
    config.source.period_ms = Some(100);
    config.limits.max_fires = Some(30);
    config.limits.budget.rpm_class = RpmClass::Reserved;
    config.input.blocks.push(BlockSpec {
        text: "watch the screen".to_string(),
        ..BlockSpec::default()
    });
    config
}

fn fresh_state(config: &TriggerConfig, now_us: u64) -> StateParts {
    StateParts {
        status: Status::Running,
        remaining_fires: config.limits.max_fires.map(u64::from),
        created_at_us: now_us,
        updated_at_us: now_us,
        ..StateParts::default()
    }
}

struct Fixture {
    perms: PermStore,
    configs: BTreeMap<String, ConfigStore>,
    states: BTreeMap<String, StateParts>,
    host: TestHost,
    now_us: u64,
}

impl Fixture {
    fn new() -> Self {
        let mut fixture = Self {
            perms: PermStore::new(),
            configs: BTreeMap::new(),
            states: BTreeMap::new(),
            host: TestHost {
                rings: BTreeMap::new(),
                anchors: ["base", "self", "T1", "T2", "T3", "C12"]
                    .map(String::from)
                    .into_iter()
                    .collect(),
                admit: true,
                admits_calls: 0,
                next: 4,
                slots: 8,
            },
            now_us: 1_000,
        };
        fixture.add("T1", Ring::Supervisor, periodic_llm());
        fixture.add("T2", Ring::Reactor, periodic_llm());
        fixture.add("T3", Ring::Supervisor, periodic_llm());
        fixture
    }

    fn add(&mut self, id: &str, ring: Ring, config: TriggerConfig) {
        let (store, _, _) = ConfigStore::create(config, self.now_us, Actor::Host).expect("valid");
        let state = fresh_state(store.config(), self.now_us);
        self.configs.insert(id.to_string(), store);
        self.states.insert(id.to_string(), state);
        self.host.rings.insert(id.to_string(), ring);
    }

    /// A host root grant.
    fn root(&mut self, holder: &str, target: &str, right: Right, level: Level) -> GrantId {
        self.perms
            .grant(
                Principal::Host,
                Principal::trigger(holder),
                target,
                right,
                level,
                self.now_us,
                &self.host,
            )
            .expect("host root")
    }

    fn use_right(&mut self, holder: &str, target: &str, right: Right) -> GrantId {
        self.root(holder, target, right, Level::Use)
    }

    fn world(&mut self) -> World<'_> {
        World {
            perms: &mut self.perms,
            configs: &mut self.configs,
            states: &mut self.states,
            host: &mut self.host,
            now_us: self.now_us,
        }
    }

    fn exposure(&self, operator: &str) -> Exposure {
        Exposure::complete(self.host.ring(operator).unwrap_or(Ring::System))
    }

    /// Parse and apply one command line with the operator's own exposure.
    fn run(&mut self, operator: &str, line: &str) -> Result<Outcome, TgError> {
        let exposure = self.exposure(operator);
        self.run_with(exposure, operator, line)
    }

    fn run_with(
        &mut self,
        exposure: Exposure,
        operator: &str,
        line: &str,
    ) -> Result<Outcome, TgError> {
        let command = parse(line, exposure)?;
        apply(&mut self.world(), operator, exposure, &command)
    }

    fn version(&self, id: &str) -> u64 {
        self.configs[id].version().get()
    }

    fn config(&self, id: &str) -> &TriggerConfig {
        self.configs[id].config()
    }
}

fn rights_of(fixture: &Fixture, holder: &str, target: &str) -> Vec<String> {
    fixture
        .perms
        .list(&Principal::trigger(holder), target)
        .iter()
        .map(|view| format!("{}{}", view.level.mark(), view.right))
        .collect()
}

#[test]
fn set_is_atomic_and_checks_every_leaf() {
    let mut f = Fixture::new();
    f.use_right("T1", "T2", Right::write(path("source.period_ms")));
    f.use_right("T1", "T2", Right::write(path("inference.effort")));

    // One leaf of the wrong type: the whole patch is refused.
    let error = f
        .run(
            "T1",
            "set T2 {\"source\":{\"period_ms\":200},\"inference\":{\"effort\":\"turbo\"}}",
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
    assert_eq!(f.version("T2"), 1);
    assert_eq!(f.config("T2").source.period_ms, Some(100));

    // One leaf without a grant: the whole patch is refused.
    let error = f
        .run(
            "T1",
            "set T2 {\"source\":{\"period_ms\":200},\"limits\":{\"max_fires\":5}}",
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    assert!(error.message().contains("limits.max_fires"), "{error}");
    assert_eq!(f.version("T2"), 1);
    assert_eq!(f.config("T2").source.period_ms, Some(100));
    assert_eq!(f.config("T2").limits.max_fires, Some(30));

    // Both leaves authorized: one version, one event, two changes.
    let outcome = f
        .run(
            "T1",
            "set T2 {\"source\":{\"period_ms\":200},\"inference\":{\"effort\":\"low\"}}",
        )
        .expect("edit applies");
    assert_eq!(f.version("T2"), 2);
    assert_eq!(f.config("T2").source.period_ms, Some(200));
    assert_eq!(outcome.receipt.json["version"], json!(2));
    assert_eq!(
        outcome.receipt.json["changed"],
        json!(["inference.effort", "source.period_ms"])
    );
    assert_eq!(outcome.receipt.short, "ok T2 v2");
    assert_eq!(outcome.events.len(), 1);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Edited);
    assert_eq!(outcome.events[0].by, Actor::Trigger("T1".into()));
    assert_eq!(outcome.events[0].version.get(), 2);
    // The period is budget-relevant: admission has to run again.
    assert_eq!(outcome.effects, vec![Effect::ReAdmit { target: "T2".into() }]);

    // A patch that changes nothing is refused and keeps the version.
    let error = f
        .run("T1", "set T2 {\"source\":{\"period_ms\":200}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
    assert_eq!(error.message(), "the delta changes no leaf");
    assert_eq!(f.version("T2"), 2);

    // A prefix grant covers its sub-paths; an alias is a write right.
    f.use_right("T3", "T2", Right::parse("ms").unwrap());
    f.run("T3", "set T2 {\"source\":{\"period_ms\":150}}").expect("alias covers");
    assert_eq!(f.config("T2").source.period_ms, Some(150));
    let error = f.run("T3", "set T2 {\"source\":{\"jitter_ms\":5}}").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);

    // Fields a delta may never edit keep their own codes.
    f.use_right("T1", "T2", Right::whole(Verb::Write));
    let error = f.run("T1", "set T2 {\"identity\":{\"ring\":\"system\"}}").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Immutable);
    let error = f.run("T1", "set T2 {\"lifecycle\":{\"grace\":true}}").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Immutable);
    let error = f.run("T1", "set T2 {\"nowhere\":1}").unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnknownField);
    let error = f.run("T1", "set T2 {\"source\":{\"kind\":\"nowhere\"}}").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
}

#[test]
fn optimistic_concurrency_and_no_oracle_for_unauthorized_callers() {
    let mut f = Fixture::new();
    f.use_right("T1", "T2", Right::whole(Verb::Write));

    f.run("T1", "set T2 {\"v\":1,\"source\":{\"period_ms\":200}}")
        .expect("matching version");
    assert_eq!(f.version("T2"), 2);

    let error = f
        .run("T1", "set T2 {\"v\":1,\"source\":{\"period_ms\":300}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::VersionConflict);
    assert_eq!(f.version("T2"), 2);
    assert_eq!(f.config("T2").source.period_ms, Some(200));

    f.run("T1", "set T2 {\"v\":2,\"source\":{\"period_ms\":300}}")
        .expect("matching version");
    assert_eq!(f.version("T2"), 3);
    f.run("T1", "set T2 {\"source\":{\"period_ms\":400}}")
        .expect("no condition");
    assert_eq!(f.version("T2"), 4);

    for bad in ["set T2 {\"v\":0,\"source\":{\"period_ms\":1}}", "set T2 {\"v\":\"4\",\"source\":{\"period_ms\":1}}", "set T2 {\"v\":1.5,\"source\":{\"period_ms\":1}}"] {
        assert_eq!(f.run("T1", bad).unwrap_err().code(), ErrorCode::Invalid, "{bad}");
    }
    assert_eq!(f.version("T2"), 4);

    // T3 holds nothing on T2. Whatever it sends, it learns nothing about the
    // configuration: the answer is `permission`, never a validation verdict.
    for line in [
        "set T2 {\"source\":{\"period_ms\":\"abc\"}}",
        "set T2 {\"source\":{\"kind\":\"periodic\"}}",
        "set T2 {\"source\":{\"period_ms\":200},\"limits\":{\"max_fires\":null}}",
        "set T2 {\"v\":9,\"source\":{\"period_ms\":200}}",
        "get T2",
        "get T2 source",
        "pause T2",
        "stop T2",
        "delete T2",
        "copy T2",
        "extend T2 {\"limits\":{\"max_fires\":1}}",
    ] {
        let error = f.run("T3", line).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Permission, "{line}: {error}");
    }
    assert_eq!(f.version("T2"), 4);
}

#[test]
fn get_shows_only_readable_leaves() {
    let mut f = Fixture::new();
    f.use_right("T1", "T2", Right::read(path("source")));
    f.use_right("T1", "T2", Right::read(path("input.blocks[*].text")));

    let outcome = f.run("T1", "get T2").expect("readable");
    let receipt = &outcome.receipt.json;
    assert_eq!(receipt["id"], json!("T2"));
    assert_eq!(receipt["version"], json!(1));
    assert_eq!(receipt["config"]["source"]["kind"], json!("periodic"));
    assert_eq!(receipt["config"]["source"]["period_ms"], json!(100));
    assert_eq!(receipt["config"]["input"]["blocks"][0]["text"], json!("watch the screen"));
    assert!(receipt["config"].get("limits").is_none());
    assert!(receipt["config"].get("inference").is_none());
    assert!(receipt["config"]["input"]["blocks"][0].get("kind").is_none());
    assert_eq!(receipt["state"]["status"], json!("running"));
    assert_eq!(receipt["state"]["remaining_fires"], json!(30));

    let hidden: Vec<&str> = receipt["hidden"]
        .as_array()
        .expect("hidden list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(hidden.contains(&"limits.max_fires"));
    assert!(hidden.contains(&"inference.effort"));
    assert!(hidden.contains(&"input.blocks[0].kind"));
    assert!(!hidden.contains(&"source.period_ms"));
    assert!(!hidden.contains(&"input.blocks[0].text"));
    // Sorted by path, cut at the cap, and without a count of the rest.
    let mut sorted = hidden.clone();
    sorted.sort_unstable();
    assert_eq!(hidden, sorted);
    assert!(hidden.len() <= MAX_HIDDEN_PATHS);
    assert!(receipt.get("hidden_more").is_none());
    // A second reader with the same grants sees the same list, whatever
    // order the tree is walked in.
    let again = f.run("T1", "get T2").expect("readable");
    assert_eq!(again.receipt.json["hidden"], receipt["hidden"]);

    // A path nobody may read is a permission error, not an empty answer.
    assert_eq!(f.run("T1", "get T2 limits").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(f.run("T1", "get T2 inference.effort").unwrap_err().code(), ErrorCode::Permission);

    // A path with something readable shows that part.
    let outcome = f.run("T1", "get T2 source.period_ms").expect("readable");
    assert_eq!(outcome.receipt.json["config"], json!({"source": {"period_ms": 100}}));

    // Whole-target read: nothing is hidden.
    f.use_right("T3", "T2", Right::whole(Verb::Read));
    let outcome = f.run("T3", "get T2").expect("readable");
    assert_eq!(outcome.receipt.json["hidden"], json!([]));
    assert_eq!(outcome.receipt.json["config"]["limits"]["max_fires"], json!(30));
    assert_eq!(outcome.receipt.json["config"]["inference"]["effort"], json!("none"));
    assert_eq!(outcome.receipt.short, "ok T2 v1 running");

    // Without a read grant an unknown Trigger and a known one look the same.
    assert_eq!(f.run("T1", "get T9").unwrap_err().code(), ErrorCode::Permission);
    // With one, a Trigger the host knows but the world does not is not found.
    f.use_right("T3", "T3", Right::whole(Verb::Read));
    f.configs.remove("T3");
    assert_eq!(f.run("T3", "get T3").unwrap_err().code(), ErrorCode::NotFound);

    // A big tree: the hidden list is cut at the cap, in path order, and
    // says nothing about how many leaves were left out.
    let mut big = Fixture::new();
    let mut wide = periodic_llm();
    for n in 1..=8 {
        wide.input.blocks.push(BlockSpec::default());
        wide.capture.feeds.push(FeedSpec {
            id: n,
            window: FeedWindow { latest: Some(LatestWindow::default()), ..FeedWindow::default() },
            ..FeedSpec::default()
        });
    }
    big.add("T7", Ring::Reactor, wide);
    big.use_right("T1", "T7", Right::read(path("source")));
    let outcome = big.run("T1", "get T7").expect("readable");
    let hidden: Vec<&str> = outcome.receipt.json["hidden"]
        .as_array()
        .expect("hidden list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(hidden.len(), MAX_HIDDEN_PATHS);
    let mut sorted = hidden.clone();
    sorted.sort_unstable();
    assert_eq!(hidden, sorted);
    assert_eq!(hidden[0], "capture.budget.max_bytes");
    assert!(outcome.receipt.json.get("hidden_more").is_none());
}

#[test]
fn copy_copies_the_configuration_but_no_grant_and_no_counter() {
    let mut f = Fixture::new();
    f.use_right("T1", "T2", Right::whole(Verb::Read));
    f.use_right("T1", "T2", Right::whole(Verb::New));
    f.use_right("T1", "T2", Right::whole(Verb::Copy));
    f.use_right("T1", "T2", Right::whole(Verb::Hid));
    f.use_right("T1", "T2", Right::write(path("source.period_ms")));
    // Grants on the source that must not travel with the copy.
    f.use_right("T3", "T2", Right::write(path("source")));
    f.use_right("T2", "T3", Right::whole(Verb::Stop));
    // The source has been running.
    let state = f.states.get_mut("T2").expect("state");
    state.fires = 7;
    state.remaining_fires = Some(23);
    state.inflight = 2;
    state.last_fire_us = Some(500);

    let outcome = f
        .run("T1", "copy T2 {\"source\":{\"period_ms\":250}}")
        .expect("copy");
    let id = outcome.receipt.json["id"].as_str().expect("id").to_string();
    assert_eq!(id, "T4");
    assert_eq!(outcome.receipt.short, "ok T4");

    // Configuration: the source plus the delta.
    let copy = f.config(&id);
    assert_eq!(copy.source.period_ms, Some(250));
    assert_eq!(copy.source.kind, SourceKind::Periodic);
    assert_eq!(copy.limits.max_fires, Some(30));
    assert_eq!(copy.limits.budget.rpm_class, RpmClass::Reserved);
    assert_eq!(copy.input.blocks[0].text, "watch the screen");
    assert_eq!(copy.identity.owner, "T1");
    assert_eq!(copy.identity.ring, Ring::Reactor);
    assert_eq!(copy.identity.id, "T4");
    assert_eq!(copy.context.anchor, "base");

    // Runtime: nothing consumed, nothing in flight.
    let state = &f.states[&id];
    assert_eq!(state.fires, 0);
    assert_eq!(state.remaining_fires, Some(30));
    assert_eq!(state.inflight, 0);
    assert_eq!(state.last_fire_us, None);
    assert_eq!(state.status, Status::Running);

    // Permissions: the base rights on itself, the creator's own use rights on
    // the source (capability verbs excluded), and nothing from anybody else.
    let own: Vec<Verb> = f
        .perms
        .list(&Principal::trigger(&id), &id)
        .iter()
        .map(|view| view.right.verb)
        .collect();
    assert_eq!(own, BASE_SELF_RIGHTS.to_vec());
    assert!(f.perms.list(&Principal::trigger(&id), "T3").is_empty());
    assert!(f.perms.list(&Principal::trigger("T3"), &id).is_empty());
    assert_eq!(
        rights_of(&f, "T1", &id),
        vec![
            "read".to_string(),
            "new".to_string(),
            "copy".to_string(),
            "write:source.period_ms".to_string(),
        ]
    );
    // The source keeps its own grants.
    assert!(!rights_of(&f, "T3", "T2").is_empty());

    // The creator's mirrored rights are issued by the host, but they are no
    // roots: each one derives from the grant on the source and dies with it.
    let mirrored = f.perms.list(&Principal::trigger("T1"), &id);
    assert!(mirrored.iter().all(|view| view.issuer == Principal::Host && !view.root));
    assert!(mirrored.iter().all(|view| view.upstream.len() == 1));
    let source_read = f
        .perms
        .list(&Principal::trigger("T1"), "T2")
        .into_iter()
        .find(|view| view.right == Right::whole(Verb::Read))
        .expect("read on the source");
    let mirrored_read = mirrored
        .iter()
        .find(|view| view.right == Right::whole(Verb::Read))
        .expect("read on the copy");
    assert_eq!(mirrored_read.upstream, vec![source_read.id]);
    f.perms
        .revoke(&Principal::Host, source_read.id)
        .expect("the host takes the source grant back");
    assert_eq!(
        rights_of(&f, "T1", &id),
        vec![
            "new".to_string(),
            "copy".to_string(),
            "write:source.period_ms".to_string(),
        ]
    );
    assert_eq!(
        f.run("T1", "get T4").unwrap_err().code(),
        ErrorCode::Permission
    );
    // The base rights on the copy are roots and stay.
    assert_eq!(
        f.perms
            .list(&Principal::trigger(&id), &id)
            .iter()
            .filter(|view| view.root)
            .count(),
        BASE_SELF_RIGHTS.len()
    );

    // Effects and events.
    assert_eq!(outcome.effects.len(), 1);
    let Effect::Register { id: effect_id, config, owner, deferred } = &outcome.effects[0] else {
        panic!("expected a registration");
    };
    assert_eq!(effect_id, &id);
    assert_eq!(owner, "T1");
    assert!(!deferred);
    assert_eq!(config.source.period_ms, Some(250));
    assert_eq!(outcome.events.len(), 1);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Created);
    assert_eq!(outcome.grants.len(), BASE_SELF_RIGHTS.len() + 4);

    // All three rights are needed.
    let mut g = Fixture::new();
    g.use_right("T1", "T2", Right::whole(Verb::Read));
    g.use_right("T1", "T2", Right::whole(Verb::New));
    assert_eq!(g.run("T1", "copy T2").unwrap_err().code(), ErrorCode::Permission);
    // `copy T2` without a patch is the same command.
    g.use_right("T1", "T2", Right::whole(Verb::Copy));
    g.run("T1", "copy T2").expect("plain copy");
    assert_eq!(g.config("T4").source.period_ms, Some(100));
}

#[test]
fn stop_fire_and_stop_all_leave_different_effects() {
    let mut f = Fixture::new();
    f.use_right("T1", "T2", Right::whole(Verb::Stop));
    f.use_right("T1", "T3", Right::whole(Verb::Stop));
    f.use_right("T1", "T2", Right::whole(Verb::Delete));
    f.use_right("T3", "T2", Right::whole(Verb::Read));

    // fire: one permission bit, the instance stays.
    let outcome = f.run("T1", "stop T2").expect("stop fire");
    assert_eq!(
        outcome.effects,
        vec![Effect::Revoke { target: "T2".into(), bits: Bits::Verbs(vec![Verb::Fire]) }]
    );
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Revoked);
    assert_eq!(outcome.events[0].note.as_deref(), Some("fire"));
    assert_eq!(f.states["T2"].status, Status::Revoked);
    assert!(f.configs.contains_key("T2"));
    assert!(!rights_of(&f, "T3", "T2").is_empty());
    assert_eq!(outcome.receipt.json["scope"], json!("fire"));
    assert_eq!(outcome.receipt.short, "ok");
    // `stop T2 fire` is the same command.
    assert_eq!(
        f.run("T1", "stop T2 fire").unwrap().effects,
        outcome.effects
    );

    // all: every bit, the generation retires, its grants die.
    let outcome = f.run("T1", "stop T3 all").expect("stop all");
    assert_eq!(
        outcome.effects,
        vec![
            Effect::Revoke { target: "T3".into(), bits: Bits::All },
            Effect::Retire { target: "T3".into() },
        ]
    );
    assert_ne!(outcome.effects, vec![Effect::Revoke { target: "T3".into(), bits: Bits::Verbs(vec![Verb::Fire]) }]);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Stopped);
    assert_eq!(outcome.events[0].note.as_deref(), Some("all"));
    assert!(!f.configs.contains_key("T3"));
    assert!(!f.states.contains_key("T3"));
    assert!(rights_of(&f, "T1", "T3").is_empty());
    // The grants are gone, so the Trigger is no longer readable: an
    // unauthorized caller cannot tell it from one that never existed.
    assert_eq!(f.run("T1", "get T3").unwrap_err().code(), ErrorCode::Permission);

    // delete: the same teardown, its own event.
    let outcome = f.run("T1", "delete T2").expect("delete");
    assert_eq!(
        outcome.effects,
        vec![
            Effect::Revoke { target: "T2".into(), bits: Bits::All },
            Effect::Retire { target: "T2".into() },
        ]
    );
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Deleted);
    assert!(!f.configs.contains_key("T2"));
    assert!(rights_of(&f, "T3", "T2").is_empty());

    // `stop` does not stand in for `delete`, and an unknown target looks
    // like one the caller may not stop.
    let mut g = Fixture::new();
    g.use_right("T1", "T2", Right::whole(Verb::Stop));
    assert_eq!(g.run("T1", "delete T2").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(g.run("T1", "stop T9").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(g.run("T1", "stop T3").unwrap_err().code(), ErrorCode::Permission);
    // `stop fire` leaves the permission store alone: the contract's `fire`
    // verb and the kernel's bits are two models.
    g.use_right("T2", "T2", Right::whole(Verb::Fire));
    g.run("T1", "stop T2").expect("stop fire");
    assert_eq!(rights_of(&g, "T2", "T2"), vec!["fire".to_string()]);
}

#[test]
fn new_takes_the_target_from_the_patch() {
    let mut f = Fixture::new();
    f.use_right("T1", "T1", Right::whole(Verb::New));

    // The default is a model Trigger that inherits the anchor's limits.
    let outcome = f
        .run("T1", "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
        .expect("new");
    assert_eq!(outcome.receipt.json["id"], json!("T4"));
    assert_eq!(outcome.receipt.json["kind"], json!("llm"));
    assert_eq!(outcome.receipt.json["ring"], json!("reactor"));
    assert_eq!(outcome.receipt.json["deferred"], json!(false));
    assert_eq!(outcome.receipt.short, "ok T4");
    let child = f.config("T4");
    assert_eq!(child.target.kind, TargetKind::Llm);
    assert_eq!(child.source.period_ms, Some(50));
    assert_eq!(child.limits.max_fires, Some(30));
    assert_eq!(child.limits.budget.rpm_class, RpmClass::Reserved);
    assert_eq!(child.identity.owner, "T1");
    assert_eq!(child.identity.ring, Ring::Reactor);
    assert_eq!(child.context.anchor, "base");
    assert_eq!(child.identity.id, "T4");
    assert!(f.states["T4"].remaining_fires == Some(30));
    let Effect::Register { config, owner, deferred, .. } = &outcome.effects[0] else {
        panic!("expected a registration");
    };
    assert_eq!(config.target.kind, TargetKind::Llm);
    assert_eq!(owner, "T1");
    assert!(!deferred);

    // A program target yields a program Trigger, not a model one.
    let outcome = f
        .run(
            "T1",
            "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\
             \"target\":{\"kind\":\"program\",\"program\":{\"id\":17,\"function\":\"predict\"}},\
             \"limits\":{\"budget\":{\"rpm_class\":\"shared\"}}}",
        )
        .expect("new program");
    assert_eq!(outcome.receipt.json["id"], json!("T5"));
    assert_eq!(outcome.receipt.json["kind"], json!("program"));
    let child = f.config("T5");
    assert_eq!(child.target.kind, TargetKind::Program);
    let program = child.target.program.as_ref().expect("program reference");
    assert_eq!(program.id, 17);
    assert_eq!(program.function, "predict");
    assert_eq!(child.inference.effort.as_str(), "none");

    // The child only has the base rights on itself.
    let own: Vec<Verb> = f
        .perms
        .list(&Principal::trigger("T5"), "T5")
        .iter()
        .map(|view| view.right.verb)
        .collect();
    assert_eq!(own, BASE_SELF_RIGHTS.to_vec());
}

#[test]
fn new_needs_new_on_the_anchor_and_commit_for_self() {
    let mut f = Fixture::new();
    assert_eq!(
        f.run("T1", "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
            .unwrap_err()
            .code(),
        ErrorCode::Permission
    );
    f.use_right("T1", "T1", Right::whole(Verb::New));

    // `self` waits for this round's commit.
    let error = f
        .run("T1", "new self {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    assert!(error.message().contains("commit"), "{error}");
    f.use_right("T1", "T1", Right::whole(Verb::Commit));
    let outcome = f
        .run("T1", "new self {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
        .expect("new self");
    assert_eq!(outcome.receipt.json["deferred"], json!(true));
    assert_eq!(outcome.receipt.short, "ok T4 deferred");
    assert_eq!(f.config("T4").context.anchor, "self");
    assert!(matches!(outcome.effects[0], Effect::Register { deferred: true, .. }));

    // A Trigger anchor needs `new` on that Trigger.
    let line = "new T2 {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}";
    assert_eq!(f.run("T1", line).unwrap_err().code(), ErrorCode::Permission);
    f.use_right("T1", "T2", Right::whole(Verb::New));
    let outcome = f.run("T1", line).expect("new T2");
    assert_eq!(f.config("T5").context.anchor, "T2");
    assert_eq!(outcome.receipt.json["id"], json!("T5"));

    // The host resolves the anchor.
    let outcome = f
        .run("T1", "new C12 {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
        .expect("new C12");
    assert_eq!(f.config("T6").context.anchor, "C12");
    assert_eq!(outcome.receipt.json["id"], json!("T6"));
    assert_eq!(
        f.run("T1", "new C13 {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );

    // The patch may retarget the anchor only with `new` on the new anchor.
    let line = "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\"context\":{\"anchor\":\"T3\"}}";
    assert_eq!(f.run("T1", line).unwrap_err().code(), ErrorCode::Permission);
    f.use_right("T1", "T3", Right::whole(Verb::New));
    f.run("T1", line).expect("retargeted");
    assert_eq!(f.config("T7").context.anchor, "T3");

    // The caller is the owner, and nobody raises a Ring above its own.
    let line = "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\"identity\":{\"owner\":\"T9\"}}";
    assert_eq!(f.run("T1", line).unwrap_err().code(), ErrorCode::Permission);
    let line = "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\"identity\":{\"ring\":\"system\"}}";
    assert_eq!(f.run("T1", line).unwrap_err().code(), ErrorCode::Permission);
    let line = "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\"identity\":{\"ring\":\"supervisor\"}}";
    f.run("T1", line).expect("same Ring");
    assert_eq!(f.config("T8").identity.ring, Ring::Supervisor);

    // A Ring 2 Trigger cannot create a Ring 1 instance either.
    f.use_right("T2", "T2", Right::whole(Verb::New));
    let error = f
        .run_with(
            Exposure::complete(Ring::System),
            "T2",
            "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\"identity\":{\"ring\":\"supervisor\"}}",
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);

    // Admission and free slots.
    f.host.admit = false;
    let error = f
        .run("T1", "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Budget);
    assert!(!f.configs.contains_key("T10"));
    f.host.admit = true;
    f.host.slots = 0;
    let error = f
        .run("T1", "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Budget);

    // An unbounded instance is refused by validation.
    let error = f
        .run("T1", "new base {\"source\":{\"kind\":\"periodic\",\"period_ms\":50},\"limits\":{\"max_fires\":null}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
}

#[test]
fn renew_only_renews_the_issuing_trigger_and_adds_nothing() {
    let mut f = Fixture::new();
    assert_eq!(f.run("T1", "+").unwrap_err().code(), ErrorCode::Permission);
    f.use_right("T1", "T1", Right::whole(Verb::Renew));
    f.states.get_mut("T1").expect("state").fires = 4;
    f.states.get_mut("T1").expect("state").remaining_fires = Some(26);

    for line in ["+", "T1+", "renew T1"] {
        let outcome = f.run("T1", line).expect(line);
        assert_eq!(outcome.effects, vec![Effect::Renew { target: "T1".into() }], "{line}");
        assert_eq!(outcome.receipt.short, "ok");
        assert!(outcome.events.is_empty());
    }
    // No round and no lifetime were added.
    assert_eq!(f.states["T1"].fires, 4);
    assert_eq!(f.states["T1"].remaining_fires, Some(26));
    assert_eq!(f.version("T1"), 1);

    // Another Trigger, known or not, is refused the same way.
    assert_eq!(f.run("T1", "renew T2").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(f.run("T1", "T2+").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(f.run("T1", "T9+").unwrap_err().code(), ErrorCode::Permission);
    // A caller the host does not know never gets to act.
    assert_eq!(f.run("T9", "+").unwrap_err().code(), ErrorCode::NotFound);
    // Ring 2 may renew itself and nothing else.
    f.use_right("T2", "T2", Right::whole(Verb::Renew));
    assert!(f.run("T2", "+").is_ok());
    assert_eq!(f.run("T2", "list").unwrap_err().code(), ErrorCode::Ring);
    assert_eq!(f.run("T2", "renew T2").unwrap_err().code(), ErrorCode::Ring);
}

#[test]
fn extend_changes_limits_only_and_runs_admission_again() {
    let mut f = Fixture::new();
    assert_eq!(
        f.run("T1", "extend T2 {\"limits\":{\"max_fires\":50}}")
            .unwrap_err()
            .code(),
        ErrorCode::Permission
    );
    f.use_right("T1", "T2", Right::write(path("limits")));

    // Only limits.
    let error = f
        .run("T1", "extend T2 {\"source\":{\"period_ms\":5}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
    let error = f
        .run("T1", "extend T2 {\"limits\":{\"max_fires\":50},\"inference\":{\"effort\":\"low\"}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
    assert_eq!(f.version("T2"), 1);

    // Admission refuses: nothing changes.
    f.host.admit = false;
    let error = f
        .run("T1", "extend T2 {\"limits\":{\"max_fires\":50}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Budget);
    assert_eq!(f.version("T2"), 1);
    assert_eq!(f.config("T2").limits.max_fires, Some(30));

    f.host.admit = true;
    let outcome = f
        .run("T1", "extend T2 {\"limits\":{\"max_fires\":50}}")
        .expect("extend");
    assert_eq!(f.config("T2").limits.max_fires, Some(50));
    assert_eq!(outcome.effects, vec![Effect::ReAdmit { target: "T2".into() }]);
    assert_eq!(outcome.receipt.short, "ok T2 v2");

    // `set` runs admission again only for budget-relevant leaves that change.
    f.host.admit = false;
    let error = f
        .run("T1", "set T2 {\"limits\":{\"max_fires\":60}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Budget);
    // Expiry is not budget-relevant.
    f.run("T1", "set T2 {\"limits\":{\"expires_at_us\":9000000}}")
        .expect("expiry needs no admission");
    assert_eq!(f.config("T2").limits.expires_at_us, Some(9_000_000));
    assert_eq!(f.version("T2"), 3);
    // A budget-relevant leaf that does not change is refused before admission.
    let error = f
        .run("T1", "set T2 {\"limits\":{\"max_fires\":50}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Invalid);
    assert_eq!(f.version("T2"), 3);

    // A grant on one leaf of limits does not reach its siblings.
    f.use_right("T3", "T2", Right::write(path("limits.max_fires")));
    assert_eq!(
        f.run("T3", "set T2 {\"limits\":{\"expires_at_us\":1}}")
            .unwrap_err()
            .code(),
        ErrorCode::Permission
    );
    assert_eq!(
        f.run("T3", "extend T2 {\"limits\":{\"max_fires\":70}}")
            .unwrap_err()
            .code(),
        ErrorCode::Budget
    );
}

#[test]
fn pause_and_resume_flip_the_lifecycle_flag() {
    let mut f = Fixture::new();
    assert_eq!(f.run("T1", "pause T2").unwrap_err().code(), ErrorCode::Permission);
    f.use_right("T1", "T2", Right::whole(Verb::Pause));

    let outcome = f.run("T1", "pause T2").expect("pause");
    assert!(!f.config("T2").lifecycle.enabled);
    assert_eq!(outcome.effects, vec![Effect::Pause { target: "T2".into() }]);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Paused);
    assert_eq!(f.states["T2"].status, Status::Paused);
    assert_eq!(f.version("T2"), 2);

    // Pausing again changes nothing.
    let outcome = f.run("T1", "pause T2").expect("idempotent");
    assert!(outcome.effects.is_empty() && outcome.events.is_empty());
    assert_eq!(outcome.receipt.json["changed"], json!(false));
    assert_eq!(f.version("T2"), 2);

    // The other direction has its own verb.
    assert_eq!(f.run("T1", "resume T2").unwrap_err().code(), ErrorCode::Permission);
    f.use_right("T1", "T2", Right::whole(Verb::Resume));
    let outcome = f.run("T1", "resume T2").expect("resume");
    assert!(f.config("T2").lifecycle.enabled);
    assert_eq!(outcome.effects, vec![Effect::Resume { target: "T2".into() }]);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Resumed);
    assert_eq!(f.states["T2"].status, Status::Running);

    // `set` on the same leaf needs the write right and has the same effect.
    assert_eq!(
        f.run("T1", "set T2 {\"lifecycle\":{\"enabled\":false}}")
            .unwrap_err()
            .code(),
        ErrorCode::Permission
    );
    f.use_right("T1", "T2", Right::write(path("lifecycle.enabled")));
    let outcome = f
        .run("T1", "set T2 {\"lifecycle\":{\"enabled\":false}}")
        .expect("set");
    assert_eq!(outcome.effects, vec![Effect::Pause { target: "T2".into() }]);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Edited);
}

#[test]
fn grant_and_revoke_pass_on_what_the_operator_manages() {
    let mut f = Fixture::new();
    let source = Right::write(path("source"));
    f.root("T1", "T2", source.clone(), Level::Manage);

    // A model cannot authorize itself.
    let error = f.run("T1", "grant T1 T2 read").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);

    let outcome = f
        .run("T1", "grant T3 T2 write:source.period_ms")
        .expect("grant");
    assert_eq!(outcome.receipt.json["level"], json!("use"));
    assert_eq!(outcome.receipt.json["right"], json!("write:source.period_ms"));
    assert_eq!(outcome.receipt.short, "ok");
    assert_eq!(outcome.grants.len(), 1);
    // The recipient may now write exactly that leaf.
    f.run("T3", "set T2 {\"source\":{\"period_ms\":300}}").expect("granted");
    assert_eq!(
        f.run("T3", "set T2 {\"source\":{\"jitter_ms\":3}}")
            .unwrap_err()
            .code(),
        ErrorCode::Permission
    );

    // Manage does not grant manage.
    assert_eq!(
        f.run("T1", "grant T3 T2 write:source @").unwrap_err().code(),
        ErrorCode::Permission
    );
    // The same grant twice is a conflict the store reports to a caller that
    // may manage the right. Unknown Triggers look like ones the caller may
    // not manage: it holds no management right on them.
    assert_eq!(
        f.run("T1", "grant T3 T2 write:source.period_ms").unwrap_err().code(),
        ErrorCode::Invalid
    );
    assert_eq!(f.run("T1", "grant T9 T2 read").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(f.run("T1", "grant T3 T9 read").unwrap_err().code(), ErrorCode::Permission);

    // A grant the operator did not issue cannot be taken back, and a right
    // it does not manage looks the same.
    f.use_right("T3", "T2", Right::whole(Verb::Read));
    let error = f.run("T1", "revoke T3 T2 read").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    assert_eq!(
        f.run("T1", "revoke T3 T2 pause").unwrap_err().code(),
        ErrorCode::Permission
    );
    // A caller that does manage the right is told the difference between a
    // grant that is not there and one somebody else issued.
    assert_eq!(
        f.run("T1", "revoke T3 T2 write:source.jitter_ms")
            .unwrap_err()
            .code(),
        ErrorCode::NotFound
    );
    let error = f
        .run("T1", "revoke T3 T2 write:source")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFound);
    f.use_right("T3", "T2", Right::write(path("source.kind")));
    let error = f
        .run("T1", "revoke T3 T2 write:source.kind")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    assert_eq!(error.message(), "the grant was issued by somebody else");
    // Nobody but the host issues manage_manage, so nobody takes it back.
    assert_eq!(
        f.run("T1", "revoke T3 T2 write:source @@").unwrap_err().code(),
        ErrorCode::Permission
    );

    // Revoking what it issued cascades to what was issued under it.
    f.root("T1", "T2", source.clone(), Level::ManageManage);
    f.run("T1", "grant T3 T2 write:source @").expect("grant manage");
    f.run("T3", "grant T2 T2 write:source.jitter_ms")
        .expect("T3 passes on what it manages");
    let outcome = f
        .run("T1", "revoke T3 T2 write:source @")
        .expect("revoke manage");
    let revoked: Vec<u64> = outcome.receipt.json["revoked"]
        .as_array()
        .expect("revoked ids")
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    assert_eq!(revoked.len(), 2, "the manage grant and the use grant under it");
    assert_eq!(
        f.run_with(
            Exposure::complete(Ring::System),
            "T2",
            "set T2 {\"source\":{\"jitter_ms\":3}}",
        )
        .unwrap_err()
        .code(),
        ErrorCode::Permission
    );

    // Ring direction: a Ring 2 Trigger may not grant on a Ring 1 Trigger.
    f.root("T2", "T1", Right::whole(Verb::Read), Level::Manage);
    let error = f
        .run_with(Exposure::complete(Ring::System), "T2", "grant T3 T1 read")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Ring);
    assert!(error.message().contains("Ring"), "{error}");

    // The host ceiling holds.
    f.perms.set_ceiling(Principal::trigger("T3"), "T2", source.clone(), Some(Level::Use));
    assert_eq!(
        f.run("T1", "grant T3 T2 write:source @").unwrap_err().code(),
        ErrorCode::Permission
    );
}

#[test]
fn list_and_perms_are_bounded_and_carry_provenance() {
    let mut f = Fixture::new();
    for n in 4..=20 {
        f.add(&format!("T{n}"), Ring::Reactor, periodic_llm());
    }
    // T1 holds more rights on T2 than one row shows, and rights on more
    // Triggers than one receipt lists.
    let many = [
        "read",
        "write:source",
        "write:limits",
        "write:input.blocks[*].text",
        "write:inference.effort",
        "write:capture",
        "write:target",
        "write:context",
        "write:validity",
        "pause",
        "resume",
        "stop",
    ];
    // One grant issued by T3 itself, under a management grant of the host.
    f.root("T3", "T2", Right::whole(Verb::New), Level::ManageManage);
    f.run("T3", "grant T1 T2 new @").expect("grant");
    for right in many {
        f.use_right("T1", "T2", Right::parse(right).unwrap());
    }
    for n in 4..=20 {
        f.use_right("T1", &format!("T{n}"), Right::whole(Verb::Read));
    }

    let outcome = f.run("T1", "list").expect("list");
    let rows = outcome.receipt.json["triggers"].as_array().expect("rows");
    assert_eq!(rows.len(), MAX_LIST_ROWS);
    let more = outcome.receipt.json["more"].as_u64().expect("more");
    // Itself, T2 and seventeen others.
    assert_eq!(more as usize, 19 - MAX_LIST_ROWS);
    assert_eq!(rows[0]["id"], json!("T1"));
    assert_eq!(rows[0]["ring"], json!("supervisor"));
    assert_eq!(rows[0]["status"], json!("running"));
    assert_eq!(rows[0]["rights"], json!([]));
    assert_eq!(rows[1]["id"], json!("T2"));
    // Every right in a row says where it comes from.
    let rights = rows[1]["rights"].as_array().expect("rights");
    assert_eq!(rights.len(), MAX_RIGHTS_PER_ROW);
    assert_eq!(rights[0], json!({"right": "@new", "by": "T3", "root": false}));
    assert_eq!(rights[1], json!({"right": "read", "by": "host", "root": true}));
    assert!(rights.iter().all(|right| right.as_object().expect("object").len() == 3));
    assert_eq!(
        rows[1]["more"].as_u64(),
        Some((many.len() + 1 - MAX_RIGHTS_PER_ROW) as u64)
    );
    assert!(outcome.receipt.short.chars().count() <= MAX_SHORT_LEN);

    let outcome = f.run("T1", "perms").expect("perms");
    let rows = outcome.receipt.json["grants"].as_array().expect("rows");
    assert_eq!(rows.len(), MAX_PERMS_ROWS);
    assert_eq!(
        outcome.receipt.json["more"].as_u64(),
        Some((many.len() + 1 + 17 - MAX_PERMS_ROWS) as u64)
    );
    let issued = rows
        .iter()
        .find(|row| row["right"] == json!("new"))
        .expect("the grant issued by T3");
    assert_eq!(issued["target"], json!("T2"));
    assert_eq!(issued["level"], json!("manage"));
    assert_eq!(issued["by"], json!("T3"));
    assert_eq!(issued["root"], json!(false));
    assert_eq!(issued["chain"].as_array().expect("chain").len(), 1);
    assert_eq!(issued["at_us"], json!(1_000));
    let own = rows.iter().find(|row| row["right"] == json!("read")).expect("a host root");
    assert_eq!(own["by"], json!("host"));
    assert_eq!(own["root"], json!(true));
    assert_eq!(own["chain"], json!([]));
    assert!(outcome.receipt.short.chars().count() <= MAX_SHORT_LEN);

    // `perms Tn` narrows to one target and needs no row cap. A Trigger it
    // holds nothing on and a Trigger that does not exist look the same.
    let outcome = f.run("T1", "perms T3").expect("perms");
    assert_eq!(outcome.receipt.json["grants"], json!([]));
    assert!(outcome.receipt.json.get("more").is_none());
    let outcome = f.run("T1", "perms T21").expect("perms");
    assert_eq!(outcome.receipt.json, json!({"grants": []}));

    // A Trigger with no grants sees only itself.
    let outcome = f
        .run_with(Exposure::complete(Ring::System), "T20", "list")
        .expect("list");
    let rows = outcome.receipt.json["triggers"].as_array().expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!("T20"));
    assert_eq!(rows[0]["rights"], json!([]));
}

#[test]
fn sleep_requires_new_commit_and_stop_and_reduces_to_a_deferred_one_shot() {
    for missing in [Verb::New, Verb::Commit, Verb::Stop] {
        let mut f = Fixture::new();
        for verb in [Verb::New, Verb::Commit, Verb::Stop] {
            if verb != missing { f.use_right("T1", "T1", Right::whole(verb)); }
        }
        let before_version = f.version("T1");
        let before_state = f.states["T1"].clone();
        let before_configs = f.configs.len();
        let before_grants = f.perms.list(&Principal::trigger("T1"), "T1").len();
        let error = f.run("T1", "sleep 100").unwrap_err();
        assert_eq!(error.code(), ErrorCode::Permission, "missing {missing:?}: {error}");
        assert_eq!(f.configs.len(), before_configs, "missing {missing:?} created no child");
        assert_eq!(f.version("T1"), before_version);
        assert_eq!(f.states["T1"], before_state, "missing {missing:?} did not stop the source");
        assert_eq!(f.perms.list(&Principal::trigger("T1"), "T1").len(), before_grants);
    }
    let mut f = Fixture::new();
    for verb in [Verb::New, Verb::Commit, Verb::Stop] {
        f.use_right("T1", "T1", Right::whole(verb));
    }
    let outcome = f.run("T1", "sleep 100").expect("sleep with NEW+COMMIT+STOP");
    assert_eq!(outcome.receipt.json["ok"], json!(true));
    assert_eq!(outcome.receipt.json["id"], json!("T4"));
    assert_eq!(outcome.receipt.json["deferred"], json!(true));
    assert_eq!(outcome.receipt.json["at_ms"], json!(101), "floor(now_us/1000)+delay");
    assert_eq!(outcome.receipt.short, "ok T4 deferred at 101");
    assert_eq!(outcome.effects.len(), 2, "register the child, then stop source fire");
    match &outcome.effects[0] {
        Effect::Register { id, deferred, .. } => {
            assert_eq!(id, "T4");
            assert!(*deferred, "the child waits for this round to commit");
        }
        other => panic!("first effect must be Register, got {other:?}"),
    }
    match &outcome.effects[1] {
        Effect::Revoke { target, bits } => {
            assert_eq!(target, "T1");
            assert_eq!(bits, &Bits::Verbs(vec![Verb::Fire]));
        }
        other => panic!("second effect must be Revoke fire, got {other:?}"),
    }
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Created);
    assert_eq!(outcome.events[1].kind, ConfigEventKind::Revoked);
    let child = f.config("T4");
    assert_eq!(child.source.kind, SourceKind::Once);
    assert_eq!(child.source.at_ms, Some(101));
    assert_eq!(child.limits.max_fires, Some(1));
    assert_eq!(child.context.anchor, "self");
    assert_eq!(f.states["T4"].status, Status::Running);
    assert_eq!(f.states["T1"].status, Status::Revoked, "source stops fire but keeps its slot/record");
    // A patch cannot make the one-shot multi-fire or loosen the source expiry.
    let mut f2 = Fixture::new();
    for verb in [Verb::New, Verb::Commit, Verb::Stop] {
        f2.use_right("T1", "T1", Right::whole(verb));
    }
    let outcome = f2.run("T1", "sleep 100 {\"limits\":{\"max_fires\":5}}").expect("forced one-shot");
    assert_eq!(outcome.receipt.json["id"], json!("T4"));
    assert_eq!(f2.config("T4").limits.max_fires, Some(1), "sleep always forces max_fires=1");
}

#[test]
fn the_ring_policy_is_checked_again_when_the_command_is_applied() {
    let mut f = Fixture::new();
    let command = parse("list", Exposure::complete(Ring::System)).expect("parses");
    let error = apply(
        &mut f.world(),
        "T2",
        Exposure::for_ring(Ring::Reactor),
        &command,
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Ring);
    assert!(apply(&mut f.world(), "T1", Exposure::for_ring(Ring::Supervisor), &command).is_ok());

    // A command the default Ring 1 exposure does not carry is refused even
    // though it was parsed under the complete grammar.
    let command = parse("delete T2", Exposure::complete(Ring::System)).expect("parses");
    let error = apply(
        &mut f.world(),
        "T1",
        Exposure::for_ring(Ring::Supervisor),
        &command,
    )
    .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Ring);
    assert!(f.configs.contains_key("T2"));

    // An unknown operator never gets to act.
    let error = apply(&mut f.world(), "T9", Exposure::complete(Ring::System), &command).unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotFound);
    assert!(matches!(command, TgCommand::Delete { .. }));
}

#[test]
fn named_leaves_cover_every_leaf_the_delta_touches() {
    let mut base = periodic_llm();
    base.input.tools.tail = vec!["a".to_string(), "b".to_string()];
    let mut guard = GuardSpec::default();
    guard
        .params
        .insert("foreground_window".to_string(), json!("unchanged"));
    base.validity.guards.push(guard);
    base.capture.feeds.push(FeedSpec {
        window: FeedWindow { latest: Some(LatestWindow::default()), ..FeedWindow::default() },
        ..FeedSpec::default()
    });

    let patches = [
        json!({"source": {"period_ms": 200}}),
        json!({"inference": {"effort": "low", "model": null}}),
        json!({"input": {"blocks": [{"text": "hello"}]}}),
        json!({"input": {"blocks": [{"text": "edited"}, {"kind": "timing"}]}}),
        json!({"input": {"blocks": {"$remove": [0]}}}),
        json!({"input": {"tools": {"tail": ["c"]}}}),
        json!({"input": {"tools": {"tail": {"$remove": [1]}}}}),
        json!({"source": {"condition": null}}),
        json!({"validity": {"guards": [{"entry": "click"}]}}),
        json!({"validity": {"guards": {"$remove": [0]}}}),
        json!({"capture": {"feeds": [{"id": 1, "formats": ["flow", "grid"]}]}}),
        json!({"capture": {"feeds": {"$remove": [0]}}}),
        json!({"lifecycle": {"enabled": false}}),
        json!({"limits": {"max_fires": 5, "expires_at_us": 9_000_000}}),
        json!({"source": {"period_ms": 200}, "input": {"blocks": [{"text": "x"}]}}),
    ];
    for patch in patches {
        let named = named_leaves(&base, &patch).expect("patch is well formed");
        // A patch that names only leaves that already hold the value is
        // refused by the delta layer as `NoChange`; it still names them.
        let (result, changes) = match apply_delta(&base, &patch) {
            Ok((result, changes)) => (result.to_value(), changes),
            Err(Reject::NoChange) => {
                // Clearing an absent object or repeating a value names
                // leaves without changing any of them.
                assert!(!named.is_empty(), "{patch}");
                continue;
            }
            Err(other) => panic!("{patch}: {other}"),
        };
        // The fallback: every leaf the delta touches is named, whether it
        // existed before or is written with a default.
        for change in &changes {
            assert!(
                named.contains(&change.path),
                "{patch}: touched `{}` without naming it",
                change.path
            );
        }
        // Every named leaf that exists in the result is reported as a change.
        for leaf in &named {
            if leaf.get(&result).is_some() {
                assert!(
                    changes.iter().any(|change| &change.path == leaf),
                    "{patch}: named `{leaf}` but nothing was reported"
                );
            }
        }
    }

    // Malformed patches are refused before anything is looked at.
    for patch in [
        json!({"nowhere": 1}),
        json!({"Source": 1}),
        json!({"source": 5}),
        json!({"source": {"kind": null}}),
        json!({"input": {"blocks": [null]}}),
        json!({"input": {"blocks": 5}}),
        json!({"input": {"blocks": {"$remove": [0], "kind": "text"}}}),
        json!({"input": {"tools": {"tail": {"$remove": [0, 0]}}}}),
    ] {
        assert!(named_leaves(&base, &patch).is_err(), "{patch}");
    }

    // Naming a leaf inside an absent optional object materializes the object
    // with its defaults: the siblings are written too, so they are named.
    let mut conditional = base.clone();
    conditional.source.kind = SourceKind::Condition;
    conditional.source.period_ms = None;
    conditional.source.condition = None;
    conditional.limits.budget.rpm_class = RpmClass::Shared;
    let patch = json!({"source": {"condition": {"ref": "S1"}}});
    let named = named_leaves(&conditional, &patch).unwrap();
    assert_eq!(
        named,
        vec![
            path("source.condition.ref"),
            path("source.condition.edge"),
            path("source.condition.cooldown_ms"),
        ]
    );
    let (_, changes) = apply_delta(&conditional, &patch).expect("applies");
    let mut touched: Vec<String> = changes.iter().map(|change| change.path.to_string()).collect();
    touched.sort();
    assert_eq!(
        touched,
        ["source.condition.cooldown_ms", "source.condition.edge", "source.condition.ref"]
    );
    assert!(changes.iter().all(|change| change.before.is_none()));
    assert!(changes.iter().all(|change| named.contains(&change.path)));

    // An appended element is written whole, so all of its leaves are named,
    // and an empty element is no exception.
    let patch = json!({"input": {"blocks": [{}, {"text": "second"}]}});
    let named = named_leaves(&base, &patch).unwrap();
    for leaf in [
        "input.blocks[1].kind",
        "input.blocks[1].text",
        "input.blocks[1].source",
        "input.blocks[1].params",
        "input.blocks[1].preroll_ms",
        "input.blocks[1].sample_at",
        "input.blocks[1].max_age_ms",
        "input.blocks[1].enabled",
    ] {
        assert!(named.contains(&path(leaf)), "{leaf}");
    }
    assert!(!named.contains(&path("input.blocks[0].text")), "an existing element is not rewritten");
}

#[test]
fn errors_reach_the_model_as_a_code_and_a_short_message() {
    let mut f = Fixture::new();
    let error = f.run("T3", "get T2").unwrap_err();
    assert_eq!(error.json(), json!({"error": "permission", "message": "T3 cannot read T2"}));
    assert_eq!(error.short(), "err permission");
    // An unknown Trigger reads the same to a caller without the right.
    let error = f.run("T3", "get T9").unwrap_err();
    assert_eq!(error.json(), json!({"error": "permission", "message": "T3 cannot read T9"}));
    let error = f.run("T1", "frobnicate").unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnknownCommand);
}

/// Everything a refused command must leave untouched.
#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    configs: BTreeMap<String, (u64, TriggerConfig)>,
    states: BTreeMap<String, StateParts>,
    grants: Vec<GrantView>,
    rings: BTreeMap<String, Ring>,
}

fn snapshot(f: &Fixture) -> Snapshot {
    Snapshot {
        configs: f
            .configs
            .iter()
            .map(|(id, store)| (id.clone(), (store.version().get(), (**store.config()).clone())))
            .collect(),
        states: f.states.clone(),
        grants: ["T1", "T2", "T3"]
            .iter()
            .flat_map(|id| f.perms.list_all(&Principal::trigger(*id)))
            .collect(),
        rings: f.host.rings.clone(),
    }
}

#[test]
fn reincarnate_starts_a_new_generation_and_retires_the_old_one() {
    let mut f = Fixture::new();
    let reincarnate = Right::whole(Verb::Reincarnate);

    // Without the right nothing happens.
    let before = snapshot(&f);
    let error = f
        .run("T1", "reincarnate T2 {\"identity\":{\"scope\":\"private\"}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    assert_eq!(snapshot(&f), before);

    f.use_right("T1", "T2", reincarnate.clone());
    f.use_right("T1", "T2", Right::write(path("source.period_ms")));
    f.use_right("T1", "T2", Right::whole(Verb::Hid));
    f.root("T1", "T2", Right::whole(Verb::Read), Level::Manage);
    // Grants that mention the old instance and must die with it.
    f.use_right("T3", "T2", Right::write(path("source")));
    f.use_right("T2", "T3", Right::whole(Verb::Stop));
    f.states.get_mut("T2").expect("state").fires = 9;

    let outcome = f
        .run(
            "T1",
            "reincarnate T2 {\"identity\":{\"scope\":\"private\"},\"source\":{\"period_ms\":250}}",
        )
        .expect("reincarnate");
    assert_eq!(outcome.receipt.json["id"], json!("T2.2"));
    assert_eq!(outcome.receipt.json["old"], json!("T2"));
    assert_eq!(outcome.receipt.json["ring"], json!("reactor"));
    assert_eq!(outcome.receipt.json["version"], json!(1));
    assert_eq!(outcome.receipt.short, "ok T2.2");

    // Effects: the new generation and the retirement of the old one.
    assert_eq!(outcome.effects.len(), 2);
    let Effect::Reincarnate { old, config, ring } = &outcome.effects[0] else {
        panic!("expected a reincarnation");
    };
    assert_eq!(old, "T2");
    assert_eq!(*ring, Ring::Reactor);
    assert_eq!(config.identity.id, "T2.2");
    assert_eq!(config.identity.scope, Scope::Private);
    assert_eq!(config.identity.owner, "T1");
    assert_eq!(config.source.period_ms, Some(250));
    assert_eq!(outcome.effects[1], Effect::Retire { target: "T2".into() });
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(outcome.events[0].kind, ConfigEventKind::Created);
    assert_eq!(outcome.events[1].kind, ConfigEventKind::Deleted);
    assert_eq!(outcome.events[1].note.as_deref(), Some("reincarnated as T2.2"));

    // The old generation is gone, the new one starts from scratch.
    assert!(!f.configs.contains_key("T2") && !f.states.contains_key("T2"));
    // T1 holds nothing on T2 any more, so it cannot tell it from a Trigger
    // that never existed.
    assert_eq!(f.run("T1", "get T2").unwrap_err().code(), ErrorCode::Permission);
    let new = f.config("T2.2");
    assert_eq!(new.identity.scope, Scope::Private);
    assert_eq!(new.identity.owner, "T1");
    assert_eq!(new.source.period_ms, Some(250));
    assert_eq!(new.limits.max_fires, Some(30));
    assert_eq!(new.input.blocks[0].text, "watch the screen");
    assert_eq!(f.version("T2.2"), 1);
    assert_eq!(f.states["T2.2"].fires, 0);
    assert_eq!(f.states["T2.2"].remaining_fires, Some(30));
    assert_eq!(f.states["T2.2"].generation, 2);

    // Nothing is inherited: every grant that mentioned T2 is dead.
    assert!(rights_of(&f, "T1", "T2").is_empty());
    assert!(rights_of(&f, "T3", "T2").is_empty());
    assert!(rights_of(&f, "T2", "T3").is_empty());
    assert!(!f.perms.has_target("T2"));
    assert!(f.perms.list_all(&Principal::trigger("T2")).is_empty());
    // The new instance has the base rights on itself and nothing else.
    let own: Vec<Verb> = f
        .perms
        .list(&Principal::trigger("T2.2"), "T2.2")
        .iter()
        .map(|view| view.right.verb)
        .collect();
    assert_eq!(own, BASE_SELF_RIGHTS.to_vec());
    assert!(f.perms.list_all(&Principal::trigger("T2.2")).len() == BASE_SELF_RIGHTS.len());
    // Its creator keeps the use rights it had, without manage and without
    // capability verbs; nobody else keeps anything. The grants they mirrored
    // are gone with the old instance, so these are host roots.
    assert_eq!(
        rights_of(&f, "T1", "T2.2"),
        vec!["reincarnate".to_string(), "write:source.period_ms".to_string()]
    );
    assert!(
        f.perms
            .list(&Principal::trigger("T1"), "T2.2")
            .iter()
            .all(|view| view.root)
    );
    assert!(rights_of(&f, "T3", "T2.2").is_empty());
    // The host carries the effect out and the new generation becomes known.
    f.host.rings.insert("T2.2".to_string(), Ring::Reactor);
    f.run("T1", "set T2.2 {\"source\":{\"period_ms\":300}}")
        .expect("the mirror works on the new generation");
    assert_eq!(f.config("T2.2").source.period_ms, Some(300));

    // The next generation of the new instance. The patch may name the
    // caller as the owner, and nobody else.
    f.use_right("T1", "T2.2", Right::whole(Verb::Read));
    let error = f
        .run("T1", "reincarnate T2.2 {\"identity\":{\"owner\":\"T3\"}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    let outcome = f
        .run("T1", "reincarnate T2.2 {\"identity\":{\"scope\":\"shared\",\"owner\":\"T1\"}}")
        .expect("second generation");
    assert_eq!(outcome.receipt.json["id"], json!("T2.3"));
    assert_eq!(f.states["T2.3"].generation, 3);
    assert_eq!(f.config("T2.3").identity.owner, "T1");
    assert_eq!(
        rights_of(&f, "T1", "T2.3"),
        vec![
            "reincarnate".to_string(),
            "write:source.period_ms".to_string(),
            "read".to_string(),
        ]
    );
}

#[test]
fn reincarnate_never_raises_a_ring_and_refusals_change_nothing() {
    let mut f = Fixture::new();
    let reincarnate = Right::whole(Verb::Reincarnate);
    f.use_right("T1", "T1", reincarnate.clone());
    f.use_right("T1", "T2", reincarnate.clone());
    f.use_right("T1", "T2", Right::whole(Verb::Write));
    f.use_right("T2", "T2", reincarnate.clone());
    f.use_right("T2", "T1", reincarnate.clone());
    // The right to reincarnate does not carry the right to edit other leaves.
    f.use_right("T3", "T2", reincarnate.clone());
    let before = snapshot(&f);

    let cases = [
        // No self-raise, whatever the target's Ring is.
        ("T1", "reincarnate T1 {\"identity\":{\"ring\":\"system\"}}", ErrorCode::Permission),
        ("T1", "reincarnate T2 {\"identity\":{\"ring\":\"system\"}}", ErrorCode::Permission),
        ("T2", "reincarnate T2 {\"identity\":{\"ring\":\"supervisor\"}}", ErrorCode::Permission),
        // Ring direction: a Ring 2 Trigger may not touch a Ring 1 Trigger.
        ("T2", "reincarnate T1 {\"identity\":{\"scope\":\"private\"}}", ErrorCode::Ring),
        // The version condition, and deltas the creation rules refuse.
        ("T1", "reincarnate T2 {\"v\":2,\"identity\":{\"scope\":\"private\"}}", ErrorCode::VersionConflict),
        ("T1", "reincarnate T2 {\"identity\":{\"id\":\"T9\"}}", ErrorCode::Immutable),
        ("T1", "reincarnate T2 {\"nowhere\":1}", ErrorCode::UnknownField),
        ("T1", "reincarnate T2 {\"source\":{\"period_ms\":\"abc\"}}", ErrorCode::Invalid),
        ("T1", "reincarnate T2 {\"source\":{\"kind\":\"once\"}}", ErrorCode::Invalid),
        ("T1", "reincarnate T2 {\"identity\":{\"ring\":\"nowhere\"}}", ErrorCode::Invalid),
        // A leaf outside identity still needs its own write grant.
        ("T3", "reincarnate T2 {\"source\":{\"period_ms\":1}}", ErrorCode::Permission),
        ("T3", "reincarnate T2 {\"identity\":{\"scope\":\"private\"},\"source\":{\"period_ms\":1}}", ErrorCode::Permission),
        // The caller owns the generation, as with `new` and `copy`.
        ("T1", "reincarnate T2 {\"identity\":{\"owner\":\"T3\"}}", ErrorCode::Permission),
        ("T1", "reincarnate T2 {\"identity\":{\"owner\":\"\"}}", ErrorCode::Permission),
        ("T1", "reincarnate T2 {\"identity\":{\"owner\":\"host\"}}", ErrorCode::Permission),
    ];
    for (operator, line, code) in cases {
        let exposure = Exposure::complete(Ring::System);
        let error = f.run_with(exposure, operator, line).unwrap_err();
        assert_eq!(error.code(), code, "{line}: {error}");
        assert_eq!(snapshot(&f), before, "{line} changed the world");
    }

    // A Trigger without the right on the target gets nowhere.
    let error = f
        .run("T3", "reincarnate T1 {\"identity\":{\"scope\":\"private\"}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);
    // Ring 2 does not expose the command, and the default Ring 1 exposure
    // does not either.
    let error = f
        .run_with(
            Exposure::for_ring(Ring::Reactor),
            "T2",
            "reincarnate T2 {\"identity\":{\"scope\":\"private\"}}",
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Ring);
    let error = f
        .run_with(
            Exposure::for_ring(Ring::Supervisor),
            "T1",
            "reincarnate T2 {\"identity\":{\"scope\":\"private\"}}",
        )
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Ring);
    assert_eq!(snapshot(&f), before);

    // Admission still has to pass for a budget-relevant change.
    f.host.admit = false;
    let before = snapshot(&f);
    let error = f
        .run("T1", "reincarnate T2 {\"source\":{\"period_ms\":250}}")
        .unwrap_err();
    assert_eq!(error.code(), ErrorCode::Budget);
    assert_eq!(snapshot(&f), before);
    f.host.admit = true;

    // The same Ring is not a raise either.
    f.run("T1", "reincarnate T2 {\"identity\":{\"ring\":\"reactor\"}}")
        .expect("same Ring");
    assert_eq!(f.config("T2.2").identity.ring, Ring::Reactor);
    assert_eq!(f.config("T2.2").identity.owner, "T1");
    assert!(!rights_of(&f, "T1", "T2.2").is_empty());

    // Lowering a Ring is allowed, and so is a new scope. When the caller
    // itself retires, the grants it held die with it.
    let outcome = f
        .run("T1", "reincarnate T1 {\"v\":1,\"identity\":{\"ring\":\"reactor\"}}")
        .expect("lower Ring");
    assert_eq!(outcome.receipt.json["id"], json!("T1.2"));
    assert_eq!(outcome.receipt.json["ring"], json!("reactor"));
    assert_eq!(f.config("T1.2").identity.ring, Ring::Reactor);
    assert_eq!(f.config("T1.2").identity.owner, "T1");
    assert!(rights_of(&f, "T1", "T2.2").is_empty());
    assert!(f.perms.list_all(&Principal::trigger("T1")).is_empty());
}

#[test]
fn reincarnate_always_goes_through_admission() {
    let mut f = Fixture::new();
    f.use_right("T1", "T2", Right::whole(Verb::Reincarnate));
    f.use_right("T1", "T2", Right::whole(Verb::Write));
    let state = f.states.get_mut("T2").expect("state");
    state.fires = 29;
    state.remaining_fires = Some(1);
    let before = snapshot(&f);

    // An identity-only patch changes no budget-relevant leaf. It is still a
    // new instance with its full budget, so the host decides.
    f.host.admit = false;
    for (line, calls) in [
        ("reincarnate T2 {\"identity\":{\"scope\":\"private\"}}", 1),
        ("reincarnate T2 {\"identity\":{\"ring\":\"reactor\"}}", 2),
        ("reincarnate T2 {\"input\":{\"tools\":{\"core\":false}}}", 3),
    ] {
        let error = f.run("T1", line).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Budget, "{line}");
        assert_eq!(f.host.admits_calls, calls, "{line}");
        // No generation, no effect, the old instance as it was.
        assert_eq!(snapshot(&f), before, "{line}");
    }

    f.host.admit = true;
    let outcome = f
        .run("T1", "reincarnate T2 {\"identity\":{\"scope\":\"private\"}}")
        .expect("reincarnate");
    assert_eq!(f.host.admits_calls, 4);
    assert_eq!(outcome.receipt.json["id"], json!("T2.2"));
    assert_eq!(f.states["T2.2"].remaining_fires, Some(30));
    assert_eq!(f.states["T2.2"].fires, 0);
    assert!(!f.configs.contains_key("T2"));
}

#[test]
fn a_caller_without_authority_learns_nothing() {
    let mut f = Fixture::new();
    // T3 holds nothing at all. T1 does hold a grant on T2; T9 does not exist.
    f.use_right("T1", "T2", Right::whole(Verb::Read));
    f.root("T1", "T2", Right::whole(Verb::Stop), Level::Manage);
    let before = snapshot(&f);

    // A grant that exists, a grant that does not, a holder or a target that
    // does not exist: the same error, and the same message for one target.
    let mut on_t2 = Vec::new();
    for line in [
        "revoke T1 T2 read",
        "revoke T1 T2 pause",
        "revoke T9 T2 read",
        "revoke T1 T2 read @",
        "revoke T1 T2 read @@",
        "grant T1 T2 read",
        "grant T2 T2 pause",
        "grant T9 T2 read",
        "grant T1 T2 read @",
        "grant T1 T2 read @@",
    ] {
        let error = f.run("T3", line).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Permission, "{line}");
        on_t2.push(error.message().to_string());
    }
    assert!(
        on_t2.windows(2).all(|pair| pair[0] == pair[1]),
        "{on_t2:?}"
    );
    for line in ["revoke T1 T9 read", "grant T1 T9 read"] {
        let error = f.run("T3", line).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Permission, "{line}");
        assert_eq!(error.message(), "T3 may not manage T9", "{line}");
    }
    // Authorizing itself is refused whatever the target holds.
    let error = f.run("T3", "grant T3 T2 read").unwrap_err();
    assert_eq!(error.code(), ErrorCode::Permission);

    // Every other command: a Trigger it may not touch and a Trigger that
    // does not exist answer alike.
    for (existing, unknown) in [
        ("get T2", "get T9"),
        ("get T2 source", "get T9 source"),
        ("set T2 {\"source\":{\"period_ms\":1}}", "set T9 {\"source\":{\"period_ms\":1}}"),
        ("set T2 {\"source\":{\"period_ms\":\"abc\"}}", "set T9 {\"source\":{\"period_ms\":\"abc\"}}"),
        ("set T2 {\"limits\":{\"max_fires\":1}}", "set T9 {\"limits\":{\"max_fires\":1}}"),
        ("pause T2", "pause T9"),
        ("resume T2", "resume T9"),
        ("stop T2", "stop T9"),
        ("stop T2 all", "stop T9 all"),
        ("delete T2", "delete T9"),
        ("copy T2", "copy T9"),
        ("extend T2 {\"limits\":{\"max_fires\":1}}", "extend T9 {\"limits\":{\"max_fires\":1}}"),
        ("reincarnate T2 {\"identity\":{\"scope\":\"private\"}}", "reincarnate T9 {\"identity\":{\"scope\":\"private\"}}"),
        ("new T2 {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}", "new T9 {\"source\":{\"kind\":\"periodic\",\"period_ms\":50}}"),
        ("renew T2", "renew T9"),
    ] {
        let known = f.run("T3", existing).unwrap_err();
        let absent = f.run("T3", unknown).unwrap_err();
        assert_eq!(known.code(), ErrorCode::Permission, "{existing}");
        assert_eq!(absent.code(), ErrorCode::Permission, "{unknown}");
        assert_eq!(
            absent.message().replace("T9", "T2"),
            known.message(),
            "{existing} / {unknown}"
        );
    }
    // A malformed patch is refused on the registry alone, before any target
    // is looked at.
    for line in ["set T2 {\"nowhere\":1}", "set T9 {\"nowhere\":1}"] {
        assert_eq!(f.run("T3", line).unwrap_err().code(), ErrorCode::UnknownField, "{line}");
    }

    // `perms` shows its own grants: nothing on a Trigger without grants,
    // nothing on a Trigger that does not exist.
    for line in ["perms T2", "perms T9", "perms T21"] {
        let outcome = f.run("T3", line).expect(line);
        assert_eq!(outcome.receipt.json, json!({"grants": []}), "{line}");
    }
    // `list` shows itself and nothing else.
    let outcome = f.run("T3", "list").expect("list");
    let rows = outcome.receipt.json["triggers"].as_array().expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!("T3"));

    assert_eq!(snapshot(&f), before);
}

/// A host whose generation allocator misbehaves.
struct BadGenerationHost {
    rings: BTreeMap<String, Ring>,
    answer: Option<String>,
}

impl Rings for BadGenerationHost {
    fn ring(&self, trigger: &str) -> Option<Ring> {
        self.rings.get(trigger).copied()
    }
}

impl Host for BadGenerationHost {
    fn admits(&mut self, _config: &TriggerConfig) -> bool {
        true
    }

    fn resolve_anchor(&mut self, anchor: &Anchor, _operator: &str) -> Option<String> {
        Some(anchor.to_string())
    }

    fn allocate_id(&mut self) -> Option<String> {
        Some("T9".to_string())
    }

    fn allocate_generation(&mut self, _old: &str) -> Option<String> {
        self.answer.clone()
    }
}

#[test]
fn the_host_allocates_the_next_generation() {
    for (answer, code) in [
        (Some("T9".to_string()), ErrorCode::Invalid),
        (Some("T2.3".to_string()), ErrorCode::Invalid),
        (Some("t2.2".to_string()), ErrorCode::Invalid),
        (None, ErrorCode::Budget),
    ] {
        let (store, _, _) = ConfigStore::create(periodic_llm(), 1_000, Actor::Host).expect("valid");
        let mut configs = BTreeMap::from([("T2".to_string(), store)]);
        let mut states = BTreeMap::from([("T2".to_string(), fresh_state(&periodic_llm(), 1_000))]);
        let mut perms = PermStore::new();
        let mut host = BadGenerationHost {
            rings: BTreeMap::from([
                ("T1".to_string(), Ring::Supervisor),
                ("T2".to_string(), Ring::Reactor),
            ]),
            answer,
        };
        perms
            .grant(
                Principal::Host,
                Principal::trigger("T1"),
                "T2",
                Right::whole(Verb::Reincarnate),
                Level::Use,
                1_000,
                &host,
            )
            .expect("host root");
        let command = parse(
            "reincarnate T2 {\"identity\":{\"scope\":\"private\"}}",
            Exposure::complete(Ring::System),
        )
        .expect("parses");
        let error = apply(
            &mut World {
                perms: &mut perms,
                configs: &mut configs,
                states: &mut states,
                host: &mut host,
                now_us: 2_000,
            },
            "T1",
            Exposure::complete(Ring::System),
            &command,
        )
        .unwrap_err();
        assert_eq!(error.code(), code, "{:?}", host.answer);
        assert_eq!(configs.len(), 1);
        assert!(configs.contains_key("T2"));
        assert!(perms.list(&Principal::trigger("T1"), "T2").len() == 1);
    }
}

#[test]
fn private_scope_checks_the_exact_creator_generation_in_the_reducer() {
    let mut f = Fixture::new();
    let mut config = periodic_llm();
    config.identity.scope = hyperreactor_kernel::contract::config::Scope::Private;
    config.identity.owner = "T1".into();
    f.add("T2", Ring::Reactor, config);
    f.add("T1.2", Ring::Supervisor, periodic_llm());
    for operator in ["T1", "T1.2", "T3"] {
        f.use_right(operator, "T2", Right::whole(Verb::Pause));
    }
    for actor in ["T1.2", "T3"] {
        assert_eq!(f.run(actor, "pause T2").unwrap_err().code(), ErrorCode::Permission);
        assert_eq!(f.version("T2"), 1);
    }
    f.run("T1", "pause T2").expect("the actual owner holds pause");
    assert!(!f.config("T2").lifecycle.enabled);
}

#[test]
fn group_updates_do_not_partially_commit_or_cross_private_scope() {
    use hyperreactor_kernel::contract::config::Scope;
    let mut f = Fixture::new();
    let mut shared = periodic_llm();
    shared.identity.group = Some("pair".into());
    let mut private = shared.clone();
    private.identity.scope = Scope::Private;
    private.identity.owner = "T3".into();
    f.add("T2", Ring::Reactor, shared.clone());
    f.add("T4", Ring::Reactor, private);
    for target in ["T2", "T4"] {
        f.use_right("T1", target, Right::read(path("identity.group")));
        f.use_right("T1", target, Right::whole(Verb::Pause));
    }
    assert_eq!(f.run("T1", "pause group:pair").unwrap_err().code(), ErrorCode::Permission);
    assert_eq!(f.version("T2"), 1);
    f.add("T4", Ring::Reactor, shared);
    let result = f.run("T1", "pause group:pair").unwrap();
    assert_eq!(result.receipt.json["changed"], 2);
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.effects.len(), 2);
    assert_eq!(f.run("T1", "pause group:pair").unwrap().receipt.json["changed"], 0);
}
