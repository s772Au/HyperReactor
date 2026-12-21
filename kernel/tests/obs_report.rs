//! Latency report: stage restoration, missing stages, quantiles, T-L1 buckets,
//! wait attribution and drop reasons over scripted event streams.
//!
//! See `docs/PERF.md` for the definitions asserted here.

use hyperreactor_kernel::{
    Handle, Kernel, Rights,
    inference::{Effort, Protocol},
    obs::{
        EventBus, EventKind, ObsEvent,
        projection::Projection,
        report::{
            Bucket, DropSummary, EffectStatus, LatencyReport, RoundStages, Stage, WaitSource,
        },
    },
    timing::{ImageLoad, LatencyConfig},
};
use serde_json::{Value, json};

fn handles() -> (Handle, Handle) {
    let mut kernel = Kernel::new(4);
    let first = kernel.register(0, Rights::FIRE).expect("slot 0");
    let second = kernel.register(1, Rights::FIRE).expect("slot 1");
    (first, second)
}

/// A scripted stream. Sequence numbers follow the order of `push`, as the bus
/// assigns them.
#[derive(Default)]
struct Script {
    events: Vec<ObsEvent>,
}

impl Script {
    fn push(
        &mut self,
        at_us: u64,
        kind: EventKind,
        trigger: Option<Handle>,
        round: Option<u64>,
        data: Value,
    ) -> &mut Self {
        let seq = self.events.len() as u64 + 1;
        self.events.push(ObsEvent {
            seq,
            at_us,
            kind,
            trigger,
            round,
            data,
        });
        self
    }

    fn round(&mut self, id: u64, at_us: u64, trigger: Handle, target: &str) -> &mut Self {
        self.push(
            at_us,
            EventKind::RoundStarted,
            Some(trigger),
            Some(id),
            json!({ "target": target }),
        )
    }

    fn finish(&mut self, id: u64, at_us: u64, trigger: Handle) -> &mut Self {
        self.push(
            at_us,
            EventKind::RoundFinished,
            Some(trigger),
            Some(id),
            json!({ "outcome": "continued" }),
        )
    }

    fn effect(
        &mut self,
        id: u64,
        effect: u64,
        at_us: u64,
        kind: EventKind,
        trigger: Handle,
        op: &str,
    ) -> &mut Self {
        self.push(
            at_us,
            kind,
            Some(trigger),
            Some(id),
            json!({ "effect_id": effect, "op": op }),
        )
    }

    fn report(&self) -> LatencyReport {
        LatencyReport::from_events(&self.events)
    }
}

/// One LLM round that carries every stage the vocabulary can restore.
fn full_round(t: Handle) -> Script {
    let mut s = Script::default();
    s.push(
        1_000_000,
        EventKind::TriggerFired,
        Some(t),
        None,
        json!({ "next_due_us": 2_000_000 }),
    )
    .push(
        1_000_000,
        EventKind::RoundStarted,
        Some(t),
        Some(1),
        json!({
            "target": "llm",
            "model": "deepseek-flash",
            "provider": "deepseek",
            "effort": "low",
            "protocol": "functions",
            "images": 1,
            "pixels": 2_073_600
        }),
    )
    .push(
        1_010_000,
        EventKind::RoundAssembled,
        Some(t),
        Some(1),
        json!({ "blocks": 3 }),
    )
    .push(1_300_000, EventKind::RoundFirstToken, Some(t), Some(1), json!({}))
    .push(1_350_000, EventKind::RoundFirstAction, Some(t), Some(1), json!({}))
    .effect(1, 1, 1_350_000, EventKind::EffectQueued, t, "click")
    .effect(1, 1, 1_355_000, EventKind::EffectDispatched, t, "click")
    .effect(1, 1, 1_360_000, EventKind::EffectApplied, t, "click")
    .push(
        1_370_000,
        EventKind::RoundCommitted,
        Some(t),
        Some(1),
        json!({ "branch": "B7" }),
    )
    .finish(1, 1_380_000, t);
    s
}

#[test]
fn stages_are_restored_from_the_scripted_stream() {
    let (t, _) = handles();
    let report = full_round(t).report();
    assert_eq!(report.events, 10);
    assert_eq!(report.first_at_us, Some(1_000_000));
    assert_eq!(report.last_at_us, Some(1_380_000));
    assert_eq!(report.rounds.len(), 1);

    let round = report.round(1).expect("round 1");
    assert_eq!(round.trigger.as_deref(), Some("T1"));
    assert_eq!(round.target.as_deref(), Some("llm"));
    assert_eq!(round.outcome.as_deref(), Some("continued"));
    assert_eq!(round.branch.as_deref(), Some("B7"));
    assert_eq!(round.contradictions, 0);
    assert_eq!((round.first_at_us, round.last_at_us), (1_000_000, 1_380_000));

    let expected = RoundStages {
        plan_fired_us: Some(1_000_000),
        enqueued_us: None,
        request_sent_us: None,
        first_token_us: Some(1_300_000),
        first_complete_action_us: None,
        resources_held_us: Some(1_350_000),
        device_ack_us: Some(1_360_000),
        visible_change_us: None,
        committed_us: Some(1_370_000),
        finished_us: Some(1_380_000),
        started_us: Some(1_000_000),
        assembled_us: Some(1_010_000),
        program_started_us: None,
        effect_queued_us: Some(1_350_000),
        effect_dispatched_us: Some(1_355_000),
    };
    assert_eq!(round.stages, expected);
    for (stage, at_us) in [
        (Stage::PlanFired, 1_000_000),
        (Stage::FirstToken, 1_300_000),
        (Stage::ResourcesHeld, 1_350_000),
        (Stage::DeviceAck, 1_360_000),
        (Stage::Committed, 1_370_000),
        (Stage::Finished, 1_380_000),
    ] {
        assert_eq!(round.stages.get(stage), Some(at_us), "{stage:?}");
    }

    let d = &round.durations;
    assert_eq!(d.plan_to_start_us, Some(0));
    assert_eq!(d.queue_wait_us, None);
    assert_eq!(d.to_first_token_us, Some(300_000));
    assert_eq!(d.to_resources_held_us, Some(350_000));
    assert_eq!(d.to_device_ack_us, Some(360_000));
    assert_eq!(d.to_commit_us, Some(370_000));
    assert_eq!(d.span_us, Some(380_000));
    assert_eq!(d.first_effect_queue_us, Some(5_000));
    assert_eq!(d.first_device_commit_us, Some(5_000));

    assert_eq!(round.effects.len(), 1);
    let effect = &round.effects[0];
    assert_eq!(effect.effect_id, Some(1));
    assert_eq!(effect.op.as_deref(), Some("click"));
    assert_eq!(effect.status, Some(EffectStatus::Applied));
    assert_eq!(effect.device_commit_us, Some(5_000));
    assert_eq!(effect.device_settle_us, Some(5_000));

    // A round with no blockers and a first token waits on the model itself.
    assert_eq!(round.wait.source, WaitSource::Model);
    assert_eq!(round.wait.waited.model_us, Some(300_000));
    assert_eq!(round.wait.waited.device_us, Some(5_000));
    assert_eq!(round.wait.waited.admission_us, 0);
    // The effect waited 5 ms in the queue before it was dispatched.
    assert_eq!(round.wait.waited.queue_us, Some(5_000));
    assert_eq!(round.wait.waited.program_us, None);
}

#[test]
fn stages_without_an_event_stay_empty() {
    let (t, _) = handles();
    let mut s = Script::default();
    s.round(1, 2_000_000, t, "program").finish(1, 2_050_000, t);
    let report = s.report();
    let round = report.round(1).expect("round 1");

    // Only the two stages the stream carries are restored.
    assert_eq!(round.stages.started_us, Some(2_000_000));
    assert_eq!(round.stages.finished_us, Some(2_050_000));
    assert_eq!(
        round.stages.missing(),
        [
            Stage::PlanFired,
            Stage::Enqueued,
            Stage::RequestSent,
            Stage::FirstToken,
            Stage::FirstCompleteAction,
            Stage::ResourcesHeld,
            Stage::DeviceAck,
            Stage::VisibleChange,
            Stage::Committed,
        ]
    );
    assert_eq!(round.durations.span_us, Some(50_000));
    assert_eq!(round.durations.to_first_token_us, None);
    assert_eq!(round.durations.to_resources_held_us, None);
    assert_eq!(round.durations.to_device_ack_us, None);
    assert_eq!(round.wait.source, WaitSource::Unknown);

    // The three stages no event kind carries are empty in every round and are
    // named once in the report.
    assert_eq!(
        report.stages_without_event,
        [
            Stage::RequestSent,
            Stage::FirstCompleteAction,
            Stage::VisibleChange
        ]
    );
    for stage in &report.stages_without_event {
        assert!(stage.sources().is_empty(), "{stage:?}");
        assert_eq!(round.stages.get(*stage), None, "{stage:?}");
    }
    assert_eq!(Stage::ALL.len(), 10);
    assert_eq!(Stage::FirstToken.sources(), &["round.first_token"]);
    assert_eq!(
        Stage::Finished.sources(),
        &["round.finished", "round.aborted"]
    );

    let coverage: Vec<(Stage, u64)> = report
        .coverage
        .iter()
        .map(|entry| (entry.stage, entry.rounds))
        .collect();
    assert_eq!(coverage[0], (Stage::PlanFired, 0));
    assert_eq!(coverage[9], (Stage::Finished, 1));
}

#[test]
fn quantiles_use_nearest_rank_and_agree_with_the_projection() {
    let (t, _) = handles();
    let mut s = Script::default();
    // Round i: first token after i ms, device commit of i * 100 µs.
    for i in 1..=10u64 {
        let model = if i <= 5 { "A" } else { "B" };
        let start = i * 1_000_000;
        s.push(
            start,
            EventKind::RoundStarted,
            Some(t),
            Some(i),
            json!({ "target": "llm", "model": model }),
        )
        .push(
            start + i * 1_000,
            EventKind::RoundFirstToken,
            Some(t),
            Some(i),
            json!({}),
        )
        .effect(i, 1, start + 500, EventKind::EffectDispatched, t, "click")
        .effect(
            i,
            1,
            start + 500 + i * 100,
            EventKind::EffectApplied,
            t,
            "click",
        )
        .finish(i, start + 900_000, t);
    }
    let report = s.report();

    // Samples 1_000 ..= 10_000: nearest rank p50 is the 5th, p90 the 9th, p99
    // the 10th.
    let token = &report.overall.to_first_token;
    assert_eq!(token.count, 10);
    assert_eq!(token.min, Some(1_000));
    assert_eq!(token.p50, Some(5_000));
    assert_eq!(token.p90, Some(9_000));
    assert_eq!(token.p99, Some(10_000));
    assert_eq!(token.max, Some(10_000));

    // Samples 100 ..= 1_000.
    let commit = &report.overall.device_commit;
    assert_eq!(commit.count, 10);
    assert_eq!(commit.min, Some(100));
    assert_eq!(commit.p50, Some(500));
    assert_eq!(commit.p90, Some(900));
    assert_eq!(commit.p99, Some(1_000));
    assert_eq!(commit.max, Some(1_000));

    // The same stream through the T-O1 projection gives the same numbers.
    let mut projection = Projection::new();
    projection.apply_all(&s.events);
    let latency = projection.metrics().latency_us;
    assert_eq!(latency.first_token, report.overall.to_first_token);
    assert_eq!(latency.first_action, report.overall.to_resources_held);
    assert_eq!(latency.device_commit, report.overall.device_commit);

    // Buckets never share samples: A holds 1..=5 ms, B holds 6..=10 ms.
    assert_eq!(report.buckets.len(), 2);
    let a = report.bucket(&Bucket {
        model: Some("A".into()),
        ..Bucket::default()
    })
    .expect("bucket A");
    let b = report.bucket(&Bucket {
        model: Some("B".into()),
        ..Bucket::default()
    })
    .expect("bucket B");
    assert_eq!(a.rounds, 5);
    assert_eq!(b.rounds, 5);
    assert_eq!(a.stats.to_first_token.p50, Some(3_000));
    assert_eq!(a.stats.to_first_token.p90, Some(5_000));
    assert_eq!(a.stats.to_first_token.p99, Some(5_000));
    assert_eq!(b.stats.to_first_token.p50, Some(8_000));
    assert_eq!(b.stats.to_first_token.p90, Some(10_000));
    assert_eq!(b.stats.to_first_token.p99, Some(10_000));
    assert_eq!(a.stats.device_commit.p50, Some(300));
    assert_eq!(b.stats.device_commit.p50, Some(800));
    // Rounds without a route part are not mixed into a known bucket.
    assert_eq!(
        report
            .bucket(&Bucket {
                model: Some("C".into()),
                ..Bucket::default()
            })
            .map(|bucket| bucket.rounds),
        None
    );
}

#[test]
fn buckets_follow_the_t_l1_key() {
    let (t, _) = handles();
    let route = |model: &str, provider: &str, effort: &str, protocol: &str, images: Option<u64>, pixels: Option<u64>| {
        let mut data = json!({
            "target": "llm",
            "model": model,
            "provider": provider,
            "effort": effort,
            "protocol": protocol,
        });
        if let Some(images) = images {
            data["images"] = json!(images);
        }
        if let Some(pixels) = pixels {
            data["pixels"] = json!(pixels);
        }
        data
    };
    let mut s = Script::default();
    // 1: tier 0, no images. 2: tier 1, at the bound. 3: tier 2, one pixel over.
    s.push(1_000, EventKind::RoundStarted, Some(t), Some(1), route("m", "p1", "low", "functions", Some(0), Some(0)))
        .push(2_000, EventKind::RoundStarted, Some(t), Some(2), route("m", "p1", "low", "functions", Some(2), Some(4_000_000)))
        .push(3_000, EventKind::RoundStarted, Some(t), Some(3), route("m", "p1", "low", "functions", Some(2), Some(4_000_001)))
        // 4: another provider. 5: another effort. 6: another protocol.
        .push(4_000, EventKind::RoundStarted, Some(t), Some(4), route("m", "p2", "low", "functions", Some(0), Some(0)))
        .push(5_000, EventKind::RoundStarted, Some(t), Some(5), route("m", "p1", "high", "functions", Some(0), Some(0)))
        .push(6_000, EventKind::RoundStarted, Some(t), Some(6), route("m", "p1", "low", "compact", Some(0), Some(0)))
        // 7: another model. 8: no route at all. 9: an effort outside the
        // vocabulary. 10: an image count without a pixel area.
        .push(7_000, EventKind::RoundStarted, Some(t), Some(7), route("m2", "p1", "low", "functions", Some(0), Some(0)))
        .push(8_000, EventKind::RoundStarted, Some(t), Some(8), json!({ "target": "llm" }))
        .push(9_000, EventKind::RoundStarted, Some(t), Some(9), route("m", "p1", "ultra", "functions", Some(0), Some(0)))
        .push(10_000, EventKind::RoundStarted, Some(t), Some(10), route("m", "p1", "low", "functions", Some(1), None));
    let report = s.report();
    assert_eq!(report.rounds.len(), 10);
    assert_eq!(report.buckets.len(), 10);
    assert!(report.buckets.iter().all(|bucket| bucket.rounds == 1));

    let key = |model: &str, provider: &str, effort: Effort, protocol: Protocol, load: ImageLoad| {
        LatencyConfig::default().key(model, provider, effort, protocol, load)
    };
    let bucket_of = |id: u64| report.round(id).expect("round").bucket.clone();
    let b1 = bucket_of(1);
    assert_eq!(b1.image_tier.map(|tier| tier.index()), Some(0));
    assert_eq!(
        b1.timing_key(),
        Some(key("m", "p1", Effort::Low, Protocol::Functions, ImageLoad::new(0, 0)))
    );
    assert_eq!(bucket_of(2).image_tier.map(|tier| tier.index()), Some(1));
    assert_eq!(
        bucket_of(2).timing_key(),
        Some(key("m", "p1", Effort::Low, Protocol::Functions, ImageLoad::new(2, 4_000_000)))
    );
    assert_eq!(bucket_of(3).image_tier.map(|tier| tier.index()), Some(2));
    assert_eq!(
        bucket_of(3).timing_key(),
        Some(key("m", "p1", Effort::Low, Protocol::Functions, ImageLoad::new(2, 4_000_001)))
    );
    assert_eq!(
        bucket_of(4).timing_key(),
        Some(key("m", "p2", Effort::Low, Protocol::Functions, ImageLoad::new(0, 0)))
    );
    assert_eq!(
        bucket_of(5).timing_key(),
        Some(key("m", "p1", Effort::High, Protocol::Functions, ImageLoad::new(0, 0)))
    );
    assert_eq!(
        bucket_of(6).timing_key(),
        Some(key("m", "p1", Effort::Low, Protocol::Compact, ImageLoad::new(0, 0)))
    );
    assert_eq!(
        bucket_of(7).timing_key(),
        Some(key("m2", "p1", Effort::Low, Protocol::Functions, ImageLoad::new(0, 0)))
    );

    // A missing or unreadable part is never guessed.
    assert_eq!(bucket_of(8), Bucket::default());
    assert_eq!(bucket_of(8).timing_key(), None);
    assert_eq!(bucket_of(9).effort, None);
    assert_eq!(bucket_of(9).timing_key(), None);
    assert_eq!(bucket_of(10).image_tier, None);
    assert_eq!(bucket_of(10).timing_key(), None);
    assert_eq!(report.round(10).expect("round 10").image_load, None);

    // The bucket with no known part sorts first; the rest follow the key.
    assert_eq!(report.buckets[0].bucket, Bucket::default());
    assert_eq!(report.buckets[1].bucket, bucket_of(9));
    assert_eq!(report.buckets[2].bucket, bucket_of(10));
    assert_eq!(report.buckets[3].bucket, bucket_of(1));
    assert_eq!(report.buckets[9].bucket, bucket_of(4));
}

#[test]
fn wait_source_is_attributed_from_the_events() {
    let (t, _) = handles();
    let mut s = Script::default();

    // 1: the budget made the round wait.
    s.round(1, 0, t, "llm")
        .push(
            10,
            EventKind::AdmissionWait,
            Some(t),
            Some(1),
            json!({ "reason": "rpm", "waited_us": 40_000 }),
        )
        .finish(1, 50_000, t);
    // 2: the budget refused the round.
    s.round(2, 0, t, "llm")
        .push(
            5,
            EventKind::AdmissionDenied,
            Some(t),
            Some(2),
            json!({ "reason": "rpm" }),
        );
    // 3: the lane was full once, then the round waited in the queue.
    s.round(3, 0, t, "program")
        .push(
            100,
            EventKind::ProgramEnqueued,
            Some(t),
            Some(3),
            json!({ "program": 7, "function": "f", "queued": false, "reason": "the lane is full" }),
        )
        .push(
            150,
            EventKind::ProgramEnqueued,
            Some(t),
            Some(3),
            json!({ "program": 7, "function": "f" }),
        )
        .push(
            250,
            EventKind::ProgramStarted,
            Some(t),
            Some(3),
            json!({ "program": 7, "function": "f" }),
        )
        .finish(3, 300, t);
    // 4: the device refused the effect after 50 µs.
    s.round(4, 0, t, "program")
        .effect(4, 1, 10, EventKind::EffectQueued, t, "click")
        .effect(4, 1, 20, EventKind::EffectDispatched, t, "click")
        .push(
            70,
            EventKind::EffectRejected,
            Some(t),
            Some(4),
            json!({ "effect_id": 1, "op": "click", "reason": "device busy" }),
        )
        .finish(4, 80, t);
    // 5: a program with no effects is its own wait.
    s.round(5, 0, t, "program")
        .push(
            0,
            EventKind::ProgramEnqueued,
            Some(t),
            Some(5),
            json!({ "program": 7, "function": "f" }),
        )
        .push(
            0,
            EventKind::ProgramStarted,
            Some(t),
            Some(5),
            json!({ "program": 7, "function": "f" }),
        )
        .finish(5, 1_000, t);
    // 6: a model round with nothing else visible.
    s.round(6, 0, t, "llm")
        .push(300_000, EventKind::RoundFirstToken, Some(t), Some(6), json!({}))
        .finish(6, 310_000, t);
    // 7: aborted without any other evidence.
    s.round(7, 0, t, "llm").push(
        5,
        EventKind::RoundAborted,
        Some(t),
        Some(7),
        json!({ "reason": "no model round executor is installed" }),
    );
    // 8: the model took 300 ms, the budget 10 ms. 9: the budget took 500 ms.
    s.round(8, 0, t, "llm")
        .push(
            1,
            EventKind::AdmissionWait,
            Some(t),
            Some(8),
            json!({ "reason": "rpm", "waited_us": 10_000 }),
        )
        .push(300_000, EventKind::RoundFirstToken, Some(t), Some(8), json!({}))
        .finish(8, 310_000, t);
    s.round(9, 0, t, "llm")
        .push(
            1,
            EventKind::AdmissionWait,
            Some(t),
            Some(9),
            json!({ "reason": "rpm", "waited_us": 500_000 }),
        )
        .push(300_000, EventKind::RoundFirstToken, Some(t), Some(9), json!({}))
        .finish(9, 310_000, t);
    // 10: the device took 480 µs of a 510 µs program round.
    s.round(10, 0, t, "program")
        .push(
            0,
            EventKind::ProgramStarted,
            Some(t),
            Some(10),
            json!({ "program": 7, "function": "f" }),
        )
        .effect(10, 1, 10, EventKind::EffectQueued, t, "click")
        .effect(10, 1, 20, EventKind::EffectDispatched, t, "click")
        .effect(10, 1, 500, EventKind::EffectApplied, t, "click")
        .finish(10, 510, t);
    // 11: a cancelled program with nothing measured.
    s.round(11, 0, t, "program").push(
        5,
        EventKind::ProgramCancelled,
        Some(t),
        Some(11),
        json!({ "program": 7, "function": "f", "reason": "revoked" }),
    );
    // 12: two kinds of evidence, neither measured: the earlier source wins.
    s.round(12, 0, t, "program")
        .push(
            5,
            EventKind::AdmissionDenied,
            Some(t),
            Some(12),
            json!({ "reason": "rpm" }),
        )
        .push(
            6,
            EventKind::EffectRejected,
            Some(t),
            Some(12),
            json!({ "effect_id": 1, "op": "click", "reason": "estop" }),
        );
    // 13: an uncertain effect is the device's.
    s.round(13, 0, t, "program")
        .effect(13, 1, 10, EventKind::EffectDispatched, t, "click")
        .push(
            40,
            EventKind::EffectUncertain,
            Some(t),
            Some(13),
            json!({ "effect_id": 1, "op": "click", "reason": "device closed before a receipt" }),
        );

    let report = s.report();
    let source = |id: u64| report.round(id).expect("round").wait.source;
    assert_eq!(source(1), WaitSource::Admission);
    assert_eq!(source(2), WaitSource::Admission);
    assert_eq!(source(3), WaitSource::Queue);
    assert_eq!(source(4), WaitSource::Device);
    assert_eq!(source(5), WaitSource::Program);
    assert_eq!(source(6), WaitSource::Model);
    assert_eq!(source(7), WaitSource::Unknown);
    assert_eq!(source(8), WaitSource::Model);
    assert_eq!(source(9), WaitSource::Admission);
    assert_eq!(source(10), WaitSource::Device);
    assert_eq!(source(11), WaitSource::Program);
    assert_eq!(source(12), WaitSource::Admission);
    assert_eq!(source(13), WaitSource::Device);

    let wait = |id: u64| report.round(id).expect("round").wait.clone();
    assert_eq!(wait(1).waited.admission_us, 40_000);
    assert_eq!(wait(1).admission_waits, 1);
    assert_eq!(wait(2).waited.admission_us, 0);
    assert_eq!(wait(2).admission_denied, 1);
    // The refused enqueue is not an enqueue: the round entered the queue at 150.
    let round3 = report.round(3).expect("round 3");
    assert_eq!(round3.stages.enqueued_us, Some(150));
    assert_eq!(round3.stages.program_started_us, Some(250));
    assert_eq!(round3.durations.queue_wait_us, Some(100));
    assert_eq!(wait(3).queue_retries, 1);
    assert_eq!(wait(3).waited.queue_us, Some(100));
    assert_eq!(wait(3).waited.program_us, Some(50));
    assert_eq!(wait(4).device_rejected, 1);
    assert_eq!(wait(4).waited.device_us, Some(50));
    assert_eq!(wait(5).waited.program_us, Some(1_000));
    assert_eq!(wait(6).waited.model_us, Some(300_000));
    // The admission wait inside the model window is not model time.
    assert_eq!(wait(8).waited.admission_us, 10_000);
    assert_eq!(wait(8).waited.model_us, Some(290_000));
    assert_eq!(wait(9).waited.admission_us, 500_000);
    assert_eq!(wait(9).waited.model_us, Some(0));
    assert_eq!(wait(7).waited.admission_us, 0);
    assert_eq!(wait(7).waited.queue_us, None);
    assert_eq!(wait(7).waited.device_us, None);
    assert_eq!(wait(7).waited.program_us, None);
    assert_eq!(wait(7).waited.model_us, None);
    let round10 = wait(10);
    assert_eq!(round10.waited.queue_us, Some(10));
    assert_eq!(round10.waited.device_us, Some(480));
    assert_eq!(round10.waited.program_us, Some(20));
    assert_eq!(wait(11).program_cancelled, 1);
    assert_eq!(wait(13).device_uncertain, 1);

    assert_eq!(report.wait_sources.admission, 4);
    assert_eq!(report.wait_sources.queue, 1);
    assert_eq!(report.wait_sources.device, 3);
    assert_eq!(report.wait_sources.program, 2);
    assert_eq!(report.wait_sources.model, 2);
    assert_eq!(report.wait_sources.unknown, 1);
    assert_eq!(report.waited_us.admission_us, 550_000);
    assert_eq!(report.waited_us.model_us, 590_000);
    assert_eq!(report.waited_us.device_us, 560);
    assert_eq!(report.waited_us.queue_us, 120);
    assert_eq!(report.waited_us.program_us, 1_070);
}

#[test]
fn drop_reasons_are_summarized() {
    let (t, _) = handles();
    let mut s = Script::default();
    s.push(1, EventKind::FrameMissing, None, None, json!({ "feed": "screen", "count": 2 }))
        .push(2, EventKind::FrameDropped, None, None, json!({ "feed": "screen", "count": 3, "reason": "budget" }))
        .push(3, EventKind::FrameDropped, None, None, json!({ "feed": "screen", "reason": "capacity" }))
        .push(4, EventKind::FrameDropped, None, None, json!({ "feed": "screen", "reason": "scene changed" }))
        .push(5, EventKind::FrameDropped, None, None, json!({ "feed": "screen" }))
        .push(
            6,
            EventKind::EffectRejected,
            Some(t),
            Some(1),
            json!({ "effect_id": 1, "op": "click", "reason": "planned on another URL", "rule": "S15", "rule_name": "stale_scene" }),
        )
        .push(
            7,
            EventKind::EffectRejected,
            Some(t),
            Some(1),
            json!({ "effect_id": 2, "op": "click", "reason": "the scene observation is too old" }),
        )
        .push(
            8,
            EventKind::EffectRejected,
            Some(t),
            Some(1),
            json!({ "effect_id": 3, "op": "click", "reason": "URL scheme is outside the allowed list", "rule": "S01", "rule_name": "url_scheme" }),
        )
        .push(
            9,
            EventKind::EffectRejected,
            Some(t),
            Some(1),
            json!({ "effect_id": 4, "op": "click", "reason": "element metadata names another object", "rule": "S20", "rule_name": "target_identity" }),
        )
        .push(
            10,
            EventKind::EffectRejected,
            Some(t),
            Some(1),
            json!({ "effect_id": 5, "op": "click", "reason": "the device bridge is saturated" }),
        )
        .push(
            11,
            EventKind::EffectUncertain,
            Some(t),
            Some(1),
            json!({ "effect_id": 6, "op": "click", "reason": "device closed before a receipt" }),
        )
        .push(12, EventKind::RoundAborted, Some(t), Some(1), json!({ "reason": "cancelled" }))
        .push(
            13,
            EventKind::ProgramCancelled,
            Some(t),
            Some(1),
            json!({ "program": 7, "function": "f", "reason": "dropped from the lane" }),
        )
        .push(14, EventKind::AdmissionDenied, Some(t), Some(1), json!({ "reason": "rpm" }));

    let drops = s.report().drops;
    assert_eq!(drops.frame_missing, 2);
    assert_eq!(drops.stale, 2);
    assert_eq!(drops.guard_veto, 2);
    assert_eq!(drops.budget_degraded, 5);
    assert_eq!(drops.other, 6);
    assert_eq!(
        drops.reasons.get("frame.dropped budget"),
        Some(&1),
        "{:?}",
        drops.reasons
    );
    assert_eq!(drops.reasons.get("frame.dropped (none)"), Some(&1));
    assert_eq!(drops.reasons.get("round.aborted cancelled"), Some(&1));
    assert_eq!(drops.reasons.get("effect.rejected estop"), None);
    // Every drop event is listed once, so the map sums to the event count.
    assert_eq!(drops.reasons.values().sum::<u64>(), 14);

    // The frame counters of the projection agree on the frame events.
    let mut projection = Projection::new();
    projection.apply_all(&s.events);
    let frames = projection.summary().frames;
    assert_eq!(frames.missing, drops.frame_missing);
    // Four frame.dropped events: 3 + 1 + 1 + 1 frames.
    assert_eq!(frames.dropped, 6);
}

#[test]
fn empty_stream_yields_an_empty_report() {
    let report = LatencyReport::from_events(&[]);
    assert_eq!(report, LatencyReport::default());
    assert_eq!(report.events, 0);
    assert_eq!(report.first_at_us, None);
    assert_eq!(report.last_at_us, None);
    assert!(report.rounds.is_empty());
    assert!(report.buckets.is_empty());
    assert_eq!(report.overall, Default::default());
    assert_eq!(report.overall.to_first_token.count, 0);
    assert_eq!(report.overall.to_first_token.p50, None);
    assert_eq!(report.overall.device_commit.p99, None);
    assert_eq!(report.drops, DropSummary::default());
    assert_eq!(report.wait_sources, Default::default());
    assert_eq!(report.effects_without_round, 0);
    assert_eq!(report.coverage.len(), Stage::ALL.len());
    assert!(report.coverage.iter().all(|entry| entry.rounds == 0));
    assert_eq!(report.stages_without_event.len(), 3);
    assert_eq!(report.round(1), None);
}

#[test]
fn out_of_order_events_give_the_same_report() {
    let (t, t2) = handles();
    let mut s = full_round(t);
    // A second round of the same trigger and a program round of another one.
    s.push(2_000_000, EventKind::TriggerFired, Some(t), None, json!({}))
        .round(2, 2_000_000, t, "llm")
        .push(2_100_000, EventKind::RoundFirstToken, Some(t), Some(2), json!({}))
        .finish(2, 2_200_000, t)
        .push(3_000_000, EventKind::TriggerFired, Some(t2), None, json!({}))
        .round(3, 3_000_000, t2, "program")
        .push(
            3_000_000,
            EventKind::ProgramEnqueued,
            Some(t2),
            Some(3),
            json!({ "program": 7, "function": "f", "queued": false, "reason": "the lane is full" }),
        )
        .push(
            3_050_000,
            EventKind::ProgramEnqueued,
            Some(t2),
            Some(3),
            json!({ "program": 7, "function": "f" }),
        )
        .push(
            3_100_000,
            EventKind::ProgramStarted,
            Some(t2),
            Some(3),
            json!({ "program": 7, "function": "f" }),
        )
        .effect(3, 1, 3_110_000, EventKind::EffectQueued, t2, "click")
        .effect(3, 1, 3_120_000, EventKind::EffectDispatched, t2, "click")
        .effect(3, 1, 3_180_000, EventKind::EffectApplied, t2, "click")
        .finish(3, 3_200_000, t2);
    let ordered = s.report();
    assert_eq!(ordered.rounds.len(), 3);
    assert_eq!(
        ordered
            .rounds
            .iter()
            .map(|round| round.round)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );

    // Reversed, and interleaved by a fixed stride.
    let mut reversed = s.events.clone();
    reversed.reverse();
    assert_eq!(LatencyReport::from_events(&reversed), ordered);

    let stride = 7;
    let mut interleaved: Vec<ObsEvent> = (0..stride)
        .flat_map(|offset| s.events.iter().skip(offset).step_by(stride).cloned())
        .collect();
    assert_eq!(interleaved.len(), s.events.len());
    assert_eq!(LatencyReport::from_events(&interleaved), ordered);

    // Events that never passed through a bus carry no sequence number: host
    // time alone still orders them.
    for event in &mut interleaved {
        event.seq = 0;
    }
    let mut unsequenced = interleaved.clone();
    unsequenced.reverse();
    assert_eq!(LatencyReport::from_events(&interleaved), ordered);
    assert_eq!(LatencyReport::from_events(&unsequenced), ordered);

    // A stage event that arrives before the start of its round is still the
    // same stage.
    let round3 = ordered.round(3).expect("round 3");
    assert_eq!(round3.stages.plan_fired_us, Some(3_000_000));
    assert_eq!(round3.stages.enqueued_us, Some(3_050_000));
    assert_eq!(round3.durations.queue_wait_us, Some(50_000));
}

#[test]
fn several_effects_in_one_round_keep_their_own_timings() {
    let (t, _) = handles();
    let mut s = Script::default();
    s.round(1, 0, t, "program")
        .push(
            0,
            EventKind::ProgramEnqueued,
            Some(t),
            Some(1),
            json!({ "program": 7, "function": "f" }),
        )
        .push(
            10,
            EventKind::ProgramStarted,
            Some(t),
            Some(1),
            json!({ "program": 7, "function": "f" }),
        )
        .effect(1, 1, 20, EventKind::EffectQueued, t, "click")
        .effect(1, 1, 30, EventKind::EffectDispatched, t, "click")
        .effect(1, 1, 50, EventKind::EffectApplied, t, "click")
        .effect(1, 2, 40, EventKind::EffectQueued, t, "fill")
        .effect(1, 2, 45, EventKind::EffectDispatched, t, "fill")
        .effect(1, 2, 100, EventKind::EffectApplied, t, "fill")
        // An effect event without an id is never merged with another effect.
        .push(
            60,
            EventKind::EffectQueued,
            Some(t),
            Some(1),
            json!({ "op": "program" }),
        )
        .push(
            105,
            EventKind::EffectRejected,
            Some(t),
            Some(1),
            json!({ "effect_id": 2, "op": "fill", "reason": "stale" }),
        )
        .finish(1, 110, t);

    let report = s.report();
    let round = report.round(1).expect("round 1");
    assert_eq!(round.effects.len(), 3);

    // The round's stage marks are the earliest of its effects.
    assert_eq!(round.stages.effect_queued_us, Some(20));
    assert_eq!(round.stages.effect_dispatched_us, Some(30));
    assert_eq!(round.stages.device_ack_us, Some(50));
    assert_eq!(round.durations.first_effect_queue_us, Some(10));
    assert_eq!(round.durations.first_device_commit_us, Some(20));

    let first = &round.effects[0];
    assert_eq!(first.effect_id, Some(1));
    assert_eq!(first.op.as_deref(), Some("click"));
    assert_eq!(first.status, Some(EffectStatus::Applied));
    assert_eq!(first.device_commit_us, Some(20));

    // The later rejection is the last state of effect 2: it is not a commit.
    let second = &round.effects[1];
    assert_eq!(second.effect_id, Some(2));
    assert_eq!(second.status, Some(EffectStatus::Rejected));
    assert_eq!(second.reason.as_deref(), Some("stale"));
    assert_eq!(second.settled_us, Some(105));
    assert_eq!(second.device_commit_us, None);
    assert_eq!(second.device_settle_us, Some(60));

    let anonymous = &round.effects[2];
    assert_eq!(anonymous.effect_id, None);
    assert_eq!(anonymous.status, Some(EffectStatus::Queued));
    assert_eq!(anonymous.device_settle_us, None);

    // Only the applied effect is a device commit sample.
    let commit = &report.overall.device_commit;
    assert_eq!(commit.count, 1);
    assert_eq!(commit.p50, Some(20));

    // Program queue 10, effect queue 10 + 5, device 20 + 60, program 100 - 95.
    assert_eq!(round.wait.waited.queue_us, Some(25));
    assert_eq!(round.wait.waited.device_us, Some(80));
    assert_eq!(round.wait.waited.program_us, Some(5));
    assert_eq!(round.wait.source, WaitSource::Device);
}

#[test]
fn a_fire_is_taken_by_one_round_only() {
    let (t, t2) = handles();
    let mut s = Script::default();
    let fire = |s: &mut Script, at_us: u64, trigger: Handle, round: Option<u64>| {
        s.push(at_us, EventKind::TriggerFired, Some(trigger), round, json!({}));
    };
    // Two fires, two rounds.
    fire(&mut s, 100, t, None);
    s.round(1, 100, t, "llm").finish(1, 150, t);
    fire(&mut s, 200, t, None);
    s.round(2, 200, t, "llm").finish(2, 250, t);
    // A third round with no fire of its own in the snapshot.
    s.round(3, 300, t, "llm").finish(3, 350, t);
    // A fire that names its round, emitted before the round starts.
    fire(&mut s, 400, t, Some(4));
    s.round(4, 410, t, "llm").finish(4, 450, t);
    // A round of a trigger that never fired in the snapshot.
    s.round(5, 500, t2, "llm").finish(5, 550, t2);
    // A fire of its own, later than the first round of this trigger.
    fire(&mut s, 600, t, None);
    s.round(6, 610, t, "llm").finish(6, 650, t);
    // The nearest fire names another round: this round gets nothing.
    fire(&mut s, 700, t, Some(8));
    s.round(7, 750, t, "llm").finish(7, 760, t);
    s.round(8, 760, t, "llm").finish(8, 770, t);

    let report = s.report();
    let fired = |id: u64| report.round(id).expect("round").stages.plan_fired_us;
    assert_eq!(fired(1), Some(100));
    assert_eq!(fired(2), Some(200));
    assert_eq!(fired(3), None);
    assert_eq!(fired(4), Some(400));
    assert_eq!(fired(5), None);
    assert_eq!(fired(6), Some(600));
    assert_eq!(fired(7), None);
    assert_eq!(fired(8), Some(700));

    let coverage = |stage: Stage| {
        report
            .coverage
            .iter()
            .find(|entry| entry.stage == stage)
            .map(|entry| entry.rounds)
    };
    assert_eq!(coverage(Stage::PlanFired), Some(5));
    // Every fire here could be told apart.
    assert_eq!(report.plan_fired_unknown, 0);
    assert!(report.rounds.iter().all(|round| !round.plan_fired_unknown));
}

#[test]
fn a_fire_that_cannot_be_told_apart_is_unknown() {
    let (t, _) = handles();
    let fire = |s: &mut Script, at_us: u64| {
        s.push(at_us, EventKind::TriggerFired, Some(t), None, json!({}));
    };

    // Round 1 lost its `round.started`. Only a later fire of the same trigger
    // is left, and the round that fire belongs to is not in the snapshot. The
    // nearest fire is not the round's fire: nothing is inferred.
    let mut s = Script::default();
    fire(&mut s, 200);
    s.push(250, EventKind::RoundFirstToken, Some(t), Some(1), json!({}))
        .finish(1, 300, t);
    let report = s.report();
    let round = report.round(1).expect("round 1");
    assert_eq!(round.stages.plan_fired_us, None);
    assert!(round.plan_fired_unknown);
    assert_eq!(report.plan_fired_unknown, 1);

    // The same with the round's own fire still in the snapshot: two fires
    // before the round's first event, and no start to bound them.
    let mut s = Script::default();
    fire(&mut s, 100);
    fire(&mut s, 200);
    s.push(250, EventKind::RoundFirstToken, Some(t), Some(1), json!({}))
        .finish(1, 300, t);
    let report = s.report();
    let round = report.round(1).expect("round 1");
    assert_eq!(round.stages.plan_fired_us, None);
    assert!(round.plan_fired_unknown);
    assert_eq!(report.plan_fired_unknown, 1);

    // A round without `round.started` and without any fire before it has
    // nothing to associate: absent, not unknown.
    let mut s = Script::default();
    fire(&mut s, 400);
    s.push(250, EventKind::RoundFirstToken, Some(t), Some(1), json!({}))
        .finish(1, 300, t);
    let report = s.report();
    let round = report.round(1).expect("round 1");
    assert_eq!(round.stages.plan_fired_us, None);
    assert!(!round.plan_fired_unknown);
    assert_eq!(report.plan_fired_unknown, 0);
}

#[test]
fn several_candidate_fires_for_one_start_are_unknown() {
    let (t, _) = handles();
    let fire = |s: &mut Script, at_us: u64| {
        s.push(at_us, EventKind::TriggerFired, Some(t), None, json!({}));
    };

    // Round 2 starts, but the fire of round 1 is still in front of it and
    // round 1 lost its start: two candidates in round 2's window.
    let mut s = Script::default();
    fire(&mut s, 100);
    s.push(150, EventKind::RoundFirstToken, Some(t), Some(1), json!({}));
    fire(&mut s, 200);
    s.round(2, 200, t, "llm").finish(2, 250, t);
    let report = s.report();
    assert_eq!(report.round(1).expect("round 1").stages.plan_fired_us, None);
    assert!(report.round(1).expect("round 1").plan_fired_unknown);
    assert_eq!(report.round(2).expect("round 2").stages.plan_fired_us, None);
    assert!(report.round(2).expect("round 2").plan_fired_unknown);
    assert_eq!(report.plan_fired_unknown, 2);

    // A producer that does not pair a fire with a start: two fires before
    // one start. Neither is preferred.
    let mut s = Script::default();
    fire(&mut s, 100);
    fire(&mut s, 150);
    s.round(1, 200, t, "llm").finish(1, 250, t);
    let report = s.report();
    let round = report.round(1).expect("round 1");
    assert_eq!(round.stages.plan_fired_us, None);
    assert!(round.plan_fired_unknown);
    assert_eq!(report.plan_fired_unknown, 1);

    // One candidate in the window is still inferred, and a fire of another
    // round that names its round is not a candidate.
    let mut s = Script::default();
    fire(&mut s, 100);
    s.round(1, 100, t, "llm").finish(1, 150, t);
    s.push(180, EventKind::TriggerFired, Some(t), Some(9), json!({}));
    fire(&mut s, 200);
    s.round(2, 200, t, "llm").finish(2, 250, t);
    let report = s.report();
    assert_eq!(report.round(1).expect("round 1").stages.plan_fired_us, Some(100));
    assert_eq!(report.round(2).expect("round 2").stages.plan_fired_us, Some(200));
    assert_eq!(report.plan_fired_unknown, 0);
}

#[test]
fn buckets_group_by_the_t_l1_image_tier() {
    let (t, _) = handles();
    let route = |images: u64, pixels: u64| {
        json!({
            "target": "llm",
            "model": "m",
            "provider": "p",
            "effort": "low",
            "protocol": "functions",
            "images": images,
            "pixels": pixels
        })
    };
    let mut s = Script::default();
    // Three different raw loads, all in tier 1; two in tier 2; one in tier 0.
    s.push(1_000, EventKind::RoundStarted, Some(t), Some(1), route(1, 2_073_600))
        .push(2_000, EventKind::RoundStarted, Some(t), Some(2), route(2, 4_000_000))
        .push(3_000, EventKind::RoundStarted, Some(t), Some(3), route(1, 1))
        .push(4_000, EventKind::RoundStarted, Some(t), Some(4), route(2, 4_000_001))
        .push(5_000, EventKind::RoundStarted, Some(t), Some(5), route(3, 100))
        .push(6_000, EventKind::RoundStarted, Some(t), Some(6), route(0, 0));
    let report = s.report();
    assert_eq!(report.buckets.len(), 3);

    let key = |load: ImageLoad| {
        LatencyConfig::default().key("m", "p", Effort::Low, Protocol::Functions, load)
    };
    let tier = |index: usize| {
        Bucket {
            provider: Some("p".into()),
            model: Some("m".into()),
            effort: Some(Effort::Low),
            protocol: Some(Protocol::Functions),
            image_tier: Some(LatencyConfig::default().image_tiers.tier(match index {
                0 => ImageLoad::new(0, 0),
                1 => ImageLoad::new(2, 4_000_000),
                _ => ImageLoad::new(2, 4_000_001),
            })),
        }
    };
    let tier0 = report.bucket(&tier(0)).expect("tier 0");
    let tier1 = report.bucket(&tier(1)).expect("tier 1");
    let tier2 = report.bucket(&tier(2)).expect("tier 2");
    assert_eq!((tier0.rounds, tier1.rounds, tier2.rounds), (1, 3, 2));

    // The key is the T-L1 key of the tier, whatever raw load the round had.
    assert_eq!(tier1.bucket.timing_key(), Some(key(ImageLoad::new(1, 2_073_600))));
    assert_eq!(tier1.bucket.timing_key(), Some(key(ImageLoad::new(2, 4_000_000))));
    assert_eq!(tier1.bucket.timing_key(), Some(key(ImageLoad::new(1, 1))));
    assert_eq!(tier2.bucket.timing_key(), Some(key(ImageLoad::new(3, 100))));
    assert_eq!(tier0.bucket.timing_key(), Some(key(ImageLoad::new(0, 0))));

    // The raw load stays on the round, for the record.
    let loads: Vec<_> = report
        .rounds
        .iter()
        .map(|round| round.image_load.map(|load| (load.images, load.pixels)))
        .collect();
    assert_eq!(
        loads,
        [
            Some((1, 2_073_600)),
            Some((2, 4_000_000)),
            Some((1, 1)),
            Some((2, 4_000_001)),
            Some((3, 100)),
            Some((0, 0)),
        ]
    );
}

#[test]
fn admission_wait_inside_a_window_is_not_model_or_program_time() {
    let (t, _) = handles();
    let mut s = Script::default();
    // 1: 40 ms of the 100 ms before the first token was admission.
    s.round(1, 0, t, "llm")
        .push(
            100,
            EventKind::AdmissionWait,
            Some(t),
            Some(1),
            json!({ "reason": "rpm", "waited_us": 40_000 }),
        )
        .push(100_000, EventKind::RoundFirstToken, Some(t), Some(1), json!({}))
        .finish(1, 110_000, t);
    // 2: 90 ms of it: the main wait is admission.
    s.round(2, 0, t, "llm")
        .push(
            100,
            EventKind::AdmissionWait,
            Some(t),
            Some(2),
            json!({ "reason": "rpm", "waited_us": 90_000 }),
        )
        .push(100_000, EventKind::RoundFirstToken, Some(t), Some(2), json!({}))
        .finish(2, 110_000, t);
    // 3: the wait was reported before the round started: outside the window.
    s.push(
        10_000,
        EventKind::AdmissionWait,
        Some(t),
        Some(3),
        json!({ "reason": "rpm", "waited_us": 40_000 }),
    )
    .round(3, 50_000, t, "llm")
    .push(100_000, EventKind::RoundFirstToken, Some(t), Some(3), json!({}))
    .finish(3, 110_000, t);
    // 4: the wait was reported after the first token: outside the window.
    s.round(4, 0, t, "llm")
        .push(50_000, EventKind::RoundFirstToken, Some(t), Some(4), json!({}))
        .push(
            60_000,
            EventKind::AdmissionWait,
            Some(t),
            Some(4),
            json!({ "reason": "rpm", "waited_us": 20_000 }),
        )
        .finish(4, 70_000, t);
    // 5: a program round: the wait inside the program window is not program time.
    s.round(5, 0, t, "program")
        .push(
            0,
            EventKind::ProgramStarted,
            Some(t),
            Some(5),
            json!({ "program": 7, "function": "f" }),
        )
        .push(
            10,
            EventKind::AdmissionWait,
            Some(t),
            Some(5),
            json!({ "reason": "rpm", "waited_us": 30_000 }),
        )
        .finish(5, 100_000, t);

    let report = s.report();
    let waited = |id: u64| report.round(id).expect("round").wait.clone();
    assert_eq!(waited(1).waited.admission_us, 40_000);
    assert_eq!(waited(1).waited.model_us, Some(60_000));
    assert_eq!(waited(1).source, WaitSource::Model);
    assert_eq!(waited(2).waited.admission_us, 90_000);
    assert_eq!(waited(2).waited.model_us, Some(10_000));
    assert_eq!(waited(2).source, WaitSource::Admission);
    assert_eq!(waited(3).waited.admission_us, 40_000);
    assert_eq!(waited(3).waited.model_us, Some(50_000));
    assert_eq!(waited(3).source, WaitSource::Model);
    assert_eq!(waited(4).waited.admission_us, 20_000);
    assert_eq!(waited(4).waited.model_us, Some(50_000));
    assert_eq!(waited(5).waited.admission_us, 30_000);
    assert_eq!(waited(5).waited.program_us, Some(70_000));
    assert_eq!(waited(5).source, WaitSource::Program);
    // The time to first token is the whole window, admission included.
    assert_eq!(
        report.round(1).expect("round 1").durations.to_first_token_us,
        Some(100_000)
    );
    assert_eq!(report.waited_us.admission_us, 220_000);
    assert_eq!(report.waited_us.model_us, 170_000);
    assert_eq!(report.waited_us.program_us, 70_000);
}

#[test]
fn effects_and_waits_without_a_round_are_counted_not_attributed() {
    let (t, _) = handles();
    let mut s = Script::default();
    s.push(10, EventKind::EffectDispatched, Some(t), None, json!({ "effect_id": 1, "op": "click" }))
        .push(30, EventKind::EffectApplied, Some(t), None, json!({ "effect_id": 1, "op": "click" }))
        .push(40, EventKind::EffectQueued, Some(t), None, json!({ "effect_id": 2, "op": "fill" }))
        .push(
            50,
            EventKind::AdmissionWait,
            Some(t),
            None,
            json!({ "reason": "rpm", "waited_ms": 3 }),
        );
    let report = s.report();
    assert!(report.rounds.is_empty());
    assert!(report.buckets.is_empty());
    assert_eq!(report.effects_without_round, 3);
    assert_eq!(report.admission_waits_without_round, 1);
    assert_eq!(report.admission_waited_us_without_round, 3_000);
    // No round, no merging: the two events that carry `effect_id` 1 are two
    // entries, as in the projection, so neither has a dispatch and a settle.
    assert_eq!(report.unassigned_effects.len(), 3);
    let ids: Vec<_> = report
        .unassigned_effects
        .iter()
        .map(|effect| effect.effect_id)
        .collect();
    assert_eq!(ids, [Some(1), Some(1), Some(2)]);
    assert_eq!(
        report.unassigned_effects[0].status,
        Some(EffectStatus::Dispatched)
    );
    assert_eq!(report.unassigned_effects[0].dispatched_us, Some(10));
    assert_eq!(report.unassigned_effects[0].settled_us, None);
    assert_eq!(
        report.unassigned_effects[1].status,
        Some(EffectStatus::Applied)
    );
    assert_eq!(report.unassigned_effects[1].settled_us, Some(30));
    assert_eq!(report.unassigned_effects[1].device_commit_us, None);
    assert_eq!(report.overall.device_commit.count, 0);
    // The wait is not attributed to a round and not counted in
    // `wait_sources`, but it is part of the admission total.
    assert_eq!(report.wait_sources.admission, 0);
    assert_eq!(report.waited_us.admission_us, 3_000);
}

#[test]
fn admission_waits_with_and_without_a_round_add_up_in_the_admission_total() {
    let (t, _) = handles();
    let mut s = Script::default();
    // One wait inside a round, one the host reported before the round existed.
    s.round(1, 1_000, t, "llm")
        .push(
            1_100,
            EventKind::AdmissionWait,
            Some(t),
            Some(1),
            json!({ "reason": "rpm", "waited_us": 2_000 }),
        )
        .finish(1, 2_000, t)
        .push(
            3_000,
            EventKind::AdmissionWait,
            Some(t),
            None,
            json!({ "reason": "concurrency limit reached", "waited_us": 5_000 }),
        );
    let report = s.report();
    assert_eq!(
        report.waited_us.admission_us, 7_000,
        "the total is the wait inside the round plus the wait without one"
    );
    assert_eq!(report.round(1).expect("round 1").wait.waited.admission_us, 2_000);
    assert_eq!(
        report.wait_sources.admission, 1,
        "only the round counts as a round that waited for admission"
    );
    assert_eq!(report.admission_waits_without_round, 1);
    assert_eq!(report.admission_waited_us_without_round, 5_000);
}

#[test]
fn a_stage_before_its_anchor_is_a_contradiction_not_a_negative_duration() {
    let (t, _) = handles();
    let mut s = Script::default();
    s.round(1, 1_000, t, "llm")
        .push(900, EventKind::RoundFirstToken, Some(t), Some(1), json!({}))
        .finish(1, 800, t);
    let report = s.report();
    let round = report.round(1).expect("round 1");
    assert_eq!(round.stages.first_token_us, Some(900));
    assert_eq!(round.stages.finished_us, Some(800));
    assert_eq!(round.durations.to_first_token_us, None);
    assert_eq!(round.durations.span_us, None);
    assert!(round.contradictions >= 2);
    assert_eq!(report.overall.to_first_token.count, 0);
    assert_eq!(round.wait.source, WaitSource::Unknown);
}

#[test]
fn jsonl_lines_round_trip_and_a_bad_line_is_an_error() {
    let (t, _) = handles();
    let script = full_round(t);
    let mut text = String::new();
    for event in &script.events {
        text.push_str(&serde_json::to_string(event).expect("event json"));
        text.push('\n');
    }
    text.push_str("\n  \n");
    let report = LatencyReport::from_jsonl(&text).expect("jsonl");
    assert_eq!(report, script.report());
    assert_eq!(report.round(1).expect("round 1").stages.first_token_us, Some(1_300_000));

    text.push_str("{\"seq\":\"not a number\"}\n");
    assert!(LatencyReport::from_jsonl(&text).is_err());
}

#[test]
fn analysis_leaves_the_bus_untouched() {
    let (t, _) = handles();
    let bus = EventBus::new(64);
    for event in full_round(t).events {
        bus.emit_event(event);
    }
    let before = bus.stats();
    let report = LatencyReport::from_events(&bus.snapshot(0));
    let after = bus.stats();
    assert_eq!(before, after);
    assert_eq!(before.emitted, 10);
    assert_eq!(before.dropped, 0);
    assert_eq!(report.events, 10);
    assert_eq!(report.round(1).expect("round 1").stages.plan_fired_us, Some(1_000_000));
}

#[test]
fn the_report_serializes_with_the_documented_field_names() {
    let (t, _) = handles();
    let report = full_round(t).report();
    let value = serde_json::to_value(&report).expect("report json");
    let round = &value["rounds"][0];
    assert_eq!(round["round"], 1);
    assert_eq!(round["trigger"], "T1");
    assert_eq!(round["stages"]["first_token_us"], 1_300_000);
    assert_eq!(round["stages"]["request_sent_us"], Value::Null);
    assert_eq!(round["durations"]["to_first_token_us"], 300_000);
    assert_eq!(round["wait"]["source"], "model");
    assert_eq!(round["wait"]["waited"]["model_us"], 300_000);
    assert_eq!(round["effects"][0]["status"], "applied");
    let bucket = &value["buckets"][0]["bucket"];
    assert_eq!(bucket["provider"], "deepseek");
    assert_eq!(bucket["model"], "deepseek-flash");
    assert_eq!(bucket["effort"], "low");
    assert_eq!(bucket["protocol"], "functions");
    assert_eq!(bucket["image_tier"], 1);
    assert_eq!(bucket.get("image_load"), None);
    assert_eq!(round["image_load"], json!([1, 2_073_600]));
    assert_eq!(round["plan_fired_unknown"], false);
    assert_eq!(
        value["stages_without_event"],
        json!(["request_sent", "first_complete_action", "visible_change"])
    );
    assert_eq!(value["overall"]["to_first_token"]["p50"], 300_000);
    assert_eq!(value["drops"]["frame_missing"], 0);
}
