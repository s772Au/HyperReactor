//! Permission storage: three levels, cascade revocation, Ring direction,
//! ceilings, provenance and per-field reads.

use std::collections::BTreeMap;

use hyperreactor_kernel::checkpoint::PermCheckpoint;
use hyperreactor_kernel::contract::config::Ring;
use hyperreactor_kernel::contract::field::{ALIASES, FieldPath};
use hyperreactor_kernel::contract::perm::{
    Denied, GrantId, Level, PermStore, Principal, Right, RightError, Rings, Seed, Verb, may_create,
    may_manage, ring_rank,
};

#[path = "test_helpers/path.rs"]
mod test_path;

use test_path::path;

#[derive(Default)]
struct Dir(BTreeMap<String, Ring>);

impl Dir {
    fn with(entries: &[(&str, Ring)]) -> Self {
        Self(entries.iter().map(|(id, ring)| (id.to_string(), *ring)).collect())
    }
}

impl Rings for Dir {
    fn ring(&self, trigger: &str) -> Option<Ring> {
        self.0.get(trigger).copied()
    }
}

fn dir() -> Dir {
    Dir::with(&[
        ("T0", Ring::System),
        ("T1", Ring::Supervisor),
        ("T2", Ring::Supervisor),
        ("T3", Ring::Reactor),
        ("T4", Ring::Reactor),
        ("T5", Ring::Reactor),
    ])
}

fn t(id: &str) -> Principal {
    Principal::trigger(id)
}

fn host() -> Principal {
    Principal::Host
}

/// A field write, the lifecycle verbs a model manages with, and one
/// capability bit.
fn representative_rights() -> Vec<Right> {
    vec![
        Right::write(path("source.period_ms")),
        Right::whole(Verb::Pause),
        Right::whole(Verb::Stop),
        Right::whole(Verb::New),
        Right::whole(Verb::Copy),
        Right::whole(Verb::Reincarnate),
        Right::whole(Verb::Hid),
    ]
}

#[test]
fn use_exercises_manage_passes_on_and_manage_manage_passes_on_manage() {
    for right in representative_rights() {
        let dir = dir();
        let mut store = PermStore::new();

        // Use: the holder may exercise the right and nothing else.
        let root_use = store
            .grant(host(), t("T1"), "T3", right.clone(), Level::Use, 10, &dir)
            .expect("host root");
        assert_eq!(store.check(&t("T1"), "T3", &right), Some(root_use));
        assert_eq!(
            store.grant(t("T1"), t("T2"), "T3", right.clone(), Level::Use, 11, &dir),
            Err(Denied::AboveIssuer),
            "{right}: use cannot be passed on"
        );

        // Manage: grants and revokes the use grants it issued, without use.
        let manage = store
            .grant(host(), t("T2"), "T3", right.clone(), Level::Manage, 12, &dir)
            .expect("host root");
        assert_eq!(store.check(&t("T2"), "T3", &right), None, "{right}: manage is not use");
        assert_eq!(
            store.grant(t("T2"), t("T1"), "T3", right.clone(), Level::Use, 13, &dir),
            Err(Denied::Duplicate),
            "{right}: T1 already holds it"
        );
        let passed = store
            .grant(t("T2"), t("T4"), "T3", right.clone(), Level::Use, 13, &dir)
            .expect("manage grants use");
        assert_eq!(store.check(&t("T4"), "T3", &right), Some(passed));
        assert_eq!(store.view(passed).expect("view").upstream, vec![manage]);
        assert_eq!(
            store.grant(t("T2"), t("T4"), "T3", right.clone(), Level::Manage, 14, &dir),
            Err(Denied::AboveIssuer),
            "{right}: manage cannot grant manage"
        );
        assert_eq!(
            store.revoke(&t("T2"), passed),
            Ok(vec![passed]),
            "{right}: manage revokes its own use grant"
        );
        assert_eq!(store.check(&t("T4"), "T3", &right), None);

        // ManageManage: grants manage, which then grants use.
        let manage_manage = store
            .grant(host(), t("T1"), "T3", right.clone(), Level::ManageManage, 15, &dir)
            .expect("host root");
        let t5_manage = store
            .grant(t("T1"), t("T5"), "T3", right.clone(), Level::Manage, 16, &dir)
            .expect("manage_manage grants manage");
        assert_eq!(store.view(t5_manage).expect("view").upstream, vec![manage_manage]);
        let t4_use = store
            .grant(t("T5"), t("T4"), "T3", right.clone(), Level::Use, 17, &dir)
            .expect("manage grants use");
        assert_eq!(store.view(t4_use).expect("view").upstream, vec![t5_manage, manage_manage]);
        assert_eq!(
            store.grant(t("T1"), t("T4"), "T3", right.clone(), Level::ManageManage, 18, &dir),
            Err(Denied::AboveIssuer),
            "{right}: only the host issues manage_manage"
        );
        assert_eq!(
            store.grant(t("T1"), t("T4"), "T3", right.clone(), Level::Use, 18, &dir),
            Err(Denied::NoManagement { needed: Level::Manage }),
            "{right}: manage_manage is not manage"
        );
        assert_eq!(store.check(&t("T1"), "T3", &right), Some(root_use));
    }
}

#[test]
fn a_model_neither_authorizes_itself_nor_revokes_a_host_root() {
    let dir = dir();
    let mut store = PermStore::new();
    let root = store
        .grant(host(), t("T2"), "T3", Right::whole(Verb::Stop), Level::ManageManage, 1, &dir)
        .expect("host root");
    let own = store
        .grant(host(), t("T2"), "T3", Right::whole(Verb::Stop), Level::Manage, 2, &dir)
        .expect("host root");

    assert_eq!(
        store.grant(t("T2"), t("T2"), "T3", Right::whole(Verb::Stop), Level::Use, 3, &dir),
        Err(Denied::SelfGrant)
    );
    // Even with manage_manage on the right, a model cannot hand itself use.
    assert_eq!(store.check(&t("T2"), "T3", &Right::whole(Verb::Stop)), None);

    assert_eq!(store.revoke(&t("T2"), root), Err(Denied::NotIssuer));
    assert_eq!(store.revoke(&t("T1"), own), Err(Denied::NotIssuer));
    assert!(store.is_live(root) && store.is_live(own));

    // The host may take a root back.
    assert_eq!(store.revoke(&host(), root), Ok(vec![root]));
    assert!(!store.is_live(root));
    assert!(store.is_live(own));
}

#[test]
fn revoking_an_upstream_invalidates_everything_issued_under_it() {
    let dir = dir();
    let mut store = PermStore::new();
    let right = Right::write(path("source"));

    let mm = store.grant(host(), t("T1"), "T3", right.clone(), Level::ManageManage, 1, &dir).unwrap();
    let manage = store.grant(t("T1"), t("T2"), "T3", right.clone(), Level::Manage, 2, &dir).unwrap();
    let use_a = store.grant(t("T2"), t("T4"), "T3", right.clone(), Level::Use, 3, &dir).unwrap();
    let use_b = store
        .grant(t("T2"), t("T5"), "T3", Right::write(path("source.period_ms")), Level::Use, 4, &dir)
        .unwrap();
    let use_c = store.grant(t("T2"), t("T5"), "T3", right.clone(), Level::Use, 5, &dir).unwrap();
    assert_eq!(store.check(&t("T4"), "T3", &right), Some(use_a));

    // One call takes the whole transitive closure, in issue order.
    assert_eq!(store.revoke(&host(), mm), Ok(vec![mm, manage, use_a, use_b, use_c]));
    for id in [mm, manage, use_a, use_b, use_c] {
        assert!(!store.is_live(id), "{id} must be dead");
    }
    assert_eq!(store.check(&t("T4"), "T3", &right), None);
    assert_eq!(store.check(&t("T5"), "T3", &right), None);
    assert_eq!(store.revoke(&host(), mm), Err(Denied::AlreadyRevoked(mm)));
    assert_eq!(store.revoke(&t("T2"), use_a), Err(Denied::AlreadyRevoked(use_a)));

    // Re-granting issues new ids; nothing that depended on the old chain
    // comes back to life.
    let mm2 = store.grant(host(), t("T1"), "T3", right.clone(), Level::ManageManage, 6, &dir).unwrap();
    let manage2 = store.grant(t("T1"), t("T2"), "T3", right.clone(), Level::Manage, 7, &dir).unwrap();
    let use2 = store.grant(t("T2"), t("T4"), "T3", right.clone(), Level::Use, 8, &dir).unwrap();
    assert!(mm2 > mm && manage2 > manage && use2 > use_a);
    for id in [mm, manage, use_a, use_b, use_c] {
        assert!(!store.is_live(id));
    }
    assert_eq!(store.check(&t("T4"), "T3", &right), Some(use2));

    // The new chain has its own upstream: taking the new root kills the new
    // grants and leaves the dead records alone.
    assert_eq!(store.revoke(&host(), mm2), Ok(vec![mm2, manage2, use2]));
    assert!(!store.is_live(use2));
}

#[test]
fn revoke_all_for_covers_holder_and_target_and_their_dependants() {
    let dir = dir();
    let mut store = PermStore::new();
    let stop = Right::whole(Verb::Stop);

    // T3 as the holder.
    let as_holder = store.grant(host(), t("T3"), "T2", stop.clone(), Level::Use, 1, &dir).unwrap();
    // T3 as the target, with a grant issued under a management grant on it.
    let on_target = store.grant(host(), t("T1"), "T3", stop.clone(), Level::Manage, 2, &dir).unwrap();
    let downstream = store.grant(t("T1"), t("T4"), "T3", stop.clone(), Level::Use, 3, &dir).unwrap();
    // A grant that mentions neither, but was issued by T3.
    let mm = store.grant(host(), t("T1"), "T5", stop.clone(), Level::ManageManage, 4, &dir).unwrap();
    let t3_manage = store.grant(t("T1"), t("T3"), "T5", stop.clone(), Level::Manage, 5, &dir).unwrap();
    let dependant = store.grant(t("T3"), t("T4"), "T5", stop.clone(), Level::Use, 6, &dir).unwrap();
    // Untouched.
    let unrelated = store.grant(host(), t("T2"), "T5", stop.clone(), Level::Use, 7, &dir).unwrap();

    let revoked = store.revoke_all_for("T3");
    assert_eq!(revoked, vec![as_holder, on_target, downstream, t3_manage, dependant]);
    for id in [as_holder, on_target, downstream, t3_manage, dependant] {
        assert!(!store.is_live(id), "{id} must be dead");
    }
    assert!(store.is_live(mm) && store.is_live(unrelated));
    assert_eq!(store.check(&t("T2"), "T5", &stop), Some(unrelated));
    assert_eq!(store.revoke_all_for("T3"), Vec::<GrantId>::new());
}

#[test]
fn ring_direction_bounds_who_may_grant_on_what() {
    let rings = [Ring::System, Ring::Supervisor, Ring::Reactor];
    for issuer in rings {
        for target in rings {
            let dir = Dir::with(&[
                ("A", issuer),
                ("B", target),
                ("C", Ring::Reactor),
            ]);
            let mut store = PermStore::new();
            let right = Right::whole(Verb::New);
            store.grant(host(), t("A"), "B", right.clone(), Level::Manage, 1, &dir).unwrap();
            let result = store.grant(t("A"), t("C"), "B", right.clone(), Level::Use, 2, &dir);
            assert_eq!(
                result.is_ok(),
                may_manage(issuer, target),
                "{issuer} -> {target}"
            );
            if !may_manage(issuer, target) {
                assert_eq!(result, Err(Denied::RingDirection { issuer, target }));
            }
        }
    }

    // The three rules, spelled out: Ring 2 may not grant on Ring 1 or Ring 0,
    // Ring 1 may not grant on Ring 0, Ring 0 may grant on all three.
    let right = Right::whole(Verb::Copy);
    let cases = [
        ("T4", "T1", false),
        ("T4", "T0", false),
        ("T2", "T0", false),
        ("T0", "T0", true),
        ("T0", "T1", true),
        ("T0", "T3", true),
        ("T2", "T1", true),
        ("T2", "T3", true),
        ("T3", "T3", true),
    ];
    for (issuer, target, allowed) in cases {
        let dir = dir();
        let mut store = PermStore::new();
        store.grant(host(), t(issuer), target, right.clone(), Level::Manage, 1, &dir).unwrap();
        let result = store.grant(t(issuer), t("T5"), target, right.clone(), Level::Use, 2, &dir);
        assert_eq!(result.is_ok(), allowed, "{issuer} -> {target}: {result:?}");
    }
    assert_eq!(ring_rank(Ring::System), 0);
    assert_eq!(ring_rank(Ring::Supervisor), 1);
    assert_eq!(ring_rank(Ring::Reactor), 2);
    assert!(may_create(Ring::Supervisor, Ring::Reactor));
    assert!(may_create(Ring::Supervisor, Ring::Supervisor));
    assert!(!may_create(Ring::Reactor, Ring::Supervisor));
    assert!(!may_create(Ring::Supervisor, Ring::System));
}

#[test]
fn a_grant_never_exceeds_the_issuer_or_the_host_ceiling() {
    let dir = dir();
    let mut store = PermStore::new();
    let source = Right::write(path("source"));
    let period = Right::write(path("source.period_ms"));
    store.grant(host(), t("T2"), "T3", source.clone(), Level::Manage, 1, &dir).unwrap();
    store.grant(host(), t("T2"), "T3", source.clone(), Level::ManageManage, 1, &dir).unwrap();

    // Without a ceiling every level below the issuer's is allowed.
    store.grant(t("T2"), t("T4"), "T3", source.clone(), Level::Manage, 2, &dir).unwrap();

    // The host caps T5 at use on the whole `source` prefix.
    store.set_ceiling(t("T5"), "T3", source.clone(), Some(Level::Use));
    store.grant(t("T2"), t("T5"), "T3", source.clone(), Level::Use, 3, &dir).unwrap();
    assert_eq!(
        store.grant(t("T2"), t("T5"), "T3", source.clone(), Level::Manage, 4, &dir),
        Err(Denied::AboveCeiling { ceiling: Level::Use })
    );
    assert_eq!(
        store.grant(t("T2"), t("T5"), "T3", period.clone(), Level::Manage, 4, &dir),
        Err(Denied::AboveCeiling { ceiling: Level::Use })
    );
    // A cap on the whole target covers every write right; a cap on another
    // verb does not.
    store.set_ceiling(t("T5"), "T3", Right::whole(Verb::Write), Some(Level::Use));
    store.set_ceiling(t("T5"), "T3", Right::whole(Verb::Read), Some(Level::ManageManage));
    assert_eq!(store.ceiling(&t("T5"), "T3", &period), Some(Level::Use));
    assert_eq!(store.ceiling(&t("T5"), "T3", &Right::whole(Verb::Read)), Some(Level::ManageManage));

    // A more specific prefix overrides the broader cap.
    store.set_ceiling(t("T5"), "T3", period.clone(), Some(Level::Manage));
    assert_eq!(store.ceiling(&t("T5"), "T3", &period), Some(Level::Manage));
    assert_eq!(store.ceiling(&t("T5"), "T3", &source), Some(Level::Use));
    store.grant(t("T2"), t("T5"), "T3", period.clone(), Level::Manage, 5, &dir).unwrap();

    // Lifting the specific caps falls back to the broader one; lifting every
    // cap that covers the right removes it.
    store.set_ceiling(t("T5"), "T3", period.clone(), None);
    assert_eq!(store.ceiling(&t("T5"), "T3", &period), Some(Level::Use));
    store.set_ceiling(t("T5"), "T3", source.clone(), None);
    assert_eq!(store.ceiling(&t("T5"), "T3", &period), Some(Level::Use));
    store.set_ceiling(t("T5"), "T3", Right::whole(Verb::Write), None);
    assert_eq!(store.ceiling(&t("T5"), "T3", &period), None);
    assert_eq!(store.ceiling(&t("T5"), "T3", &Right::whole(Verb::Write)), None);
    assert_eq!(store.ceiling(&t("T4"), "T3", &source), None);

    // The host's own roots are not capped and need no directory entry.
    store.set_ceiling(t("T5"), "T3", source.clone(), Some(Level::Use));
    store.grant(host(), t("T5"), "T3", source.clone(), Level::ManageManage, 6, &dir).unwrap();
    store.grant(host(), t("T9"), "T8", source.clone(), Level::Use, 7, &dir).unwrap();
}

#[test]
fn unknown_triggers_are_refused() {
    let dir = dir();
    let mut store = PermStore::new();
    let right = Right::whole(Verb::Read);
    assert_eq!(
        store.grant(t("T9"), t("T4"), "T3", right.clone(), Level::Use, 1, &dir),
        Err(Denied::UnknownTrigger("T9".into()))
    );
    assert_eq!(
        store.grant(t("T1"), t("T4"), "T9", right.clone(), Level::Use, 1, &dir),
        Err(Denied::UnknownTrigger("T9".into()))
    );
    store.grant(host(), t("T1"), "T3", right.clone(), Level::Manage, 1, &dir).unwrap();
    assert_eq!(
        store.grant(t("T1"), t("T9"), "T3", right.clone(), Level::Use, 2, &dir),
        Err(Denied::UnknownTrigger("T9".into()))
    );
    assert_eq!(
        store.grant(host(), Principal::Host, "T3", right, Level::Use, 3, &dir),
        Err(Denied::UnknownTrigger("host".into()))
    );
}

#[test]
fn views_carry_the_provenance_of_every_grant() {
    let dir = dir();
    let mut store = PermStore::new();
    let right = Right::write(path("input.blocks[*].text"));

    let root = store.grant(host(), t("T1"), "T3", right.clone(), Level::ManageManage, 100, &dir).unwrap();
    let manage = store.grant(t("T1"), t("T2"), "T3", right.clone(), Level::Manage, 200, &dir).unwrap();
    let use_grant = store.grant(t("T2"), t("T4"), "T3", right.clone(), Level::Use, 300, &dir).unwrap();
    let own = store.grant(host(), t("T1"), "T3", Right::whole(Verb::Read), Level::Use, 400, &dir).unwrap();

    let views = store.list(&t("T1"), "T3");
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].id, root);
    assert_eq!(views[0].issuer, Principal::Host);
    assert!(views[0].root);
    assert!(views[0].upstream.is_empty());
    assert_eq!(views[0].issued_at_us, 100);
    assert_eq!(views[1].id, own);
    assert!(views[1].root);

    let issued = store.list(&t("T2"), "T3");
    assert_eq!(issued.len(), 1);
    assert_eq!(issued[0].issuer, t("T1"));
    assert!(!issued[0].root);
    assert_eq!(issued[0].upstream, vec![root]);
    assert_eq!(issued[0].issued_at_us, 200);

    let view = store.view(use_grant).expect("view");
    assert_eq!(view.holder, t("T4"));
    assert_eq!(view.level, Level::Use);
    assert_eq!(view.issuer, t("T2"));
    assert_eq!(view.upstream, vec![manage, root]);
    assert_eq!(view.issued_at_us, 300);

    assert_eq!(store.list_all(&t("T1"),).len(), 2);
    assert_eq!(store.targets_of(&t("T1")), vec!["T3".to_string()]);
    assert!(store.list(&t("T5"), "T3").is_empty());
    let mut other = PermStore::new();
    let mut foreign = None;
    for target in ["T3", "T2", "T5", "T1", "T0"] {
        foreign = Some(other.grant(host(), t("T5"), target, right.clone(), Level::Use, 9, &dir).unwrap());
    }
    let foreign = foreign.expect("granted");
    assert_eq!(store.view(foreign), None);

    // who_can answers with the use grants that cover the right.
    let leaf = Right::write(path("input.blocks[0].text"));
    let who = store.who_can("T3", &leaf);
    assert_eq!(who.iter().map(|v| v.holder.clone()).collect::<Vec<_>>(), vec![t("T4")]);
    assert_eq!(store.who_can("T3", &Right::whole(Verb::Stop)).len(), 0);

    // A revoked grant leaves the views.
    store.revoke(&host(), root).unwrap();
    assert!(store.list(&t("T2"), "T3").is_empty());
    assert!(store.who_can("T3", &leaf).is_empty());
    assert_eq!(store.list(&t("T1"), "T3").len(), 1);
}

#[test]
fn visible_fields_is_per_leaf() {
    let dir = dir();
    let mut store = PermStore::new();
    let all = [
        path("source.kind"),
        path("source.period_ms"),
        path("input.blocks[0].kind"),
        path("input.blocks[0].text"),
        path("input.blocks[1].text"),
        path("inference.effort"),
    ];

    // Nothing readable at first.
    assert!(store.visible_fields(&t("T4"), "T3", &all).is_empty());

    // The `text` alias is a write right: it reads nothing.
    let text = Right::parse("text").expect("alias");
    store.grant(host(), t("T4"), "T3", text, Level::Use, 1, &dir).unwrap();
    assert!(store.visible_fields(&t("T4"), "T3", &all).is_empty());

    // A read prefix on the block text covers every block's text and nothing else.
    let text_read = Right::read(path("input.blocks[*].text"));
    store.grant(host(), t("T4"), "T3", text_read, Level::Use, 2, &dir).unwrap();
    assert_eq!(
        store.visible_fields(&t("T4"), "T3", &all),
        vec![path("input.blocks[0].text"), path("input.blocks[1].text")]
    );

    // A `source` prefix adds the whole source node.
    store.grant(host(), t("T4"), "T3", Right::read(path("source")), Level::Use, 3, &dir).unwrap();
    assert_eq!(
        store.visible_fields(&t("T4"), "T3", &all),
        vec![
            path("source.kind"),
            path("source.period_ms"),
            path("input.blocks[0].text"),
            path("input.blocks[1].text"),
        ]
    );

    // Whole-target read sees everything.
    store.grant(host(), t("T5"), "T3", Right::whole(Verb::Read), Level::Use, 3, &dir).unwrap();
    assert_eq!(store.visible_fields(&t("T5"), "T3", &all), all.to_vec());

    // A concrete index does not cover its siblings; manage is not read.
    store.grant(host(), t("T2"), "T3", Right::read(path("input.blocks[0].kind")), Level::Manage, 4, &dir).unwrap();
    assert!(store.visible_fields(&t("T2"), "T3", &all).is_empty());

    // Revocation takes the leaves away again.
    store.revoke(&host(), store.check(&t("T5"), "T3", &Right::whole(Verb::Read)).unwrap()).unwrap();
    assert!(store.visible_fields(&t("T5"), "T3", &all).is_empty());
}

#[test]
fn rights_parse_from_verbs_paths_and_the_eight_aliases() {
    for alias in ALIASES {
        let right = Right::parse(alias.name).expect("alias parses");
        assert_eq!(right.verb, Verb::Write, "{}", alias.name);
        assert_eq!(right.path.as_ref().map(FieldPath::to_string), Some(alias.prefix.to_string()));
        assert_eq!(right.to_string(), format!("write:{}", alias.prefix));
    }
    assert_eq!(Right::parse("pause").unwrap(), Right::whole(Verb::Pause));
    assert_eq!(Right::parse(" delegate_frame ").unwrap(), Right::whole(Verb::DelegateFrame));
    assert_eq!(
        Right::parse("read:source.period_ms").unwrap(),
        Right::read(path("source.period_ms"))
    );
    assert_eq!(Right::parse("write:source").unwrap().to_string(), "write:source");
    assert_eq!(Right::parse("write:input.blocks[*].text").unwrap().verb, Verb::Write);

    assert_eq!(Right::parse("dance"), Err(RightError::UnknownVerb("dance".into())));
    assert_eq!(Right::parse("pause:source"), Err(RightError::PathNotAllowed(Verb::Pause)));
    assert!(matches!(Right::parse("write:source..period"), Err(RightError::BadPath(_))));
    assert_eq!(Right::parse("write:nowhere"), Err(RightError::UnknownField("nowhere".into())));
    assert_eq!(Right::parse("read:Source"), Err(RightError::BadPath("bad field name in `Source`".into())));

    // A prefix covers its sub-paths and nothing above or beside it.
    let source = Right::write(path("source"));
    assert!(source.covers(&Right::write(path("source.period_ms"))));
    assert!(source.covers(&Right::write(path("source.condition.ref"))));
    assert!(!source.covers(&Right::write(path("schedule.priority"))));
    assert!(!source.covers(&Right::whole(Verb::Write)));
    assert!(!source.covers(&Right::read(path("source.period_ms"))));
    assert!(Right::whole(Verb::Write).covers(&source));
    assert!(Right::parse("text").unwrap().covers(&Right::write(path("input.blocks[7].text"))));
    assert!(!Right::parse("text").unwrap().covers(&Right::write(path("input.blocks[7].kind"))));
    assert!(!Right::whole(Verb::Stop).covers(&Right::whole(Verb::Delete)));

    // Every verb has a stable spelling that round-trips.
    for verb in Verb::ALL {
        assert_eq!(Verb::parse(verb.as_str()), Some(*verb));
        assert_eq!(Right::parse(verb.as_str()).unwrap(), Right::whole(*verb));
    }
    assert_eq!(Verb::ALL.len(), 21);
    assert_eq!(Verb::parse("get"), None);
    for level in Level::ALL {
        assert_eq!(Level::parse(level.as_str()), Some(*level));
    }
    assert_eq!(Level::Use.above(), Some(Level::Manage));
    assert_eq!(Level::Manage.above(), Some(Level::ManageManage));
    assert_eq!(Level::ManageManage.above(), None);
    assert_eq!(Level::Manage.mark(), "@");
}

#[test]
fn the_first_covering_use_grant_answers_a_check() {
    let dir = dir();
    let mut store = PermStore::new();
    let source = Right::write(path("source"));
    let period = Right::write(path("source.period_ms"));

    let first = store.grant(host(), t("T4"), "T3", period.clone(), Level::Use, 1, &dir).unwrap();
    let second = store.grant(host(), t("T4"), "T3", source.clone(), Level::Use, 2, &dir).unwrap();
    assert_eq!(store.check(&t("T4"), "T3", &period), Some(first));
    assert_eq!(store.check(&t("T4"), "T3", &source), Some(second));
    assert_eq!(store.check(&t("T4"), "T3", &Right::whole(Verb::Write)), None);

    // A management grant never answers a check.
    store.grant(host(), t("T5"), "T3", source.clone(), Level::Manage, 3, &dir).unwrap();
    assert_eq!(store.check(&t("T5"), "T3", &period), None);
    assert!(store.holds(&t("T5"), "T3", &period, Level::Manage).is_some());
    assert_eq!(store.own_level(&t("T5"), "T3", &period), Some((Level::Manage, store.list(&t("T5"), "T3")[0].id)));

    // The next live grant takes over once the first is gone.
    store.revoke(&host(), first).unwrap();
    assert_eq!(store.check(&t("T4"), "T3", &period), Some(second));
    assert_eq!(store.list(&t("T4"), "T3").len(), 1);
}

#[test]
fn duplicate_grants_are_refused_and_ids_are_never_reused() {
    let dir = dir();
    let mut store = PermStore::new();
    let right = Right::whole(Verb::Run);
    assert!(store.is_empty());

    let first = store.grant(host(), t("T4"), "T3", right.clone(), Level::Use, 1, &dir).unwrap();
    assert_eq!(
        store.grant(host(), t("T4"), "T3", right.clone(), Level::Use, 2, &dir),
        Err(Denied::Duplicate)
    );
    // Another level on the same right is a different grant.
    let manage = store.grant(host(), t("T4"), "T3", right.clone(), Level::Manage, 3, &dir).unwrap();
    assert_eq!(store.len(), 2);
    assert_eq!(first.get(), 1);
    assert_eq!(manage.get(), 2);

    store.revoke(&host(), first).unwrap();
    let again = store.grant(host(), t("T4"), "T3", right.clone(), Level::Use, 4, &dir).unwrap();
    assert_eq!(again.get(), 3);
    assert!(!store.is_live(first));
    assert_eq!(store.get(first).expect("record kept").issued_at_us, 1);
    let mut other = PermStore::new();
    let mut foreign = None;
    for target in ["T3", "T2", "T5", "T1"] {
        foreign = Some(other.grant(host(), t("T4"), target, right.clone(), Level::Use, 9, &dir).unwrap());
    }
    let foreign = foreign.expect("granted");
    assert_eq!(store.revoke(&host(), foreign), Err(Denied::UnknownGrant(foreign)));
}

#[test]
fn the_revocation_flag_is_shared_with_every_clone() {
    let dir = dir();
    let mut store = PermStore::new();
    let right = Right::whole(Verb::View);
    let parent = store.grant(host(), t("T1"), "T3", right.clone(), Level::Manage, 1, &dir).unwrap();
    let child = store.grant(t("T1"), t("T4"), "T3", right.clone(), Level::Use, 2, &dir).unwrap();

    let parent_flag = store.get(parent).unwrap().revocation();
    let child_flag = store.get(child).unwrap().revocation();
    assert!(!parent_flag.is_revoked() && !child_flag.is_revoked());

    store.revoke(&host(), parent).unwrap();
    assert!(parent_flag.is_revoked());
    assert!(child_flag.is_revoked());
    assert!(!store.get(parent).unwrap().is_live());
}

fn root(holder: &str, target: &str, right: Right) -> Seed {
    Seed::Root { holder: t(holder), target: target.to_string(), right, level: Level::Use }
}

fn derived(holder: &str, target: &str, right: Right, upstream: GrantId) -> Seed {
    Seed::Derived { holder: t(holder), target: target.to_string(), right, level: Level::Use, upstream }
}

#[test]
fn a_host_batch_is_all_or_nothing() {
    let dir = dir();
    let mut store = PermStore::new();
    let read = Right::whole(Verb::Read);
    let stop = Right::whole(Verb::Stop);

    // A refused batch writes nothing, not even the seeds that were fine.
    let before = store.len();
    assert_eq!(
        store.grant_batch(
            vec![
                root("T4", "T3", read.clone()),
                root("T4", "T3", stop.clone()),
                root("T4", "T3", read.clone()),
            ],
            1,
        ),
        Err(Denied::Duplicate)
    );
    assert_eq!(store.len(), before);
    assert!(store.list(&t("T4"), "T3").is_empty());

    // A batch that collides with a live grant is refused as a whole.
    let existing = store.grant(host(), t("T4"), "T3", read.clone(), Level::Use, 1, &dir).unwrap();
    assert_eq!(
        store.grant_batch(vec![root("T5", "T3", stop.clone()), root("T4", "T3", read.clone())], 2),
        Err(Denied::Duplicate)
    );
    assert!(store.list(&t("T5"), "T3").is_empty());

    // The host is the holder of nothing.
    assert_eq!(
        store.grant_batch(vec![Seed::Root { holder: host(), target: "T3".into(), right: stop.clone(), level: Level::Use }], 3),
        Err(Denied::UnknownTrigger("host".into()))
    );

    let ids = store
        .grant_batch(vec![root("T5", "T3", stop.clone()), root("T4", "T2", stop)], 4)
        .expect("batch");
    assert_eq!(ids.len(), 2);
    assert_eq!(store.len(), before + 3);
    assert!(ids.iter().all(|id| store.view(*id).expect("view").root));
    assert_eq!(store.check(&t("T5"), "T3", &Right::whole(Verb::Stop)), Some(ids[0]));
    assert!(existing.get() < ids[0].get());
}

#[test]
fn a_derived_grant_dies_with_the_grant_it_derives_from() {
    let dir = dir();
    let mut store = PermStore::new();
    let source = Right::write(path("source"));
    let period = Right::write(path("source.period_ms"));

    let read = store.grant(host(), t("T1"), "T2", Right::whole(Verb::Read), Level::Use, 1, &dir).unwrap();
    let manage = store.grant(host(), t("T2"), "T2", source.clone(), Level::Manage, 2, &dir).unwrap();
    let write = store.grant(t("T2"), t("T1"), "T2", source.clone(), Level::Use, 3, &dir).unwrap();

    // A derived grant may not exceed its upstream.
    let bad_upstream = store.grant_batch(vec![derived("T1", "T4", source.clone(), read)], 4);
    assert_eq!(bad_upstream, Err(Denied::ExceedsUpstream));
    let bad_level = store.grant_batch(
        vec![Seed::Derived {
            holder: t("T1"),
            target: "T4".into(),
            right: source.clone(),
            level: Level::Manage,
            upstream: write,
        }],
        4,
    );
    assert_eq!(bad_level, Err(Denied::ExceedsUpstream));
    let mut other = PermStore::new();
    let mut foreign = None;
    for target in ["T3", "T2", "T5", "T1", "T0"] {
        foreign = Some(other.grant(host(), t("T4"), target, Right::whole(Verb::Run), Level::Use, 9, &dir).unwrap());
    }
    let unknown = store.grant_batch(vec![derived("T1", "T4", source.clone(), foreign.expect("granted"))], 4);
    assert!(matches!(unknown, Err(Denied::UnknownGrant(_))));
    assert!(store.list(&t("T1"), "T4").is_empty());

    // A derived grant covers no more than its upstream, and is issued by
    // the host without being a root.
    let ids = store
        .grant_batch(
            vec![
                derived("T1", "T4", Right::whole(Verb::Read), read),
                derived("T1", "T4", period.clone(), write),
            ],
            5,
        )
        .expect("derived batch");
    let view = store.view(ids[1]).expect("view");
    assert_eq!(view.issuer, Principal::Host);
    assert!(!view.root);
    assert_eq!(view.upstream, vec![write, manage]);
    assert_eq!(store.check(&t("T1"), "T4", &period), Some(ids[1]));
    assert_eq!(store.check(&t("T1"), "T4", &source), None);

    // Revoking the upstream takes the derived grant with it, wherever the
    // revocation starts in the chain.
    assert_eq!(store.revoke(&t("T2"), write), Ok(vec![write, ids[1]]));
    assert!(!store.is_live(ids[1]));
    assert!(store.is_live(ids[0]));
    assert_eq!(store.revoke(&host(), manage), Ok(vec![manage]));
    assert_eq!(store.revoke(&host(), read), Ok(vec![read, ids[0]]));
    assert!(!store.is_live(ids[0]));

    // A derived grant cannot be issued from a revoked upstream.
    let gone = store
        .grant_batch(vec![derived("T1", "T4", period, read)], 6)
        .expect_err("upstream is revoked");
    assert!(matches!(gone, Denied::AlreadyRevoked(_) | Denied::ExceedsUpstream));
}

#[test]
fn a_snapshot_puts_back_every_grant_id_and_flag() {
    let dir = dir();
    let mut store = PermStore::new();
    let write = Right::whole(Verb::Write);
    let read = Right::whole(Verb::Read);
    let manage = store
        .grant(host(), t("T0"), "T1", write.clone(), Level::Manage, 1, &dir)
        .expect("host root");
    let top = store
        .grant(host(), t("T0"), "T1", write.clone(), Level::ManageManage, 1, &dir)
        .expect("host root");
    let pass = store
        .grant(t("T0"), t("T1"), "T1", write.clone(), Level::Use, 2, &dir)
        .expect("derived use");
    let root = store
        .grant(host(), t("T2"), "T3", read.clone(), Level::Use, 3, &dir)
        .expect("host root");
    store.set_ceiling(t("T1"), "T1", write.clone(), Some(Level::Use));
    let token = store.get(pass).expect("the grant").revocation();
    let before = store.snapshot();

    // Everything a command can do to the store after the snapshot.
    let extra = store
        .grant(host(), t("T2"), "T1", read.clone(), Level::Use, 4, &dir)
        .expect("a new grant");
    assert_eq!(store.revoke(&host(), manage), Ok(vec![manage, pass]));
    store.revoke_all_for("T3");
    store.set_ceiling(t("T1"), "T1", write.clone(), None);
    assert!(token.is_revoked());
    assert!(!store.is_live(root));
    assert!(store.is_live(extra));

    // Putting the snapshot back makes the store exactly what it was.
    store.restore(before);
    assert_eq!(store.len(), 4);
    assert!(store.get(extra).is_none());
    assert!(store.is_live(manage) && store.is_live(top) && store.is_live(pass) && store.is_live(root));
    assert!(!token.is_revoked(), "a flag shared with an earlier clone is live again");
    assert_eq!(store.view(top).expect("view").level, Level::ManageManage);
    assert_eq!(store.view(pass).expect("view").upstream, vec![manage]);
    assert_eq!(store.check(&t("T1"), "T1", &write), Some(pass));
    assert_eq!(store.ceiling(&t("T1"), "T1", &write), Some(Level::Use));
    // The id counter came back too: the next grant takes the id it would have taken.
    let again = store
        .grant(host(), t("T4"), "T5", read, Level::Use, 5, &dir)
        .expect("host root");
    assert_eq!(again.get(), extra.get());
}

#[test]
fn a_permission_checkpoint_round_trips_tombstones_ceilings_and_next_id() {
    let dir = dir();
    let mut store = PermStore::new();
    let write = Right::write(path("source.period_ms"));
    let root = store
        .grant(
            host(),
            t("T1"),
            "T3",
            write.clone(),
            Level::Manage,
            10,
            &dir,
        )
        .expect("host root");
    let kept_one = store
        .grant(t("T1"), t("T2"), "T3", write.clone(), Level::Use, 11, &dir)
        .expect("first use");
    let kept_two = store
        .grant(t("T1"), t("T4"), "T3", write.clone(), Level::Use, 12, &dir)
        .expect("second use");
    let revoked = store
        .grant(t("T1"), t("T5"), "T3", write.clone(), Level::Use, 13, &dir)
        .expect("third use");
    assert_eq!(store.revoke(&t("T1"), revoked), Ok(vec![revoked]));
    store.set_ceiling(t("T2"), "T3", write.clone(), Some(Level::Use));
    let saved = store.checkpoint_export();
    assert_eq!(saved.grants.len(), 4, "revoked grant stays as a tombstone");
    assert_eq!(saved.ceilings.len(), 1);
    assert_eq!(root.get(), 1, "ids start at one");

    let mut fresh = PermStore::new();
    fresh.restore_checkpoint(&saved).expect("valid checkpoint");
    assert_eq!(fresh.checkpoint_export(), saved);
    assert_eq!(fresh.check(&t("T2"), "T3", &write), Some(kept_one));
    assert_eq!(fresh.check(&t("T4"), "T3", &write), Some(kept_two));
    assert_eq!(fresh.check(&t("T5"), "T3", &write), None);
    assert!(!fresh.is_live(revoked), "a revoked tombstone stays revoked");
    assert_eq!(fresh.ceiling(&t("T2"), "T3", &write), Some(Level::Use));
    let next = fresh
        .grant(
            host(),
            t("T4"),
            "T3",
            Right::whole(Verb::Read),
            Level::Use,
            14,
            &dir,
        )
        .expect("next grant");
    assert_eq!(next.get(), saved.next_id + 1);

    // A successful restore replaces the whole graph, not only what it names.
    let stray = fresh
        .grant(
            host(),
            t("T4"),
            "T3",
            Right::whole(Verb::Stop),
            Level::Use,
            15,
            &dir,
        )
        .expect("stray");
    fresh.restore_checkpoint(&saved).expect("replace");
    assert_eq!(fresh.checkpoint_export(), saved);
    assert!(!fresh.is_live(stray));
}

#[test]
fn malformed_permission_checkpoints_are_refused_without_partial_restore() {
    let dir = dir();
    let mut store = PermStore::new();
    let write = Right::write(path("source.period_ms"));
    let root = store
        .grant(
            host(),
            t("T1"),
            "T3",
            write.clone(),
            Level::Manage,
            10,
            &dir,
        )
        .expect("host root");
    let child = store
        .grant(t("T1"), t("T2"), "T3", write.clone(), Level::Use, 11, &dir)
        .expect("derived use");
    store.set_ceiling(t("T2"), "T3", write.clone(), Some(Level::Use));
    let valid = store.checkpoint_export();
    assert_eq!(valid.grants.len(), 2);
    assert_eq!(valid.ceilings.len(), 1);

    let mut cases: Vec<(&'static str, PermCheckpoint, &'static str)> = Vec::new();
    let push = |cases: &mut Vec<(&'static str, PermCheckpoint, &'static str)>,
                name: &'static str,
                expected: &'static str,
                edit: &dyn Fn(&mut PermCheckpoint)| {
        let mut bad = valid.clone();
        edit(&mut bad);
        cases.push((name, bad, expected));
    };
    push(
        &mut cases,
        "unknown grant holder",
        "unknown checkpoint principal X",
        &|cp| cp.grants[0].holder = "X".into(),
    );
    push(
        &mut cases,
        "unknown grant issuer",
        "unknown checkpoint principal X",
        &|cp| cp.grants[0].issuer = "X".into(),
    );
    push(
        &mut cases,
        "invalid grant right",
        "invalid grant right",
        &|cp| {
            cp.grants[0].right = serde_json::json!({"verb": "bogus"});
        },
    );
    push(
        &mut cases,
        "unknown grant level",
        "unknown grant level owner",
        &|cp| cp.grants[0].level = "owner".into(),
    );
    push(
        &mut cases,
        "grant id zero",
        "checkpoint grant id 0",
        &|cp| {
            cp.grants[0].id = 0;
        },
    );
    push(
        &mut cases,
        "duplicate grant id",
        "duplicate checkpoint grant id",
        &|cp| cp.grants[1].id = cp.grants[0].id,
    );
    push(
        &mut cases,
        "missing upstream",
        "checkpoint grant references missing upstream",
        &|cp| cp.grants[0].upstream = Some(999),
    );
    push(
        &mut cases,
        "invalid ceiling right",
        "invalid ceiling right",
        &|cp| cp.ceilings[0].right = serde_json::json!({"verb": "bogus"}),
    );
    push(
        &mut cases,
        "unknown ceiling level",
        "unknown ceiling level owner",
        &|cp| cp.ceilings[0].level = "owner".into(),
    );
    push(
        &mut cases,
        "unknown ceiling holder",
        "unknown checkpoint principal X",
        &|cp| cp.ceilings[0].holder = "X".into(),
    );
    push(
        &mut cases,
        "next id behind grants",
        "checkpoint next grant id is behind existing grants",
        &|cp| {
            let max = cp.grants.iter().map(|g| g.id).max().expect("grants");
            cp.next_id = max - 1;
        },
    );

    for (name, bad, expected) in cases {
        let before = store.checkpoint_export();
        let err = store.restore_checkpoint(&bad).expect_err(name);
        assert!(
            err.contains(expected),
            "{name}: expected {expected}, got {err}"
        );
        assert_eq!(
            store.checkpoint_export(),
            before,
            "{name}: refused restore left a partial change"
        );
        assert_eq!(store.check(&t("T2"), "T3", &write), Some(child), "{name}");
        assert!(store.is_live(child), "{name}");
        assert_eq!(store.view(root).expect("root view").upstream, Vec::new());
    }
}
