//! Durable new-self and sleep handoffs through the Host and scripted transport.
use super::*;
use hyperreactor_kernel::host::{
    config::{ArchiveMode, CheckpointMode},
    llm,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Durable(PathBuf);

impl Durable {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "hr-child-prefix-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> HostConfig {
        let mut c = HostConfig::default();
        c.tools.enabled = false;
        c.archive.mode = Some(ArchiveMode::Durable);
        c.archive.path = Some(self.0.join("archive.sqlite").to_string_lossy().into_owned());
        c.checkpoint.mode = CheckpointMode::Durable;
        c.checkpoint.path = Some(self.0.join("state.json").to_string_lossy().into_owned());
        c
    }

    fn snapshot(&self) -> Value {
        serde_json::from_slice(&fs::read(self.0.join("state.json")).unwrap()).unwrap()
    }
}

impl Drop for Durable {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn event(channel: &str) -> Event {
    Event::ExternalChannel {
        channel: channel.into(),
    }
}

fn start_handoff(host_config: HostConfig, anchored: bool) -> (Rig, Handle, Option<i64>, u64) {
    let mut scripts = Vec::new();
    if anchored {
        scripts.push(vec![text("BASE_MARK"), completed()]);
    }
    let command = r#"new self {"source":{"kind":"external","external":{"channel":"child"}},"input":{"blocks":[{"kind":"text","text":"CHILD_START"}]},"limits":{"max_fires":5,"expires_at_us":900000000},"lifecycle":{"renew_mode":"auto"}}"#;
    scripts.push(vec![
        tg_line("create", command),
        text("HANDOFF_MARK"),
        completed(),
    ]);
    scripts.push(vec![text("LATER_PARENT_MARK"), completed()]);
    let mut rig = Rig::new_with_config(scripts, NOW, host_config);
    let mut config = model(Protocol::Functions);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.source.external = Some(ExternalSpec {
        channel: "parent".into(),
    });
    let parent = rig.register(0, Ring::System, config);
    let base = anchored.then(|| {
        assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
        rig.settle_at(NOW);
        let node = wait_head(&mut rig.host, parent, NOW);
        let point = rig.host.archive().prefix(node).unwrap();
        assert!(
            rig.host
                .kernel_mut()
                .retarget_prompt_from(parent, point, Some(node))
        );
        node
    });
    let now = NOW + 100_000;
    assert_eq!(rig.host.deliver(event("parent"), now), 1);
    (rig, parent, base, now)
}

fn committed_child(dir: &Durable, anchored: bool) -> (Rig, Handle, Option<i64>, i64) {
    let (mut rig, parent, base, now) = start_handoff(dir.config(), anchored);
    rig.settle_at(now);
    let child = rig.host.harness().resolve("T2").unwrap();
    let head = wait_head(&mut rig.host, parent, now);
    assert_ne!(base, Some(head));
    let archived = rig.host.archive().prefix(head).unwrap();
    assert!(
        archived
            .items()
            .any(|item| item.to_string().contains("HANDOFF_MARK"))
    );
    rig.host.checkpoint_now().unwrap();
    (rig, child, base, head)
}

// Pause the real writer between two batches, without holding the SQLite
// write lock needed by unrelated Host bookkeeping.
fn pause_writer(host: &mut Host) -> std::sync::mpsc::Sender<()> {
    use std::sync::{Mutex, mpsc};
    let (entered, ready) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let gate = Mutex::new(Some(resume));
    host.archive_mut().set_wake_notifier(Some(Arc::new(move || {
        if let Some(resume) = gate.lock().unwrap().take() {
            let _ = entered.send(());
            let _ = resume.recv_timeout(Duration::from_secs(10));
        }
    })));
    let marker = hyperreactor_kernel::prompt::CachePoint::committed(
        vec![json!({"role":"user", "content":"gate"})],
        vec![],
        hyperreactor_kernel::inference::Protocol::Functions,
    )
    .unwrap();
    host.archive().commit(None, marker).unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    release
}

#[test]
fn model_text_receipt_waits_for_publication_and_observes_revocation() {
    use std::sync::mpsc::TryRecvError;
    for revoke in [false, true] {
        let dir = Durable::new();
        let mut rig = Rig::new_with_config(
            vec![vec![text("only this answer"), completed()]],
            NOW,
            dir.config(),
        );
        let mut config = model(Protocol::Functions);
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.context.follow = true;
        config.source.external = Some(ExternalSpec { channel: "draft".into() });
        let h = rig.register(0, Ring::System, config);
        let (started, replies) = rig.host.deliver_with_model_text(event("draft"), NOW);
        assert_eq!((started, replies.len()), (1, 1));
        let reply = &replies[0];
        let release = pause_writer(&mut rig.host);
        let before = rig.host.archive().writer_watermark().0;
        for _ in 0..1000 {
            rig.host.step(NOW);
            if rig.host.archive().writer_watermark().0 != before {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(rig.host.archive().writer_watermark().0, before + 1);
        assert_eq!(reply.result.try_recv(), Err(TryRecvError::Empty));
        release.send(()).unwrap();
        assert!(rig.host.archive().await_writes(Duration::from_secs(5)));
        assert_eq!(reply.result.try_recv(), Err(TryRecvError::Empty));
        if revoke {
            assert!(rig.host.kernel_mut().revoke(None, h, Rights::COMMIT, |_, _, _| true));
        }
        rig.settle_at(NOW);
        if revoke {
            assert_eq!(reply.result.try_recv(), Err(TryRecvError::Disconnected));
        } else {
            assert_eq!(reply.result.try_recv().unwrap().as_deref(), Ok("only this answer"));
        }
    }
}

#[test]
fn a_slow_writer_does_not_publish_a_partial_handoff_or_enqueue_twice() {
    enum Outcome {
        Publish,
        Cancel,
        Timeout,
        Edit,
        Revoke,
    }
    for outcome in [
        Outcome::Publish,
        Outcome::Cancel,
        Outcome::Timeout,
        Outcome::Edit,
        Outcome::Revoke,
    ] {
        let dir = Durable::new();
        let (mut rig, parent, base, now) = start_handoff(dir.config(), true);
        let host = &mut rig.host;
        let original = base.unwrap();
        let release = pause_writer(host);
        let before = host.archive().writer_watermark().0;
        let version = host.archive().head_version(Some(parent));
        for _ in 0..1000 {
            host.step(now);
            if host.archive().writer_watermark().0 != before {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(host.archive().writer_watermark().0, before + 1);
        let round = &host.llm_rounds()[0];
        let id = round.id;
        assert_eq!(round.state, llm::ModelState::Committing);
        assert!(!round.can_advance(host.kernel()));
        for _ in 0..3 {
            host.step(now);
        }
        assert_eq!(host.archive().head_version(Some(parent)), version);
        assert_eq!(host.archive().head(Some(parent)), Some(original));
        host.checkpoint_now().unwrap();
        let snapshot = dir.snapshot();
        assert!(!snapshot.to_string().contains("HANDOFF_MARK"));
        assert_eq!(snapshot["payload"]["kernel"]["slots"][1]["rights"], 0);
        if matches!(outcome, Outcome::Timeout) {
            llm::pump(host, now + 1_000_001);
        }
        release.send(()).unwrap();
        assert!(host.archive().await_writes(Duration::from_secs(5)));
        // The writer can finish between steps. A checkpoint taken now
        // must still describe the old publication in its entirety.
        assert_eq!(host.archive().head(Some(parent)), Some(original));
        host.checkpoint_now().unwrap();
        let saved = dir.snapshot();
        assert_eq!(saved["payload"]["archive"]["heads"][0]["node"], original);
        assert_eq!(saved["payload"]["kernel"]["slots"][1]["rights"], 0);
        let mut expected = original;
        match outcome {
            Outcome::Cancel => llm::cancel_round(host, id, "cancel during handoff", now),
            Outcome::Revoke => assert!(
                host.kernel_mut()
                    .revoke(None, parent, Rights::COMMIT, |_, _, _| true)
            ),
            Outcome::Edit => {
                let alternative = hyperreactor_kernel::prompt::CachePoint::committed(
                    vec![json!({"role":"user", "content":"EDIT_MARK"})],
                    vec![],
                    hyperreactor_kernel::inference::Protocol::Functions,
                )
                .unwrap();
                expected = host.archive_mut().save(Some(parent), &alternative).unwrap();
            }
            _ => {}
        }
        let end = now + 1_000_002;
        rig.settle_at(end);
        assert_eq!(rig.host.archive().writer_watermark().0, before + 1);
        assert_eq!(rig.transport.requests().len(), 2);
        let published = matches!(outcome, Outcome::Publish);
        assert_eq!(
            rig.events(&EventKind::RoundCommitted).len(),
            1 + usize::from(published)
        );
        let current = rig.host.archive().head(Some(parent)).unwrap();
        if published {
            assert_ne!(current, original);
            let recipe = &dir.snapshot()["payload"]["kernel"]["slots"][1]["recipe"];
            assert_eq!(recipe["prefix_node"], current);
        } else {
            assert_eq!(current, expected);
            assert_eq!(rig.host.deliver(event("child"), end), 0);
        }
    }
}

#[test]
fn inspection_and_recovery_reject_out_of_range_or_ambiguous_handoffs() {
    use hyperreactor_kernel::host::recovery::inspect_recovery_checkpoint;
    let dir = Durable::new();
    let (rig, _, _, head) = committed_child(&dir, true);
    drop(rig);
    let path = dir.0.join("state.json");
    let saved = hyperreactor_kernel::checkpoint::decode_envelope(&fs::read(&path).unwrap())
        .unwrap()
        .payload;
    for node in [0, saved.archive.visible_version + 1, head] {
        let mut invalid = saved.clone();
        let recipe = invalid.kernel.slots[1].recipe.as_mut().unwrap();
        recipe.prefix_node = Some(node);
        if node == head {
            recipe.fresh_items = Some(vec![]);
        }
        let bytes = serde_json::to_vec(&invalid.seal().unwrap()).unwrap();
        fs::write(&path, &bytes).unwrap();
        let mut config = dir.config();
        config.security.policy = open_policy();
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.clock = Arc::new(ManualClock::new(NOW + 600_000));
        for error in [
            inspect_recovery_checkpoint(&config, &[]).err().unwrap(),
            Host::try_new(config, deps).err().unwrap(),
        ] {
            assert!(error.contains("prefix node"), "{error}");
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn legacy_recipes_still_read_the_original_anchor_without_a_new_field() {
    let dir = Durable::new();
    let (rig, child, base, _) = committed_child(&dir, true);
    drop(rig);
    let path = dir.0.join("state.json");
    let mut legacy = hyperreactor_kernel::checkpoint::decode_envelope(&fs::read(&path).unwrap())
        .unwrap()
        .payload;
    for slot in &mut legacy.kernel.slots {
        if let Some(recipe) = slot.recipe.as_mut() {
            recipe.prefix_node = None;
        }
    }
    legacy.archive.visible_version = 0;
    fs::write(&path, serde_json::to_vec(&legacy.seal().unwrap()).unwrap()).unwrap();
    assert!(!dir.snapshot().to_string().contains("prefix_node"));
    let now = NOW + 600_000;
    let mut rig = Rig::new_with_config(vec![vec![text("done"), completed()]], now, dir.config());
    assert_eq!(
        dir.snapshot()["payload"]["kernel"]["slots"][1]["recipe"]["anchor_node"],
        json!(base)
    );
    rig.host.resume_recovered(child).unwrap();
    assert_eq!(rig.host.deliver(event("child"), now), 1);
    rig.settle_at(now);
    let input = request_text(&rig.transport.requests()[0]);
    assert!(input.contains("BASE_MARK"));
    assert!(!input.contains("HANDOFF_MARK"));
}

#[test]
fn a_fresh_parent_hands_off_without_copying_the_conversation_into_state() {
    let dir = Durable::new();
    let (rig, _, _, head) = committed_child(&dir, false);
    let saved = dir.snapshot();
    assert!(!saved.to_string().contains("HANDOFF_MARK"));
    let recipe = &saved["payload"]["kernel"]["slots"][1]["recipe"];
    assert!(recipe["anchor_node"].is_null());
    assert_eq!(recipe["prefix_node"], head);
    drop(rig);
}

const LEAF_EXPIRY: u64 = 9_000_000;

// Both handoffs use the same model-facing command. Only the coordinator
// chooses whether the intermediate Trigger can act as a supervisor.
fn relay_step(call: &str, ring: &str, channel: &str, task: &str, fires: u32, expiry: u64) -> Step {
    let patch = json!({
        "identity": {"ring": ring},
        "source": {"kind": "external", "external": {"channel": channel}},
        "input": {"blocks": [{"kind": "text", "text": task}]},
        "limits": {"max_fires": fires, "expires_at_us": expiry},
        "lifecycle": {"renew_mode": "auto"}
    });
    tg_line(call, &format!("new self {patch}"))
}

fn relay_worker(dir: &Durable, role: &str) -> (Rig, Handle, Handle) {
    let create = relay_step("create", role, "child", "CHILD_START", 3, 12_000_000);
    let mut rig = Rig::new_with_config(
        vec![vec![create, text("HANDOFF_MARK"), completed()]],
        NOW,
        dir.config(),
    );
    let mut config = model(Protocol::Functions);
    config.source.external = Some(ExternalSpec {
        channel: "parent".into(),
    });
    config.lifecycle.renew_mode = RenewMode::Auto;
    let parent = rig.register(0, Ring::System, config);
    assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
    rig.settle_at(NOW);
    let worker = rig.host.harness().resolve("T2").unwrap();
    rig.host.checkpoint_now().unwrap();
    drop(rig);

    let now = NOW + 200_000;
    let delegate = relay_step("delegate", "reactor", "leaf", "LEAF_TASK", 2, LEAF_EXPIRY);
    let mut rig = Rig::new_with_config(
        vec![vec![delegate, text("WORKER_RESULT"), completed()]],
        now,
        dir.config(),
    );
    rig.host.resume_recovered(worker).unwrap();
    assert_eq!(rig.host.deliver(event("child"), now), 1);
    rig.settle_at(now);
    (rig, parent, worker)
}

fn committed_relay(dir: &Durable) -> (Handle, Handle) {
    let (mut rig, parent, worker) = relay_worker(dir, "supervisor");
    assert_eq!(rig.host.kernel().ring(worker), Some(Ring::Supervisor));
    let head = wait_head(&mut rig.host, worker, NOW + 200_000);
    let leaf = rig.host.harness().resolve("T3").unwrap();
    assert_eq!(rig.host.kernel().ring(leaf), Some(Ring::Reactor));
    rig.host.checkpoint_now().unwrap();
    let saved = dir.snapshot();
    assert_eq!(
        saved["payload"]["kernel"]["slots"][leaf.slot()]["recipe"]["prefix_node"],
        head
    );
    assert!(!saved.to_string().contains("WORKER_RESULT"));
    (parent, leaf)
}

#[test]
fn a_recovered_worker_delegates_a_bounded_leaf_with_both_receipts() {
    let dir = Durable::new();
    let (parent, leaf) = committed_relay(&dir);
    // Neither ancestor needs to be resumed to use the committed prefix.
    let now = NOW + 300_000;
    let mut rig = Rig::new_with_config(
        vec![vec![text("FIRST_RESULT"), completed()]],
        now,
        dir.config(),
    );
    assert_eq!(rig.host.deliver(event("leaf"), now), 0);
    rig.host.resume_recovered(leaf).unwrap();
    assert_eq!(rig.host.deliver(event("leaf"), now), 1);
    rig.settle_at(now);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    let body = request_text(sent);
    for marker in ["HANDOFF_MARK", "CHILD_START", "WORKER_RESULT", "LEAF_TASK"] {
        assert_eq!(body.matches(marker).count(), 1, "{marker}");
    }
    for (call, target) in [("create", "T2"), ("delegate", "T3")] {
        let paired: Vec<_> = sent
            .input
            .iter()
            .filter(|item| item["call_id"] == call)
            .collect();
        assert_eq!(paired.len(), 2, "{call}");
        assert_eq!(paired[0]["type"], "function_call");
        assert_eq!(paired[1]["type"], "function_call_output");
        let receipt: Value = serde_json::from_str(paired[1]["output"].as_str().unwrap()).unwrap();
        assert_eq!(receipt, target);
    }
    assert_eq!(
        rig.host.kernel().state(leaf).unwrap().remaining_fires(),
        Some(1)
    );
    rig.host.checkpoint_now().unwrap();
    drop(rig);

    let now = now + 100_000;
    let mut rig = Rig::new_with_config(
        vec![
            vec![text("LAST_RESULT"), completed()],
            vec![text("COORDINATOR"), completed()],
        ],
        now,
        dir.config(),
    );
    rig.host.resume_recovered(leaf).unwrap();
    assert_eq!(
        rig.host.kernel().state(leaf).unwrap().remaining_fires(),
        Some(1)
    );
    assert_eq!(rig.host.deliver(event("leaf"), now), 1);
    rig.settle_at(now);
    assert_eq!(rig.host.deliver(event("leaf"), now + 100_000), 0);
    rig.host.resume_recovered(parent).unwrap();
    assert_eq!(rig.host.deliver(event("parent"), now + 200_000), 1);
    rig.settle_at(now + 200_000);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(request_text(&requests[0]).contains("LEAF_TASK"));
    let coordinator = request_text(&requests[1]);
    assert!(coordinator.contains("look at the screen"));
    assert!(!coordinator.contains("LEAF_TASK"));
    assert!(!coordinator.contains("WORKER_RESULT"));
    assert!(!coordinator.contains("FIRST_RESULT"));
}

#[test]
fn a_recovered_reactor_cannot_delegate_a_second_handoff() {
    let dir = Durable::new();
    let (mut rig, _, worker) = relay_worker(&dir, "reactor");
    assert_eq!(rig.host.kernel().ring(worker), Some(Ring::Reactor));
    let now = NOW + 200_000;
    let head = wait_head(&mut rig.host, worker, now);
    let point = rig.host.archive().prefix(head).unwrap();
    let refusal = point
        .items()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "delegate")
        .unwrap();
    let value: Value = serde_json::from_str(refusal["output"].as_str().unwrap()).unwrap();
    assert!(value["error"].as_str().unwrap().contains("Denied"));
    assert!(rig.host.harness().resolve("T3").is_err());
    assert_eq!(rig.host.deliver(event("leaf"), now + 100_000), 0);
    assert_eq!(rig.transport.requests().len(), 1);
}

#[test]
fn a_sleep_child_recovers_the_parent_receipt_and_its_original_deadline() {
    let dir = Durable::new();
    let mut rig = Rig::new_with_config(
        vec![vec![tg_sleep("c1", 800), text("PARENT_OUTPUT"), completed()]],
        NOW,
        dir.config(),
    );
    rig.register(0, Ring::System, model(Protocol::Functions));
    assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
    rig.settle_at(NOW);
    let child = rig.host.harness().resolve("T2").unwrap();
    rig.host.checkpoint_now().unwrap();
    assert!(!dir.snapshot().to_string().contains("PARENT_OUTPUT"));
    drop(rig);
    let mut rig = Rig::new_with_config(
        vec![vec![text("awake"), completed()]],
        NOW + 400_000,
        dir.config(),
    );
    rig.host.resume_recovered(child).unwrap();
    rig.settle_at(NOW + 799_000);
    assert!(rig.transport.requests().is_empty());
    rig.settle_at(NOW + 800_000);
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), 1);
    assert_sleep_receipt(&requests[0].input);
    assert_eq!(request_text(&requests[0]).matches("PARENT_OUTPUT").count(), 1);
    assert_eq!(
        rig.host.kernel().state(child).unwrap().status(),
        Status::Exhausted
    );
}

#[test]
fn a_recovered_child_gets_the_exact_commit_and_its_paired_receipt() {
    for anchored in [true, false] {
        let dir = Durable::new();
        let (mut rig, child, base, head) = committed_child(&dir, anchored);
        // The child belongs to a particular parent commit. A later one
        // must not replace that prefix during checkpoint or recovery.
        let later = NOW + 200_000;
        assert_eq!(rig.host.deliver(event("parent"), later), 1);
        rig.settle_at(later);
        let parent = rig.host.harness().resolve("T1").unwrap();
        assert!(rig.host.archive().head(Some(parent)).unwrap() > head);
        assert!(!dir.snapshot().to_string().contains("LATER_PARENT_MARK"));
        drop(rig);
        let saved = dir.snapshot();
        let recipe = &saved["payload"]["kernel"]["slots"][1]["recipe"];
        assert_eq!(recipe["anchor_node"], json!(base));
        assert_eq!(recipe["prefix_node"], head);
        let now = NOW + 600_000;
        let mut rig = Rig::new_with_config(vec![vec![text("CHILD_OUTPUT"), completed()]], now, dir.config());
        assert_eq!(rig.host.deliver(event("child"), now), 0);
        assert!(rig.transport.requests().is_empty());
        rig.host.resume_recovered(child).unwrap();
        assert_eq!(rig.host.deliver(event("child"), now), 1);
        rig.settle_at(now);
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), 1);
        let input = &requests[0].input;
        let text = request_text(&requests[0]);
        assert!(text.contains("CHILD_START"));
        assert_eq!(text.contains("BASE_MARK"), anchored);
        assert_eq!(text.matches("HANDOFF_MARK").count(), 1);
        assert!(!text.contains("LATER_PARENT_MARK"));
        for kind in ["function_call", "function_call_output"] {
            assert_eq!(
                input
                    .iter()
                    .filter(|item| item["type"] == kind && item["call_id"] == "create")
                    .count(),
                1
            );
        }
        let recipe = &dir.snapshot()["payload"]["kernel"]["slots"][1]["recipe"];
        assert_eq!(recipe["anchor_node"], json!(base));
        let child_head = rig.host.archive().head(Some(child)).unwrap();
        assert_ne!(child_head, head);
        assert_eq!(recipe["prefix_node"], child_head);
        assert!(!dir.snapshot().to_string().contains("CHILD_OUTPUT"));
    }
}

fn check_revoked_handoff(anchored: bool, restart: bool) {
    let dir = Durable::new();
    let (mut rig, parent, _, now) = start_handoff(dir.config(), anchored);
    rig.settle_at(now);
    let node = rig.host.archive().head(Some(parent)).unwrap();
    check_revoked_child(&dir, rig, node, now, restart);
}

fn check_revoked_child(dir: &Durable, mut rig: Rig, node: i64, now: u64, restart: bool) {
    let child = rig.host.harness().resolve("T2").unwrap();
    let ring = rig.host.kernel().ring(child).unwrap();
    let who = rig.host.archive().principal_for(child, ring).unwrap();
    // The running Host already bound the child's reads at the handoff.
    let inherited = rig.host.archive().prefix_for(&who, node).unwrap();
    assert!(
        inherited
            .items()
            .any(|item| item.to_string().contains("HANDOFF_MARK"))
    );
    // Recover from a snapshot that predates the withdrawal. The archive
    // remains current, so the old snapshot must not authorize another send.
    rig.host.checkpoint_now().unwrap();
    assert_eq!(
        dir.snapshot()["payload"]["kernel"]["slots"][child.slot()]["recipe"]["prefix_node"],
        node
    );
    let chain = rig.host.archive().chain(node).unwrap();
    assert_eq!(rig.host.archive_mut().revoke_reads_for(child), chain.len());
    let now = now + 100_000;
    if restart {
        drop(rig);
        rig = Rig::new_with_config(
            vec![vec![text("unexpected"), completed()]],
            now,
            dir.config(),
        );
        rig.host.resume_recovered(child).unwrap();
    }
    rig.host.step(now);
    assert!(matches!(
        rig.host.archive().prefix_for(&who, node),
        Err(hyperreactor_kernel::archive_host::Error::NotAuthorized)
    ));
    let before = rig.transport.requests().len();
    assert_eq!(rig.host.deliver(event("child"), now), 1);
    rig.settle_at(now);
    assert_eq!(
        rig.transport.requests().len(),
        before,
        "revoked handoff sent"
    );
    assert!(rig.events(&EventKind::RoundAborted).iter().any(|event| {
        event.trigger == Some(child)
            && event.data["reason"]
                .as_str()
                .is_some_and(|s| s.contains("history prefix is not authorized"))
    }));
}

#[test]
fn handoff_read_revocation_blocks_an_unanchored_child() {
    check_revoked_handoff(false, false);
}

#[test]
fn handoff_read_revocation_survives_restart_without_an_anchor() {
    check_revoked_handoff(false, true);
}

#[test]
fn handoff_read_revocation_still_blocks_an_anchored_child() {
    for restart in [false, true] {
        check_revoked_handoff(true, restart);
    }
}

fn bind_host_root(rig: &mut Rig, actor: Handle, text: &str) -> i64 {
    use hyperreactor_kernel::{inference, prompt::CachePoint};
    let raw = CachePoint::committed(
        vec![json!({"role": "user", "content": text})],
        vec![hyperreactor_kernel::harness::schema()],
        inference::Protocol::Functions,
    )
    .unwrap();
    assert!(rig.host.kernel_mut().retarget_prompt(actor, raw.clone()));
    let node = rig.host.archive_mut().save(None, &raw).unwrap();
    rig.host.step(NOW);
    node
}

fn check_trigger_transfer(raw_root: bool) {
    for restart in [true, false] {
        let dir = Durable::new();
        // Unlike new self, new T1 takes the existing prefix,
        // before the round issuing the command publishes its own branch.
        let command = r#"new T1 {"source":{"kind":"external","external":{"channel":"child"}},"input":{"blocks":[{"kind":"text","text":"CHILD_START"}]},"lifecycle":{"renew_mode":"auto"}}"#;
        let mut scripts = vec![
            vec![tg_line("create", command), text("LATER_PARENT"), completed()],
            vec![text("unexpected"), completed()],
        ];
        if !raw_root {
            scripts.insert(0, vec![text("HANDOFF_MARK"), completed()]);
        }
        let mut rig = Rig::new_with_config(scripts, NOW, dir.config());
        let mut config = model(Protocol::Functions);
        config.lifecycle.renew_mode = RenewMode::Auto;
        config.source.external = Some(ExternalSpec {
            channel: "parent".into(),
        });
        let parent = rig.register(0, Ring::System, config);
        let node = if raw_root {
            let node = bind_host_root(&mut rig, parent, "HANDOFF_MARK");
            assert_eq!(rig.host.archive().chain(node).unwrap(), [node]);
            node
        } else {
            assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
            rig.settle_at(NOW);
            rig.host.archive().head(Some(parent)).unwrap()
        };
        let now = NOW + 100_000;
        assert_eq!(rig.host.deliver(event("parent"), now), 1);
        rig.settle_at(now);
        assert_ne!(rig.host.archive().head(Some(parent)).unwrap(), node);
        check_revoked_child(&dir, rig, node, now, restart);
    }
}

#[test]
fn handoff_read_revocation_covers_an_existing_trigger_prefix() {
    check_trigger_transfer(false);
}

#[test]
fn handoff_read_revocation_covers_a_host_root_transferred_to_another_trigger() {
    // The host supplied it to the parent. The new child still needs Read.
    check_trigger_transfer(true);
}

fn check_async_handoff(anchored: bool) {
    let mut config = HostConfig::default();
    config.tools.enabled = false;
    let (mut rig, parent, base, now) = start_handoff(config, anchored);
    let release = pause_writer(&mut rig.host);
    rig.settle_at(now);
    let child = rig.host.harness().resolve("T2").unwrap();
    assert!(rig.host.archive().head(Some(parent)).is_none());
    let before = rig.transport.requests().len();
    let now = now + 100_000;
    assert_eq!(rig.host.deliver(event("child"), now), 1);
    rig.settle_at(now);
    // Without durable checkpoints the child need not wait for the writer.
    assert!(rig.host.archive().head(Some(parent)).is_none());
    let requests = rig.transport.requests();
    assert_eq!(requests.len(), before + 1);
    let text = request_text(&requests[before]);
    assert!(text.contains("CHILD_START") && text.contains("HANDOFF_MARK"));
    assert!(
        rig.events(&EventKind::RoundCommitted)
            .iter()
            .any(|e| e.trigger == Some(child))
    );
    // Both new tips are still pending. Publishing them may attach reads to
    // the new nodes, but cannot repeat the original grant on an ancestor.
    assert!(rig.host.archive_mut().revoke_reads_for(child) > 0);
    for after_flush in [false, true] {
        if after_flush {
            release.send(()).unwrap();
            assert!(rig.host.archive().await_writes(Duration::from_secs(5)));
        }
        let at = now + if after_flush { 200_000 } else { 100_000 };
        rig.host.step(at);
        let head = rig.host.archive().head(Some(parent));
        assert_eq!(head.is_some(), after_flush);
        if after_flush {
            assert_ne!(head, base);
        }
        let aborted = rig.events(&EventKind::RoundAborted).len();
        assert_eq!(rig.host.deliver(event("child"), at), 1);
        rig.settle_at(at);
        assert_eq!(rig.transport.requests().len(), before + 1);
        let events = rig.events(&EventKind::RoundAborted);
        assert_eq!(events.len(), aborted + 1);
        assert_eq!(events[aborted].trigger, Some(child));
        assert!(events[aborted].data["reason"].as_str().unwrap()
            .contains("history prefix is not authorized"));
    }
}

#[test]
fn handoff_read_rechecks_the_stored_ancestor_before_and_after_async_publication() {
    for anchored in [false, true] {
        check_async_handoff(anchored);
    }
}

fn check_host_root(after_commit: bool) {
    for restart in [false, true] {
        let dir = Durable::new();
        let make = || {
            let scripts = vec![
                vec![text("HOST_TURN"), completed()],
                vec![text("ok"), completed()],
            ];
            Rig::new_with_config(scripts, NOW, dir.config())
        };
        let mut rig = make();
        let mut config = model(Protocol::Functions);
        config.lifecycle.renew_mode = RenewMode::Auto;
        let actor = rig.register(0, Ring::System, config);
        // The embedding application supplied these items directly. Saving
        // the same Arc later does not turn it into an inherited archive read.
        let node = bind_host_root(&mut rig, actor, "HOST_ROOT");
        // A follow continuation of this same static actor is not a handoff.
        let node = if after_commit {
            assert_eq!(rig.host.deliver(event("raw"), NOW), 1);
            rig.settle_at(NOW);
            let head = rig.host.archive().head(Some(actor)).unwrap();
            assert_ne!(head, node);
            head
        } else {
            node
        };
        rig.host.checkpoint_now().unwrap();
        let who = rig
            .host
            .archive()
            .principal_for(actor, Ring::System)
            .unwrap();
        assert!(rig.host.archive().prefix_for(&who, node).is_ok());
        assert!(rig.host.archive_mut().revoke_reads_for(actor) > 0);
        if restart {
            drop(rig);
            rig = make();
            rig.host.resume_recovered(actor).unwrap();
        }
        let now = NOW + 100_000;
        rig.host.step(now);
        assert!(matches!(
            rig.host.archive().prefix_for(&who, node),
            Err(hyperreactor_kernel::archive_host::Error::NotAuthorized)
        ));
        let before = rig.transport.requests().len();
        assert_eq!(rig.host.deliver(event("raw"), now), 1);
        rig.settle_at(now);
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), before + 1, "restart={restart}");
        assert_eq!(requests[before].input[0]["content"], "HOST_ROOT");
        assert_eq!(
            request_text(&requests[before]).contains("HOST_TURN"),
            after_commit
        );
    }
}

#[test]
fn handoff_read_checks_leave_host_supplied_roots_usable_after_an_archive_stamp() {
    check_host_root(false);
}

#[test]
fn handoff_read_checks_preserve_the_static_actors_own_follow_history_across_restart() {
    check_host_root(true);
}

fn two_hop_handoff(
    host_config: HostConfig,
    anchored: bool,
    child_limits: &str,
) -> (Rig, Handle, Handle, Handle, Option<i64>, u64) {
    let child = format!(
        r#"new self {{"identity":{{"ring":"system"}},"source":{{"kind":"external","external":{{"channel":"child"}}}},"input":{{"blocks":[{{"kind":"text","text":"CHILD_START"}}]}},"limits":{child_limits},"lifecycle":{{"renew_mode":"auto"}}}}"#
    );
    let grandchild = r#"new self {"identity":{"ring":"system"},"source":{"kind":"external","external":{"channel":"grandchild"}},"input":{"blocks":[{"kind":"text","text":"GRANDCHILD_START"}]},"lifecycle":{"renew_mode":"auto"}}"#;
    let mut scripts = Vec::new();
    if anchored {
        scripts.push(vec![text("BASE_MARK"), completed()]);
    }
    scripts.push(vec![
        tg_line("create", &child),
        text("HANDOFF_MARK"),
        completed(),
    ]);
    scripts.push(vec![
        tg_line("delegate", grandchild),
        text("CHILD_MARK"),
        completed(),
    ]);
    let mut rig = Rig::new_with_config(scripts, NOW, host_config);
    let mut config = model(Protocol::Functions);
    config.lifecycle.renew_mode = RenewMode::Auto;
    config.source.external = Some(ExternalSpec {
        channel: "parent".into(),
    });
    let parent = rig.register(0, Ring::System, config);
    let base = anchored.then(|| {
        assert_eq!(rig.host.deliver(event("parent"), NOW), 1);
        rig.settle_at(NOW);
        let node = wait_head(&mut rig.host, parent, NOW);
        let point = rig.host.archive().prefix(node).unwrap();
        assert!(
            rig.host
                .kernel_mut()
                .retarget_prompt_from(parent, point, Some(node))
        );
        node
    });
    let now = NOW + 100_000;
    assert_eq!(rig.host.deliver(event("parent"), now), 1);
    rig.settle_at(now);
    let child_handle = rig
        .host
        .harness()
        .resolve("T2")
        .expect("parent committed the child");
    assert!(
        rig.host.harness().resolve("T3").is_err(),
        "grandchild exists before the child commits"
    );
    let child_now = now + 100_000;
    assert_eq!(rig.host.deliver(event("child"), child_now), 1);
    rig.settle_at(child_now);
    let grandchild_handle = rig
        .host
        .harness()
        .resolve("T3")
        .expect("child committed the grandchild");
    (
        rig,
        parent,
        child_handle,
        grandchild_handle,
        base,
        child_now,
    )
}

#[test]
fn durable_handoff_chain_inherits_bounds_and_preserves_exact_prefix_across_restart() {
    for anchored in [false, true] {
        let dir = Durable::new();
        let (mut rig, parent, child, grandchild, base, now) = two_hop_handoff(
            dir.config(),
            anchored,
            r#"{"max_fires":1,"expires_at_us":900000000}"#,
        );
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), if anchored { 3 } else { 2 });
        let child_request = request_text(requests.last().unwrap());
        assert!(child_request.contains("CHILD_START") && child_request.contains("HANDOFF_MARK"));
        assert_eq!(child_request.contains("BASE_MARK"), anchored);
        assert_eq!(
            rig.host.kernel().state(child).unwrap().status(),
            Status::Exhausted,
            "child delegation consumed its single bounded fire"
        );
        let grandchild_config = rig.host.kernel().config(grandchild).unwrap();
        assert_eq!(grandchild_config.limits.max_fires, Some(1));
        assert_eq!(grandchild_config.limits.expires_at_us, Some(900000000));
        let parent_head = rig.host.archive().head(Some(parent)).unwrap();
        let child_head = rig.host.archive().head(Some(child)).unwrap();
        assert_ne!(parent_head, child_head);
        rig.host.checkpoint_now().unwrap();
        let saved = dir.snapshot();
        let recipe = &saved["payload"]["kernel"]["slots"][grandchild.slot()]["recipe"];
        assert_eq!(recipe["prefix_node"], json!(child_head));
        assert_eq!(
            recipe["anchor_node"],
            saved["payload"]["kernel"]["slots"][child.slot()]["recipe"]["anchor_node"]
        );
        assert_eq!(recipe["anchor_node"], json!(base));
        drop(rig);
        let now = now + 100_000;
        let mut rig = Rig::new_with_config(
            vec![vec![text("GRANDCHILD_MARK"), completed()]],
            now,
            dir.config(),
        );
        assert_eq!(
            rig.host.kernel().state(grandchild).unwrap().status(),
            Status::Paused
        );
        assert_eq!(rig.host.deliver(event("grandchild"), now), 0);
        assert!(rig.transport.requests().is_empty());
        rig.host.resume_recovered(grandchild).unwrap();
        assert_eq!(rig.host.deliver(event("grandchild"), now), 1);
        rig.settle_at(now);
        let requests = rig.transport.requests();
        assert_eq!(requests.len(), 1);
        let input = request_text(&requests[0]);
        for marker in [
            "HANDOFF_MARK",
            "CHILD_START",
            "CHILD_MARK",
            "GRANDCHILD_START",
        ] {
            assert_eq!(
                input.lines().filter(|line| *line == marker).count(),
                1,
                "{marker} appears once in the grandchild request: {input}"
            );
        }
        assert_eq!(input.lines().any(|line| line == "BASE_MARK"), anchored);
        let state = rig.host.kernel().state(grandchild).unwrap();
        assert_eq!(state.fires(), 1);
        assert_eq!(state.status(), Status::Exhausted);
        let later = now + 100_000;
        assert_eq!(rig.host.deliver(event("grandchild"), later), 0);
        rig.host.step(later);
        assert_eq!(
            rig.transport.requests().len(),
            1,
            "an exhausted delegated agent cannot replay or create more work"
        );
    }
}

#[test]
fn handoff_chain_read_revocation_blocks_the_grandchild_across_restart() {
    for anchored in [false, true] {
        let dir = Durable::new();
        let (mut rig, parent, child, grandchild, _, now) = two_hop_handoff(
            dir.config(),
            anchored,
            r#"{"max_fires":2,"expires_at_us":900000000}"#,
        );
        let parent_head = rig.host.archive().head(Some(parent)).unwrap();
        let child_head = rig.host.archive().head(Some(child)).unwrap();
        rig.host.checkpoint_now().unwrap();
        let revoked = rig.host.archive_mut().revoke_reads_for(grandchild);
        assert!(
            revoked > 0,
            "the grandchild inherited reads need withdrawal"
        );
        drop(rig);
        let now = now + 100_000;
        let mut rig = Rig::new_with_config(
            vec![vec![text("unexpected"), completed()]],
            now,
            dir.config(),
        );
        rig.host.resume_recovered(grandchild).unwrap();
        rig.host.step(now);
        let ring = rig.host.kernel().ring(grandchild).unwrap();
        let who = rig.host.archive().principal_for(grandchild, ring).unwrap();
        for node in [parent_head, child_head] {
            assert!(matches!(
                rig.host.archive().prefix_for(&who, node),
                Err(hyperreactor_kernel::archive_host::Error::NotAuthorized)
            ));
        }
        let before = rig.transport.requests().len();
        assert_eq!(rig.host.deliver(event("grandchild"), now), 1);
        rig.settle_at(now);
        assert_eq!(
            rig.transport.requests().len(),
            before,
            "revoked delegation sent"
        );
        let aborted = rig.events(&EventKind::RoundAborted);
        assert_eq!(aborted.len(), 1);
        assert_eq!(aborted[0].trigger, Some(grandchild));
        assert!(
            aborted[0].data["reason"]
                .as_str()
                .unwrap()
                .contains("history prefix is not authorized")
        );
    }
}

#[test]
fn expired_handoff_chain_child_never_fires_or_replays_after_restart() {
    let dir = Durable::new();
    let (mut rig, _, _, grandchild, _, now) = two_hop_handoff(
        dir.config(),
        false,
        r#"{"max_fires":1,"expires_at_us":1500000}"#,
    );
    assert!(
        now < 1_500_000,
        "the delegation completed before its bound expired"
    );
    rig.host.checkpoint_now().unwrap();
    drop(rig);
    let after_expiry = 2_000_000;
    let mut rig = Rig::new_with_config(
        vec![vec![text("unexpected"), completed()]],
        after_expiry,
        dir.config(),
    );
    rig.host.step(after_expiry);
    assert_eq!(
        rig.host.kernel().state(grandchild).unwrap().status(),
        Status::Expired
    );
    assert_eq!(rig.host.deliver(event("grandchild"), after_expiry), 0);
    rig.settle_at(after_expiry);
    assert!(
        rig.transport.requests().is_empty(),
        "expired delegated agent sent a request"
    );
}
