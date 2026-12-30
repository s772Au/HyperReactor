use super::*;

#[test]
fn watcher_timeline_shares_one_private_frame_without_pinning_old_snapshots() {
    let mut preroll = PreRoll::default();
    preroll.timeline = Timeline::new(4, 10);
    let scene = SceneState {
        viewport: Some(crate::host::scene::Viewport {
            w: 1,
            h: 1,
            dpr: 1.0,
        }),
        ..SceneState::default()
    };
    let roi = Roi::new(0, 0, 1, 1).unwrap();
    let store = |preroll: &mut PreRoll, at, byte| {
        let reply = CaptureReply {
            frame: adapter::Frame {
                w: 1,
                h: 1,
                format: "raw".into(),
                bytes: vec![byte; 4],
            },
            geometry: None,
            started_us: at,
            finished_us: at,
        };
        preroll.store_watcher_frame(&reply, roi, AdapterScale::Device, &scene, at)
    };
    let (first, _) = store(&mut preroll, 1, 7).unwrap();
    let stored = preroll.timeline.get(first.id).unwrap();
    assert!(std::ptr::eq(stored, first.as_ref()));
    assert!(Arc::ptr_eq(&first, &preroll.shared[&first.id]));
    assert!(preroll.timeline.pin(first.id));
    assert!(preroll.timeline.expire(12).is_empty());
    assert!(store(&mut preroll, 12, 8).is_err());
    assert!(preroll.timeline.unpin(first.id));
    let (next, _) = store(&mut preroll, 13, 9).unwrap();
    assert_eq!(preroll.timeline.stats().bytes, 4);
    assert_eq!(preroll.timeline.stats().evicted, 1);
    assert_eq!(preroll.timeline.stats().dropped, 1);
    assert!(preroll.timeline.get(first.id).is_none());
    assert_eq!(first.pixels, [7; 4]);
    let retired = Arc::downgrade(&first);
    drop(first);
    assert!(retired.upgrade().is_none());
    assert_eq!(preroll.timeline.expire(24), [next.id]);
    assert_eq!(preroll.timeline.stats().bytes, 0);
    assert_eq!(next.pixels, [9; 4]);
    preroll.publish_latest_in_scene(scene.generation);
    assert!(preroll.frames.latest().is_none());
}

fn feed(formats: &[&str]) -> ContractFeed {
    ContractFeed {
        id: 1,
        window: ContractWindow {
            preroll_ms: Some(200),
            fps: Some(10.0),
            ..ContractWindow::default()
        },
        formats: formats.iter().map(|name| (*name).to_owned()).collect(),
        ..ContractFeed::default()
    }
}

#[test]
fn round117_waits_only_for_reply_jobs_of_startable_due_triggers_not_unrelated_slow_work() {
    let fast = Handle {
        kernel: 7,
        slot: 1,
        generation: 1,
    };
    let unrelated_slow = Handle {
        kernel: 7,
        slot: 2,
        generation: 1,
    };
    let key = |trigger, deadline_us, feed| BlockKey {
        trigger,
        version: 1,
        deadline_us,
        feed,
    };
    let fast_due = key(fast, 1_000, 1);
    let fast_future = key(fast, 2_000, 1);
    let slow_same_deadline = key(unrelated_slow, 1_000, 1);
    let slow_older = key(unrelated_slow, 500, 1);
    let inflight: HashSet<BlockKey> = [fast_due, fast_future, slow_same_deadline, slow_older]
        .into_iter()
        .collect();
    let none = HashSet::new();
    // The fast due Trigger needs only its own due block. Even though the
    // unrelated slow large job is also reply-driven/overdue, it is not a dependency.
    assert_eq!(
        due_reply_keys(&inflight, 1_500, &[fast], &none),
        vec![fast_due]
    );
    assert_eq!(
        due_reply_dependency(&slow_same_deadline, 1_500, &[fast], &none),
        false
    );
    assert_eq!(
        due_reply_dependency(&slow_older, 1_500, &[fast], &none),
        false
    );
    assert_eq!(
        due_reply_dependency(&fast_future, 1_500, &[fast], &none),
        false,
        "pre-deadline fast work stays asynchronous"
    );
    // If the slow Trigger is itself startable due, its own due/overdue blocks are dependencies too.
    assert_eq!(
        due_reply_keys(&inflight, 1_500, &[fast, unrelated_slow], &none),
        vec![slow_older, fast_due, slow_same_deadline]
    );
    // A block abandoned once is never waited again. Other Trigger's due job remains untouched.
    let abandoned: HashSet<BlockKey> = [fast_due].into_iter().collect();
    assert_eq!(
        due_reply_keys(&inflight, 1_500, &[fast, unrelated_slow], &abandoned),
        vec![slow_older, slow_same_deadline]
    );
    assert!(due_reply_keys(&inflight, 1_500, &[fast], &abandoned).is_empty());
    assert!(
        due_reply_keys(&inflight, 1_500, &[], &none).is_empty(),
        "no startable due item means no ordinary wait dependency"
    );
}

#[test]
fn a_feed_that_names_an_unknown_encoding_is_not_snapshotted() {
    let viewport = Roi::new(0, 0, 64, 48).expect("a viewport");
    let error =
        snapshot_of(&feed(&["raw", "jpeg"]), 1, viewport).expect_err("an encoding nobody knows");
    assert_eq!(error.0, "jpeg");
    let snapshot = snapshot_of(&feed(&["raw", "flow"]), 3, viewport).expect("known encodings");
    assert_eq!(snapshot.version, 3);
    assert_eq!(snapshot.requested, Some(viewport));
    assert_eq!(snapshot.spec.roi, Some(viewport));
    assert_eq!(snapshot.encodings, vec![Encoding::Raw, Encoding::Flow]);
}

#[test]
fn interaction_fingerprint_only_hashes_events_visible_in_the_glyph_window() {
    let event = |at_us: u64| InteractionEvent {
        kind: InteractionKind::Click,
        at_us,
        x: 4,
        y: 5,
        text: None,
        until_us: None,
    };
    let last = 10_000_000u64;
    let visible = event(last - 200_000);
    let old = event(last - 1_000_001);
    let future = event(last + 1);
    let base = PreRoll::interaction_fingerprint(std::slice::from_ref(&visible), last);
    assert_ne!(base, 0, "a visible overlay has a non-zero fingerprint");
    assert_eq!(
        PreRoll::interaction_fingerprint(&[old.clone(), visible.clone(), future.clone()], last),
        base,
        "events outside [last - window, last] cannot change the glyph key"
    );
    assert_eq!(
        PreRoll::interaction_fingerprint(&[old, future], last),
        0,
        "no visible event uses the documented zero sentinel"
    );
    assert_ne!(
        PreRoll::interaction_fingerprint(&[event(last - 1_000_000)], last),
        0,
        "the window start is inclusive, as in the encoder"
    );
    assert_eq!(PreRoll::interaction_fingerprint(&[], last), 0);
}

fn voice_spans(preroll: &PreRoll) -> Vec<(u64, Option<u64>, bool)> {
    preroll
        .interactions
        .iter()
        .filter(|record| record.kind == InteractionKind::Voice)
        .map(|record| (record.at_us, record.until_us, record.explicit_end))
        .collect()
}

#[test]
fn voice_spans_are_normalized_by_time_when_ongoing_starts_arrive_out_of_order() {
    let mut preroll = PreRoll::default();
    preroll.record_voice_activity(1, 10_800_000, None);
    preroll.record_voice_activity(1, 10_700_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, None, false),
            (10_700_000, Some(10_800_000), false)
        ],
        "the late older ongoing start closes at the next already-recorded voice event"
    );
    preroll.record_voice_activity(1, 10_900_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, Some(10_900_000), false),
            (10_700_000, Some(10_800_000), false),
            (10_900_000, None, false),
        ],
        "the newer ongoing span closes at the later event; only the newest is ongoing"
    );
    // A later-arriving record between 10.70 and 10.80 moves the derived end
    // of 10.70 sooner. Explicit ends keep their value even out of order.
    preroll.record_voice_activity(1, 10_750_000, Some(10_760_000));
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, Some(10_900_000), false),
            (10_700_000, Some(10_750_000), false),
            (10_900_000, None, false),
            (10_750_000, Some(10_760_000), true),
        ],
        "recomputation moves a derived end earlier and preserves explicit closed spans"
    );
}

#[test]
fn voice_normalization_keeps_same_instant_and_other_scene_spans_separate() {
    let mut preroll = PreRoll::default();
    preroll.record_voice_activity(1, 10_800_000, None);
    preroll.record_voice_activity(1, 10_800_000, None);
    assert!(
        preroll
            .interactions
            .iter()
            .all(|record| record.until_us.is_none()),
        "same-instant records never create zero-length derived spans"
    );
    preroll.record_voice_activity(1, 10_900_000, Some(10_950_000));
    preroll.record_voice_activity(2, 10_850_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, Some(10_900_000), false),
            (10_800_000, Some(10_900_000), false),
            (10_900_000, Some(10_950_000), true),
            (10_850_000, None, false),
        ],
        "a later event closes both same-instant ongoing spans; another scene is untouched"
    );
}

fn filler_non_voice(scene: u64, at_us: u64) -> RecordedInteraction {
    RecordedInteraction {
        kind: InteractionKind::Text,
        at_us,
        scene,
        css: None,
        text: Some("filler".to_owned()),
        until_us: None,
        explicit_end: false,
    }
}

fn fill_non_voice_to_capacity(preroll: &mut PreRoll, scene: u64) {
    let mut at_us = 1_000_000u64;
    while preroll.interactions.len() < MAX_INTERACTION_RECORDS {
        preroll.remember(filler_non_voice(scene, at_us));
        at_us += 1;
    }
    assert_eq!(preroll.interactions.len(), MAX_INTERACTION_RECORDS);
}

#[test]
fn eviction_by_non_voice_recomputes_a_voice_without_a_retained_boundary_to_now() {
    let mut preroll = PreRoll::default();
    preroll.record_voice_activity(1, 10_800_000, None);
    // One non-Voice record sits between V and O in insertion order so O is
    // not at the deque front after V is evicted; a later insertion can then
    // keep O and test the re-closing without evicting O too.
    preroll.remember(filler_non_voice(1, 1_050_000));
    preroll.record_voice_activity(1, 10_700_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, None, false),
            (10_700_000, Some(10_800_000), false)
        ]
    );
    fill_non_voice_to_capacity(&mut preroll, 1);
    // A non-Voice insertion at capacity evicts the oldest record, Voice V(10.8).
    preroll.remember(filler_non_voice(1, 1_100_000));
    assert_eq!(
        voice_spans(&preroll),
        vec![(10_700_000, None, false)],
        "the retained O(10.7) must return to ongoing when its only closing boundary was evicted"
    );
    // A later Voice insertion converges again: O closes at the new 10.9 span.
    preroll.record_voice_activity(1, 10_900_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_700_000, Some(10_900_000), false),
            (10_900_000, None, false),
        ],
        "a later insertion re-closes the retained span over the current log"
    );
}

#[test]
fn eviction_by_non_voice_recomputes_to_the_next_retained_voice_boundary() {
    let mut preroll = PreRoll::default();
    preroll.record_voice_activity(1, 10_800_000, None);
    preroll.record_voice_activity(1, 10_700_000, None);
    preroll.record_voice_activity(1, 10_900_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, Some(10_900_000), false),
            (10_700_000, Some(10_800_000), false),
            (10_900_000, None, false),
        ]
    );
    fill_non_voice_to_capacity(&mut preroll, 1);
    preroll.remember(filler_non_voice(1, 1_100_000));
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_700_000, Some(10_900_000), false),
            (10_900_000, None, false)
        ],
        "after V(10.8) is evicted, the next retained Voice W(10.9) closes O(10.7)"
    );
}

#[test]
fn new_voice_in_another_scene_evicts_a_boundary_and_recomputes_the_evicted_scene() {
    let mut preroll = PreRoll::default();
    preroll.record_voice_activity(2, 10_800_000, None);
    preroll.record_voice_activity(2, 10_700_000, None);
    fill_non_voice_to_capacity(&mut preroll, 1);
    // The new Voice belongs to scene 1 but evicts scene 2's V(10.8).
    preroll.record_voice_activity(1, 10_900_000, None);
    assert_eq!(
        voice_spans(&preroll),
        vec![(10_700_000, None, false), (10_900_000, None, false)],
        "scene 2 must be recomputed even though the inserting record is a scene-1 Voice"
    );
}

#[test]
fn evicting_an_explicit_closed_boundary_recomputes_derived_ends_but_keeps_explicit_until() {
    let mut preroll = PreRoll::default();
    preroll.record_voice_activity(1, 10_800_000, Some(10_850_000));
    preroll.record_voice_activity(1, 10_700_000, None);
    preroll.record_voice_activity(1, 10_900_000, Some(10_950_000));
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_800_000, Some(10_850_000), true),
            (10_700_000, Some(10_800_000), false),
            (10_900_000, Some(10_950_000), true),
        ]
    );
    fill_non_voice_to_capacity(&mut preroll, 1);
    preroll.remember(filler_non_voice(1, 1_100_000));
    assert_eq!(
        voice_spans(&preroll),
        vec![
            (10_700_000, Some(10_900_000), false),
            (10_900_000, Some(10_950_000), true),
        ],
        "the explicit boundary was evicted; O now closes at retained Voice R(10.9) while R keeps its explicit 10.95 end"
    );
}
fn outcome_image(tag: u8) -> media::frame::EncodedImage {
    media::frame::EncodedImage {
        width: 1,
        height: 1,
        pixels: vec![tag, tag, tag, 255],
        annotations: Vec::new(),
    }
}

fn merge_meta(formats: Vec<Encoding>) -> BatchMeta {
    let fake_feed = feed(&["raw"]);
    let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
    BatchMeta {
        key: BlockKey {
            trigger: Handle {
                kernel: 7,
                slot: 0,
                generation: 1,
            },
            version: 1,
            deadline_us: 1_000,
            feed: 1,
        },
        formats,
        scene_generation: 1,
        geometry: Some(viewport),
        dpr: Some(1.0),
        scale: Some(AdapterScale::Device),
        missing: vec![("instant 0".into(), "test missing".into())],
        truncated: false,
        planned: 2,
        filled: 2,
        complete: true,
        duplicates: 0,
        frame_times_us: vec![100, 200],
        skipped_formats: vec![("preexisting".into(), "kept".into())],
        image_formats: Vec::new(),
        feed_id: "1".into(),
        prepared_us: 250,
        ids: vec![1, 2],
        snapshot: Arc::new(snapshot_of(&fake_feed, 1, viewport).expect("snapshot")),
        interaction: 0,
    }
}

/// Format outcomes are merged by their configured index, independent of
/// the order workers finish them; a fatal format keeps only earlier
/// images/ready blocks, exactly like the old sequential loop.
#[test]
fn merge_outcomes_keeps_config_order_and_stops_at_first_fatal_format() {
    let meta = merge_meta(vec![Encoding::Raw, Encoding::Flow, Encoding::Trail]);
    let outcomes = vec![
        Some(FormatOutcome::Done {
            image: outcome_image(1),
            ready: None,
            name: "raw",
        }),
        Some(FormatOutcome::Skipped {
            name: "flow",
            reason: "needs two frames".into(),
        }),
        Some(FormatOutcome::Failed("the third format failed".into())),
        Some(FormatOutcome::Done {
            image: outcome_image(9),
            ready: None,
            name: "later",
        }),
    ];
    let merged = merge_outcomes(meta, outcomes, "hr-encode-0".into());
    assert_eq!(merged.error.as_deref(), Some("the third format failed"));
    assert_eq!(
        merged.images.len(),
        1,
        "only the first image survives the fatal format"
    );
    assert_eq!(merged.images[0].pixels, vec![1, 1, 1, 255]);
    assert_eq!(merged.image_formats, vec!["raw".to_owned()]);
    assert_eq!(
        merged.skipped_formats,
        vec![
            ("preexisting".to_owned(), "kept".to_owned()),
            ("flow".to_owned(), "needs two frames".to_owned())
        ]
    );
    assert_eq!(
        merged.formats,
        vec![Encoding::Raw, Encoding::Flow, Encoding::Trail]
    );
    assert_eq!(merged.encoded_on, "hr-encode-0");
    assert_eq!(merged.missing.len(), 1);
    assert_eq!(merged.frames, vec![1, 2]);
}

/// Submitting one block with two formats puts two work items on the
/// existing pool threads; the last finisher merges them in configuration
/// order (raw then flow), each with a ready block built on its worker.
#[test]
fn encode_pool_merges_parallel_formats_in_configuration_order() {
    let viewport = Roi::new(0, 0, 64, 48).expect("viewport");
    let requested = adapter::Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 48,
    };
    let report = FrameGeometry {
        region: viewport,
        origin_dev: (0, 0),
        scale: AdapterScale::Device,
        dpr: 1.0,
        size: (64, 48),
        viewport: (64, 48),
        requested,
    };
    let make_frame = |id: u64, slope: u8| -> Arc<StoredFrame> {
        let mut pixels = vec![0u8; 64 * 48 * 4];
        for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            pixel.copy_from_slice(&[(index as u8).wrapping_mul(slope), 80, 120, 255]);
        }
        Arc::new(StoredFrame {
            id,
            width: 64,
            height: 48,
            pixels,
            encoded: false,
            captured_us: 100 + id * 100,
            sequence: id,
            scene: 1,
            geometry: viewport,
        })
    };
    let build_job = || EncodeJob {
        key: BlockKey {
            trigger: Handle {
                kernel: 7,
                slot: 0,
                generation: 1,
            },
            version: 1,
            deadline_us: 1_200,
            feed: 1,
        },
        frames: vec![make_frame(1, 3), make_frame(2, 7)],
        formats: vec![Encoding::Raw, Encoding::Flow],
        params: EncodeParams::default(),
        events: Vec::new(),
        scene_generation: 1,
        geometry: Some(viewport),
        dpr: Some(1.0),
        scale: Some(AdapterScale::Device),
        report: Some(report),
        quality: 80,
        missing: Vec::new(),
        truncated: false,
        planned: 2,
        filled: 2,
        complete: true,
        duplicates: 0,
        frame_times_us: vec![200, 300],
        skipped_formats: Vec::new(),
        image_formats: Vec::new(),
        feed_id: "1".into(),
        prepared_us: 400,
        snapshot: Arc::new(snapshot_of(&feed(&["raw", "flow"]), 1, viewport).expect("snapshot")),
    };
    let pool = EncodePool::new(2);
    pool.submit(build_job());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let result = loop {
        if let Some(result) = pool.poll().into_iter().next() {
            break result;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the pool did not return the merged result"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    assert_eq!(result.error, None);
    assert_eq!(result.formats, vec![Encoding::Raw, Encoding::Flow]);
    assert_eq!(
        result.image_formats,
        vec!["raw".to_owned(), "flow".to_owned()]
    );
    assert_eq!(result.images.len(), 2);
    assert_eq!(
        result.images[0].width, 64,
        "raw image first in configured order"
    );
    assert_eq!(result.images[1].width, 64, "flow image second");
    #[cfg(feature = "browser-host")]
    {
        assert_eq!(
            result.ready.len(),
            2,
            "both formats have a ready block when the report exists"
        );
        assert_eq!(result.ready[0].key().format.as_str(), "raw");
        assert_eq!(result.ready[1].key().format.as_str(), "flow");
    }
    #[cfg(not(feature = "browser-host"))]
    assert!(
        result.ready.is_empty(),
        "no JPEG URL without the browser codec"
    );
    assert_eq!(result.frames, vec![1, 2]);
    assert!(
        result.encoded_on == "hr-encode-0" || result.encoded_on == "hr-encode-1",
        "merged on a pool worker: {}",
        result.encoded_on
    );
}
