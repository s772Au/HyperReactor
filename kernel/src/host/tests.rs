use super::*;

#[cfg(test)]
mod skipped_handle_tests {
    use super::*;

    fn handle(slot: usize) -> Handle {
        Handle { kernel: 7, slot, generation: 3 }
    }

    #[test]
    fn large_sorted_exclusion_lists_use_slot_lookup_without_cross_generation_matches() {
        let skipped: Vec<_> = (0..256).map(handle).collect();
        assert!(Host::is_skipped_handle(&skipped, handle(128)));
        assert!(Host::is_skipped_handle(&skipped, handle(255)));
        assert!(!Host::is_skipped_handle(&skipped, handle(256)));
        assert!(!Host::is_skipped_handle(&skipped, Handle { generation: 4, ..handle(128) }));
    }

    #[test]
    fn short_exclusion_lists_keep_exact_handle_semantics() {
        let skipped = [handle(2), handle(5), handle(9)];
        assert!(Host::is_skipped_handle(&skipped, handle(5)));
        assert!(!Host::is_skipped_handle(&skipped, Handle { generation: 4, ..handle(5) }));
        assert!(!Host::is_skipped_handle(&skipped, handle(6)));
    }
}


#[cfg(test)]
mod pump_order_stress {
    use super::*;
    use crate::adapter::{
        Caps, Device, DeviceMessage, DeviceRequest, Event, EventKind as AdapterEventKind,
        Response, ResponseBody, Ticket,
    };
    use std::sync::atomic::AtomicU64;

    /// Each device poll produces a batch in a global poll order: event, two
    /// ticket responses, then Closed. The batch's first stamp is 4*poll+1.
    #[derive(Default)]
    struct OrderingDevice {
        next_poll: AtomicU64,
        polls: AtomicU64,
    }

    impl Device for OrderingDevice {
        fn send(&self, _request: DeviceRequest, _now_us: u64) -> Ticket { Ticket::new(0) }
        fn poll(&self) -> Vec<DeviceMessage> {
            let seq = self.next_poll.fetch_add(1, Ordering::SeqCst);
            self.polls.fetch_add(1, Ordering::SeqCst);
            let base = seq * 4 + 1;
            vec![
                DeviceMessage::Event(Event {
                    kind: AdapterEventKind::Other("order".to_owned()),
                    epoch: None,
                    revision: None,
                    data: serde_json::json!({ "seq": base }),
                }),
                DeviceMessage::Response(Response {
                    ticket: Ticket::new(base + 1),
                    sent_us: seq,
                    body: ResponseBody::Release(Vec::new()),
                }),
                DeviceMessage::Response(Response {
                    ticket: Ticket::new(base + 2),
                    sent_us: seq,
                    body: ResponseBody::Release(Vec::new()),
                }),
                DeviceMessage::Closed { reason: format!("batch-{}", base + 3) },
            ]
        }
        fn cancel(&self, _tickets: &[Ticket]) {}
        fn estop(&self, _reason: &str) {}
        fn caps(&self) -> Caps { Caps::default() }
    }

    fn stamp(message: &DeviceMessage) -> u64 {
        match message {
            DeviceMessage::Event(event) => event.data["seq"].as_u64().expect("event seq"),
            DeviceMessage::Response(response) => response.ticket.get(),
            DeviceMessage::Closed { reason } => reason.strip_prefix("batch-").expect("closed stamp").parse().expect("numeric closed stamp"),
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn pump_thread_and_poll_now_never_overtake_each_others_event_response_closed_batches() {
        let device = Arc::new(OrderingDevice::default());
        let mut pump = DevicePump::start(
            device.clone(),
            StopHandle::new(),
            Duration::from_micros(1),
            Duration::from_millis(1),
        )
        .expect("pump thread");
        pump.set_active(true);
        let _ = pump.poll_now(77); // establishes the repeated instant for direct drains
        let mut collected: Vec<DeviceMessage> = Vec::new();
        let until = Instant::now() + Duration::from_millis(300);
        while Instant::now() < until {
            let _ = pump.poll_now(77);
            collected.extend(pump.take());
            std::thread::yield_now();
        }
        pump.set_active(false);
        std::thread::sleep(Duration::from_millis(5));
        collected.extend(pump.take());
        pump.shutdown();
        collected.extend(pump.take());
        let polls = device.polls.load(Ordering::SeqCst);
        assert!(polls >= 20, "both the pump thread and direct host polls participated: {polls}");
        assert_eq!(collected.len() as u64, polls * 4, "every polled message was drained exactly once");
        let stamps: Vec<u64> = collected.iter().map(stamp).collect();
        assert_eq!(stamps.first().copied(), Some(1));
        assert_eq!(stamps.last().copied(), Some(polls * 4));
        assert!(stamps.windows(2).all(|pair| pair[1] == pair[0] + 1), "event -> response -> response -> Closed batches are globally poll-ordered without overtaking: {stamps:?}");
        for batch in stamps.chunks_exact(4) {
            assert_eq!(batch[0] % 4, 1, "batch starts on its poll stamp");
            assert_eq!(batch[3], batch[2] + 1, "Closed stays last in its batch");
        }
    }
}


/// Evidence-key regression tests. Fixed-seed helpers cover deterministic
/// goldens and multiple seeds; the live tests cover the per-process states.
#[cfg(test)]
mod evidence_key_tests {
    use super::*;

    #[test]
    fn evidence_key_is_stable_and_depends_on_exact_bytes_and_length() {
        let seed = [1, 2];
        assert_eq!(evidence_fingerprint("abc", seed), evidence_fingerprint("abc", seed));
        // Golden values from foldhash 0.2.0 quality::FixedState with seeds 1/2
        // over the &str Hash encoding (bytes + 0xff); an independent oracle
        // pins the two 64-bit halves, not just inequality of the two test runs.
        assert_eq!(evidence_fingerprint("abc", seed).hash, [0xe810_7df6_8403_1912, 0x8797_f9f7_d528_3ed6]);
        assert_eq!(evidence_fingerprint("", seed).hash, [0x9fd9_7038_cd0f_b38b, 0x05a4_2f3a_9e72_5600]);
        assert_eq!(evidence_fingerprint("abc", [0, 0]).hash, [0xbe50_39e7_7318_bc81, 0xbe50_39e7_7318_bc81]);
        assert_eq!(evidence_fingerprint("", [0, 0]).hash, [0xa37e_34de_e69f_c9e4, 0xa37e_34de_e69f_c9e4]);
        assert_eq!(evidence_fingerprint("abc", seed).len, 3);
        // The process-seeded production key is stable within the process and
        // uses two independently seeded foldhash states (halves differ).
        let live = image_evidence_key("data:image/jpeg;base64,AAAA");
        assert_eq!(live, image_evidence_key("data:image/jpeg;base64,AAAA"));
        assert_eq!(live.len, "data:image/jpeg;base64,AAAA".len());
        assert_ne!(live.hash[0], live.hash[1], "two independent foldhash state outputs must not be identical");
        for (left, right) in [
            ("", "a"),
            ("a", "a\0"),
            ("ab", "ab\0"),
            ("abc", "abcabc"),
            ("data:image/jpeg;base64,AAAA", "data:image/jpeg;base64,AAAAA"),
            ("abc", "abd"),
            ("abc", "Abc"),
            ("abc", "abC"),
            ("abc\0", "abcA"),
            ("é", "è"),
        ] {
            let left_key = evidence_fingerprint(left, seed);
            let right_key = evidence_fingerprint(right, seed);
            assert_ne!(left_key, right_key, "{left:?} vs {right:?}");
            if left.len() != right.len() {
                assert_ne!(left_key.len, right_key.len, "length must be part of the key: {left:?} vs {right:?}");
            }
        }
    }

    #[test]
    fn evidence_key_includes_every_small_tail_byte_and_mutants_are_distinct() {
        for seed in [[0u64, 0u64], [1, 2], [0x55AA, 0x1234]] {
            for length in 0..=64usize {
                let mut base = vec![b'x'; length];
                for (index, byte) in base.iter_mut().enumerate() {
                    *byte = b'a' + (index % 26) as u8;
                }
                let base = std::str::from_utf8(&base).expect("ASCII test input");
                let baseline = evidence_fingerprint(base, seed);
                assert_eq!(baseline.len, length);
                let mut seen = HashSet::new();
                seen.insert(baseline);
                for index in 0..length {
                    let mut changed = base.as_bytes().to_vec();
                    changed[index] ^= 0x20;
                    let changed = std::str::from_utf8(&changed).expect("ASCII case flip");
                    let key = evidence_fingerprint(changed, seed);
                    assert_ne!(key, baseline, "length {length}, byte {index} was ignored (seed {seed:?})");
                    assert!(seen.insert(key), "single-byte variants collided at length {length}, byte {index}, seed {seed:?}");
                }
            }
        }
    }

    #[test]
    fn evidence_key_all_ascii_single_bit_variants_are_distinct_across_seeds_and_live() {
        // The overturned self-made four-lane mix was not injective on equal-length
        // URLs: e.g. for 600 bytes, changing byte 15 bit 4 and changing byte 43
        // bit 1 produced the same key. Cover the whole class exhaustively: every
        // bit 0..=6 (all valid ASCII changes of 'a') at every byte of long
        // equal-length URLs, mutually distinct for multiple fixed seeds and the
        // live process seeds, across block/length boundaries.
        let fixed_seeds = [[0u64, 0u64], [1, 2], [21930, 4660]];
        for length in [31usize, 32, 33, 64, 128, 256, 600, 1024] {
            let base = "a".repeat(length);
            let mut variants = Vec::with_capacity(length * 7 + 1);
            variants.push(base.clone());
            for offset in 0..length {
                for bit in 0..7u8 {
                    let mut bytes = base.as_bytes().to_vec();
                    bytes[offset] ^= 1 << bit;
                    variants.push(String::from_utf8(bytes).expect("bits 0..=6 keep the URL valid ASCII"));
                }
            }
            assert_eq!(variants.len(), length * 7 + 1);
            for seed in fixed_seeds {
                let keys: HashSet<_> = variants.iter().map(|url| evidence_fingerprint(url, seed)).collect();
                assert_eq!(keys.len(), variants.len(), "fixed seed {seed:?}, length {length}: single-bit variants must not collide");
                assert!(keys.iter().all(|key| key.len == length));
            }
            let live: HashSet<_> = variants.iter().map(|url| image_evidence_key(url)).collect();
            assert_eq!(live.len(), variants.len(), "live seed, length {length}: single-bit variants must not collide");
            if length >= 600 {
                let flip = |offset: usize, bit: u8| {
                    let mut bytes = base.as_bytes().to_vec();
                    bytes[offset] ^= 1 << bit;
                    String::from_utf8(bytes).expect("valid ASCII bit flip")
                };
                let pair_a = flip(15, 4);
                let pair_b = flip(43, 1);
                assert_ne!(image_evidence_key(&pair_a), image_evidence_key(&pair_b), "overturned collision at length {length}");
                assert_ne!(evidence_fingerprint(&pair_a, fixed_seeds[0]), evidence_fingerprint(&pair_b, fixed_seeds[0]));
            }
        }
    }

    #[test]
    fn evidence_key_distinguishes_eight_long_data_urls() {
        let seed = [1, 2];
        let mut urls = Vec::with_capacity(8);
        for index in 0..8u8 {
            let mut url = String::with_capacity(592_100);
            url.push_str("data:image/jpeg;base64,");
            url.push((b'0' + index) as char);
            for position in 0..592_000u32 {
                let letter = b'A' + ((position.wrapping_mul(7) + u32::from(index) * 13) % 26) as u8;
                url.push(letter as char);
            }
            urls.push(url);
        }
        assert!(urls.iter().all(|url| url.len() == 592_024));
        let keys: Vec<_> = urls.iter().map(|url| evidence_fingerprint(url, seed)).collect();
        let unique: HashSet<_> = keys.iter().copied().collect();
        assert_eq!(unique.len(), 8, "eight distinct same-length ~592 KB data URLs must not share a key");
        for key in &keys {
            assert_eq!(key.len, 592_024);
        }
        assert_eq!(keys[0], evidence_fingerprint(&urls[0], seed));
        // The process-seeded production key is stable for the same URL.
        let live = image_evidence_key(&urls[0]);
        assert_eq!(live, image_evidence_key(&urls[0]));
        assert_ne!(live, image_evidence_key(&urls[1]));
    }
}


#[cfg(test)]
mod evidence_precompute_tests {
    use super::*;
    use crate::contract::config::Protocol;
    use crate::host::testing::RecordingDevice;
    use crate::host::testing::perf::model_trigger;
    use crate::transport::testing::ScriptedTransport;

    fn staged_image_block(feed: u32, generation: u64, url: &str) -> assembly::PreparedBlock {
        assembly::PreparedBlock {
            feed,
            sample: assembly::PreparedSample::Images(vec![assembly::PreparedImage {
                url: url.to_owned(), width: 8, height: 8, pinned: false, captured_us: 1_000_000, annotations: Vec::new(),
            }]),
            prepared_us: 1_000_000,
            generation,
        }
    }

    #[test]
    fn evidence_precompute_stage_for_live_keys_one_block_once_and_shares_the_sidecar_across_live_handles() {
        let mut deps = HostDeps::new(Arc::new(RecordingDevice::default()));
        deps.model = Some(Arc::new(ScriptedTransport::new(Vec::new())));
        deps.clock = Arc::new(ManualClock::new(1_000_000));
        let mut host = Host::new(HostConfig::default(), deps);
        let trigger = |channel: &str, text: &str| Arc::new(model_trigger(None, channel, Protocol::Functions, "precompute-model", Vec::new(), 1, text));
        let a = host.register(0, Ring::Reactor, crate::Rights::ALL, trigger("precompute-a", "first"), 1_000_000).expect("register first live trigger");
        let b = host.register(1, Ring::Reactor, crate::Rights::ALL, trigger("precompute-b", "second"), 1_000_000).expect("register second live trigger");
        let url = "data:image/jpeg;base64,PRECOMPUTE-ONCE";
        let feed = assembly::capture_feed_key(0);
        let generation = host.scene().generation;
        let live = host.live_handles();
        assert!(live.contains(&a) && live.contains(&b), "both registered handles are live");
        let live_count = live.len();
        assert!(live_count >= 2);
        assert_eq!(host.stage_for_live(staged_image_block(feed, generation, url)), live_count, "every live handle staged the block");
        let keys_a = host.staged_for_mut(a).expect("handle a is live").evidence_keys_for_test(feed).expect("handle a sidecar");
        let keys_b = host.staged_for_mut(b).expect("handle b is live").evidence_keys_for_test(feed).expect("handle b sidecar");
        assert!(Arc::ptr_eq(&keys_a, &keys_b), "both live handles share the one precomputed sidecar Arc");
        assert_eq!(keys_a.as_ref(), &[image_evidence_key(url)][..]);
        assert_eq!(keys_a[0], image_evidence_key(url));
        // A later stage_for_live for the same handles replaces both scopes with one newly keyed Arc.
        assert_eq!(host.stage_for_live(staged_image_block(feed, generation, url)), live_count);
        let keys_a2 = host.staged_for_mut(a).expect("handle a is live").evidence_keys_for_test(feed).expect("handle a sidecar");
        let keys_b2 = host.staged_for_mut(b).expect("handle b is live").evidence_keys_for_test(feed).expect("handle b sidecar");
        assert!(Arc::ptr_eq(&keys_a2, &keys_b2));
        assert!(!Arc::ptr_eq(&keys_a, &keys_a2), "re-staging installs a new immutable sidecar");
        assert_eq!(keys_a2.as_ref(), &[image_evidence_key(url)][..]);
    }

    #[test]
    fn planned_positions_handles_extreme_ranges_and_preroll_without_overflow() {
        use crate::contract::config::{FeedSpec, FeedWindow};
        let feed = |window: FeedWindow| FeedSpec {
            id: 1,
            window,
            formats: vec!["raw".to_owned()],
            ..FeedSpec::default()
        };
        let wide = feed(FeedWindow {
            range_ms: Some([i64::MIN, 0]),
            fps: Some(10.0),
            ..FeedWindow::default()
        });
        let wide_expected = 92_233_720_368_547_759u128;
        assert_eq!(planned_positions(&wide), usize::try_from(wide_expected).unwrap_or(usize::MAX));

        let full_i64 = feed(FeedWindow {
            range_ms: Some([i64::MIN, i64::MAX]),
            fps: Some(120.0),
            ..FeedWindow::default()
        });
        assert!(planned_positions(&full_i64) > 0);

        let huge_preroll = feed(FeedWindow {
            preroll_ms: Some(u64::MAX),
            fps: Some(120.0),
            ..FeedWindow::default()
        });
        let huge_expected = 2_213_697_836_758_616_539u128;
        assert_eq!(planned_positions(&huge_preroll), usize::try_from(huge_expected).unwrap_or(usize::MAX));

        let saturating_preroll = feed(FeedWindow {
            preroll_ms: Some(u64::MAX),
            fps: Some(1_000_000.0),
            ..FeedWindow::default()
        });
        assert_eq!(planned_positions(&saturating_preroll), usize::MAX);

        let normal = feed(FeedWindow {
            preroll_ms: Some(500),
            fps: Some(10.0),
            ..FeedWindow::default()
        });
        assert_eq!(planned_positions(&normal), 6);

        let inverted = feed(FeedWindow {
            range_ms: Some([500, 100]),
            fps: Some(10.0),
            ..FeedWindow::default()
        });
        assert_eq!(planned_positions(&inverted), 0);
    }
}
