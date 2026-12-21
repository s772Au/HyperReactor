use hyperreactor_kernel::{
    inference::{Effort, Protocol},
    timing::*,
};
use std::num::{NonZeroU32, NonZeroU64};

fn handshake() -> NonZeroU32 {
    NonZeroU32::new(2).unwrap()
}

fn config(capacity: usize, min_samples: usize) -> LatencyConfig {
    LatencyConfig {
        capacity,
        min_samples,
        ..LatencyConfig::default()
    }
}

/// A round with a known first token at `ttft`, first action at `ttfa` and end at
/// `response`, all measured from the request.
fn round(ttft: u64, ttfa: u64, response: u64) -> RoundTimeline {
    RoundTimeline {
        sent_us: Some(0),
        first_token_us: Some(ttft),
        first_action_us: Some(ttfa),
        round_end_us: Some(response),
        ..Default::default()
    }
}

fn key(store: &TimelineStore, model: &str, provider: &str, effort: Effort) -> BucketKey {
    store.key(
        model,
        provider,
        effort,
        Protocol::Functions,
        ImageLoad::default(),
    )
}

fn periodic() -> Schedule {
    Schedule::Periodic {
        next_us: 100_000,
        interval_us: NonZeroU64::new(100_000).unwrap(),
    }
}

#[test]
fn derived_metrics_follow_the_documented_formulas() {
    let t = RoundTimeline {
        capture_start_us: Some(1_000_000),
        capture_end_us: Some(1_050_000),
        input_ready_us: Some(1_060_000),
        sent_us: Some(1_100_000),
        connected_us: Some(1_140_000),
        first_byte_us: Some(1_180_000),
        first_token_us: Some(1_220_000),
        first_intent_us: Some(1_260_000),
        first_action_us: Some(1_310_000),
        commit_start_us: Some(1_320_000),
        commit_end_us: Some(1_335_000),
        observed_us: Some(1_400_000),
        receipt_us: Some(1_410_000),
        round_end_us: Some(1_500_000),
    };
    assert_eq!(
        t.derived(handshake()),
        Some(Derived {
            ttft_us: Some(120_000),
            ttfa_us: Some(210_000),
            response_us: Some(400_000),
            net_rtt_us: Some(20_000),
            device_commit_us: Some(15_000),
            capture_prep_us: Some(50_000),
            effect_observed_us: Some(80_000),
        })
    );
    // A different handshake model rescales only the RTT estimate.
    assert_eq!(
        t.derived(NonZeroU32::new(4).unwrap()).unwrap().net_rtt_us,
        Some(10_000)
    );
    // An odd handshake duration is floored.
    assert_eq!(
        RoundTimeline {
            sent_us: Some(0),
            connected_us: Some(5),
            ..Default::default()
        }
        .derived(handshake())
        .unwrap()
        .net_rtt_us,
        Some(2)
    );
}

#[test]
fn missing_stages_stay_unknown() {
    assert_eq!(
        RoundTimeline::default().derived(handshake()),
        Some(Derived::default())
    );

    // A reused connection has no handshake timestamp, so RTT is unknown even
    // though the first byte is known.
    let t = RoundTimeline {
        sent_us: Some(10),
        first_byte_us: Some(15),
        first_token_us: Some(20),
        round_end_us: Some(30),
        ..Default::default()
    };
    assert_eq!(
        t.derived(handshake()),
        Some(Derived {
            ttft_us: Some(10),
            ttfa_us: None,
            response_us: Some(20),
            net_rtt_us: None,
            device_commit_us: None,
            capture_prep_us: None,
            effect_observed_us: None,
        })
    );

    // One end of a duration without its start stays unknown.
    let t = RoundTimeline {
        sent_us: Some(10),
        first_token_us: Some(20),
        commit_end_us: Some(30),
        observed_us: Some(40),
        capture_end_us: Some(5),
        ..Default::default()
    };
    let d = t.derived(handshake()).unwrap();
    assert_eq!(d.ttft_us, Some(10));
    assert_eq!(d.response_us, None);
    assert_eq!(d.device_commit_us, None);
    assert_eq!(d.effect_observed_us, None);
    assert_eq!(d.capture_prep_us, None);
}

#[test]
fn contradictory_timelines_are_rejected_whole() {
    let cases = [
        RoundTimeline {
            sent_us: Some(10),
            first_token_us: Some(9),
            ..Default::default()
        },
        RoundTimeline {
            sent_us: Some(10),
            first_action_us: Some(9),
            ..Default::default()
        },
        RoundTimeline {
            sent_us: Some(10),
            round_end_us: Some(9),
            ..Default::default()
        },
        RoundTimeline {
            sent_us: Some(10),
            connected_us: Some(9),
            ..Default::default()
        },
        RoundTimeline {
            sent_us: Some(10),
            first_token_us: Some(11),
            round_end_us: Some(10),
            ..Default::default()
        },
        RoundTimeline {
            sent_us: Some(10),
            first_byte_us: Some(11),
            round_end_us: Some(10),
            ..Default::default()
        },
        RoundTimeline {
            commit_start_us: Some(10),
            commit_end_us: Some(9),
            ..Default::default()
        },
        RoundTimeline {
            capture_start_us: Some(10),
            capture_end_us: Some(9),
            ..Default::default()
        },
        RoundTimeline {
            commit_start_us: Some(10),
            observed_us: Some(9),
            ..Default::default()
        },
    ];
    for t in cases {
        assert_eq!(t.derived(handshake()), None);
    }

    let mut store = TimelineStore::new(config(8, 1));
    let k = key(&store, "deepseek-flash", "official", Effort::None);
    // A rejected timeline writes nothing and creates no bucket.
    assert!(!store.record(&k, &cases[0]));
    assert_eq!(store.bucket_count(), 0);
    assert_eq!(store.snapshot(&k), StageTiming::default());

    assert!(store.record(
        &k,
        &RoundTimeline {
            sent_us: Some(10),
            round_end_us: Some(20),
            ..Default::default()
        }
    ));
    assert_eq!(store.snapshot(&k).response.unwrap().samples, 1);
}

#[test]
fn buckets_do_not_mix_effort_protocol_model_or_provider() {
    let mut store = TimelineStore::new(config(16, 4));
    let low = store.key(
        "deepseek-flash",
        "official",
        Effort::Low,
        Protocol::Compact,
        ImageLoad::default(),
    );
    let high = store.key(
        "deepseek-flash",
        "official",
        Effort::High,
        Protocol::Compact,
        ImageLoad::default(),
    );
    let functions = store.key(
        "deepseek-flash",
        "official",
        Effort::Low,
        Protocol::Functions,
        ImageLoad::default(),
    );
    let amr = store.key(
        "deepseek-flash",
        "amr",
        Effort::Low,
        Protocol::Compact,
        ImageLoad::default(),
    );
    let m4 = store.key(
        "minimax-m4",
        "official",
        Effort::Low,
        Protocol::Compact,
        ImageLoad::default(),
    );
    assert_eq!(low.image_tier, high.image_tier);
    assert_ne!(low, high);

    for i in 0..4u64 {
        assert!(store.record(&low, &round(50_000 + i * 500, 100_000 + i * 1_000, 300_000)));
        assert!(store.record(
            &high,
            &round(200_000 + i * 500, 400_000 + i * 1_000, 900_000)
        ));
    }
    assert_eq!(store.bucket_count(), 2);

    let l = store.snapshot(&low);
    assert_eq!(
        l.ttft,
        Some(Summary {
            samples: 4,
            p50_us: 50_500,
            p95_us: 51_500
        })
    );
    assert_eq!(
        l.ttfa,
        Some(Summary {
            samples: 4,
            p50_us: 101_000,
            p95_us: 103_000
        })
    );
    assert_eq!(
        l.response,
        Some(Summary {
            samples: 4,
            p50_us: 300_000,
            p95_us: 300_000
        })
    );
    let h = store.snapshot(&high);
    assert_eq!(
        h.ttft,
        Some(Summary {
            samples: 4,
            p50_us: 200_500,
            p95_us: 201_500
        })
    );
    assert_eq!(
        h.ttfa,
        Some(Summary {
            samples: 4,
            p50_us: 401_000,
            p95_us: 403_000
        })
    );
    for untouched in [functions, amr, m4] {
        assert_eq!(store.snapshot(&untouched), StageTiming::default());
    }
}

#[test]
fn image_load_tiers_follow_configured_bounds() {
    let tiers = ImageTiers::default();
    assert_eq!(tiers.tiers(), 3);
    assert_eq!(
        tiers.bounds(),
        &[ImageLoad::new(0, 0), ImageLoad::new(2, 4_000_000)]
    );
    let none = tiers.tier(ImageLoad::new(0, 0));
    let light = tiers.tier(ImageLoad::new(1, 2_073_600));
    let heavy = tiers.tier(ImageLoad::new(3, 1_000));
    assert_eq!((none.index(), light.index(), heavy.index()), (0, 1, 2));
    assert_eq!(tiers.tier(ImageLoad::default()), none);
    assert_eq!(tiers.tier(ImageLoad::new(2, 4_000_000)), light);
    assert_eq!(tiers.tier(ImageLoad::new(2, 4_000_001)), heavy);
    assert_eq!(tiers.tier(ImageLoad::new(3, 4_000_000)), heavy);

    // Configured bounds replace the defaults; an empty list is one open tier.
    let custom = ImageTiers::new([ImageLoad::new(1, 100), ImageLoad::new(4, 10_000)]);
    assert_eq!(custom.tiers(), 3);
    assert_eq!(custom.tier(ImageLoad::new(1, 100)).index(), 0);
    assert_eq!(custom.tier(ImageLoad::new(1, 101)).index(), 1);
    assert_eq!(custom.tier(ImageLoad::new(2, 50)).index(), 1);
    assert_eq!(custom.tier(ImageLoad::new(4, 10_000)).index(), 1);
    assert_eq!(custom.tier(ImageLoad::new(5, 1)).index(), 2);
    assert_eq!(ImageTiers::new([]).tiers(), 1);

    assert_eq!(
        ImageLoad::from_sizes([(1920, 1080), (640, 480)]),
        ImageLoad::new(2, 2_380_800)
    );
    assert_eq!(ImageLoad::from_sizes([]), ImageLoad::default());
    assert_eq!(
        ImageLoad::from_sizes([(u64::MAX, u64::MAX)]),
        ImageLoad::new(1, u64::MAX)
    );

    // Tiers are part of the bucket key, so their quantiles stay apart.
    let mut store = TimelineStore::new(config(8, 2));
    let text = store.key(
        "deepseek-flash",
        "official",
        Effort::None,
        Protocol::Functions,
        ImageLoad::new(0, 0),
    );
    let one_frame = store.key(
        "deepseek-flash",
        "official",
        Effort::None,
        Protocol::Functions,
        ImageLoad::new(1, 2_073_600),
    );
    let three_frames = store.key(
        "deepseek-flash",
        "official",
        Effort::None,
        Protocol::Functions,
        ImageLoad::new(3, 2_073_600),
    );
    assert_eq!(text.image_tier, none);
    assert_eq!(one_frame.image_tier, light);
    assert_eq!(three_frames.image_tier, heavy);
    for ttfa in [100_000, 110_000] {
        assert!(store.record(&one_frame, &round(50_000, ttfa, 300_000)));
    }
    for ttfa in [500_000, 510_000] {
        assert!(store.record(&three_frames, &round(50_000, ttfa, 900_000)));
    }
    assert_eq!(
        store.snapshot(&one_frame).ttfa,
        Some(Summary {
            samples: 2,
            p50_us: 100_000,
            p95_us: 110_000
        })
    );
    assert_eq!(
        store.snapshot(&three_frames).ttfa,
        Some(Summary {
            samples: 2,
            p50_us: 500_000,
            p95_us: 510_000
        })
    );
    assert_eq!(store.snapshot(&text), StageTiming::default());
    assert_eq!(store.bucket_count(), 2);
}

#[test]
fn insufficient_samples_stay_unknown() {
    let mut store = TimelineStore::new(config(8, 5));
    let k = key(&store, "deepseek-flash", "official", Effort::None);
    for i in 0..4u64 {
        assert!(store.record(&k, &round(50_000 + i * 1_000, 100_000 + i * 1_000, 200_000)));
    }
    assert_eq!(store.snapshot(&k), StageTiming::default());
    assert_eq!(store.overrun_us(&k, 50), None);
    assert_eq!(
        store.forecast(&k, Round::Model(periodic()), 0, 900_000, 10),
        RoundForecast::default()
    );
    assert_eq!(store.bucket_count(), 1);

    assert!(store.record(&k, &round(54_000, 104_000, 200_000)));
    let t = store.snapshot(&k);
    assert_eq!(
        t.ttft,
        Some(Summary {
            samples: 5,
            p50_us: 52_000,
            p95_us: 54_000
        })
    );
    assert_eq!(
        t.ttfa,
        Some(Summary {
            samples: 5,
            p50_us: 102_000,
            p95_us: 104_000
        })
    );
    assert_eq!(
        t.response,
        Some(Summary {
            samples: 5,
            p50_us: 200_000,
            p95_us: 200_000
        })
    );
    assert_eq!(t.net_rtt, None);

    // A full buffer drops its oldest sample.
    let mut ring = TimelineStore::new(config(4, 4));
    let k = key(&ring, "deepseek-flash", "official", Effort::None);
    for i in 0..6u64 {
        assert!(ring.record(&k, &round(0, 100_000 + i * 1_000, 0)));
    }
    assert_eq!(
        ring.snapshot(&k).ttfa,
        Some(Summary {
            samples: 4,
            p50_us: 103_000,
            p95_us: 105_000
        })
    );
}

#[test]
fn rtt_is_known_only_for_new_connections() {
    let mut store = TimelineStore::new(config(8, 2));
    let k = key(&store, "deepseek-flash", "official", Effort::None);
    // Two rounds on a reused connection: no handshake timestamp.
    for _ in 0..2 {
        assert!(store.record(
            &k,
            &RoundTimeline {
                sent_us: Some(0),
                first_byte_us: Some(90_000),
                first_token_us: Some(120_000),
                round_end_us: Some(300_000),
                ..Default::default()
            }
        ));
    }
    let t = store.snapshot(&k);
    assert_eq!(t.net_rtt, None);
    assert_eq!(
        t.ttft,
        Some(Summary {
            samples: 2,
            p50_us: 120_000,
            p95_us: 120_000
        })
    );

    // Two rounds on new connections: 40 ms and 60 ms of handshake.
    for connected in [40_000, 60_000] {
        assert!(store.record(
            &k,
            &RoundTimeline {
                sent_us: Some(0),
                connected_us: Some(connected),
                first_byte_us: Some(connected + 50_000),
                first_token_us: Some(120_000),
                round_end_us: Some(300_000),
                ..Default::default()
            }
        ));
    }
    assert_eq!(
        store.snapshot(&k).net_rtt,
        Some(Summary {
            samples: 2,
            p50_us: 20_000,
            p95_us: 30_000
        })
    );
}

#[test]
fn bucket_forecast_respects_period_expiry_and_remaining() {
    let mut store = TimelineStore::new(config(8, 2));
    let k = key(&store, "deepseek-flash", "official", Effort::None);
    // TTFT 120 ms / 320 ms, TTFA 250 ms / 350 ms.
    assert!(store.record(&k, &round(120_000, 250_000, 350_000)));
    assert!(store.record(&k, &round(320_000, 350_000, 550_000)));
    let model = Round::Model(periodic());

    // Period and phase: slots at 100 ms, 200 ms, ... strictly before now + delay.
    let f = store.forecast(&k, model, 0, 900_000, 10);
    assert_eq!(f.before_token, Some((1, 3)));
    assert_eq!(f.before_action, Some((2, 3)));
    assert_eq!(
        store
            .forecast(&k, model, 250_000, 900_000, 10)
            .before_action,
        Some((2, 3))
    );

    // Expiry caps the window.
    let f = store.forecast(&k, model, 0, 150_000, 10);
    assert_eq!(f.before_token, Some((1, 1)));
    assert_eq!(f.before_action, Some((1, 1)));

    // Remaining fires cap the count.
    assert_eq!(
        store.forecast(&k, model, 0, 900_000, 1).before_token,
        Some((1, 1))
    );
    assert_eq!(
        store.forecast(&k, model, 0, 900_000, 2).before_action,
        Some((2, 2))
    );

    // A one-shot trigger fires at most once.
    let once = Round::Model(Schedule::Once { due_us: 260_000 });
    assert_eq!(
        store.forecast(&k, once, 0, 900_000, 10).before_action,
        Some((0, 1))
    );

    // Condition, program and event triggers are unknown.
    for round in [
        Round::Condition,
        Round::Program,
        Round::Model(Schedule::Event),
    ] {
        assert_eq!(
            store.forecast(&k, round, 0, 900_000, 10),
            RoundForecast::default()
        );
    }

    // So is a bucket that was never recorded.
    let other = key(&store, "deepseek-flash", "official", Effort::Max);
    assert_eq!(
        store.forecast(&other, model, 0, 900_000, 10),
        RoundForecast::default()
    );
}

#[test]
fn overrun_uses_the_same_bucket_p95() {
    let mut store = TimelineStore::new(config(8, 2));
    let fast = key(&store, "deepseek-flash", "official", Effort::None);
    let slow = key(&store, "deepseek-flash", "official", Effort::High);
    let idle = key(&store, "deepseek-flash", "official", Effort::Max);
    assert_eq!(store.overrun_us(&fast, 250), None);
    for ttfa in [200_000, 300_000] {
        assert!(store.record(&fast, &round(100_000, ttfa, 400_000)));
    }
    for ttfa in [500_000, 700_000] {
        assert!(store.record(&slow, &round(100_000, ttfa, 900_000)));
    }
    assert_eq!(store.overrun_us(&fast, 250), Some(50_000));
    assert_eq!(store.overrun_us(&fast, 300), Some(0));
    assert_eq!(store.overrun_us(&fast, 0), Some(300_000));
    assert_eq!(store.overrun_us(&slow, 250), Some(450_000));
    assert_eq!(store.overrun_us(&idle, 250), None);
}

#[test]
fn series_keeps_the_latest_samples_and_uses_nearest_rank() {
    let mut s = Series::new(4);
    assert!(s.is_empty());
    assert_eq!(s.snapshot(1), None);
    for v in [50, 10, 40, 20, 30] {
        s.push(v);
    }
    assert_eq!(s.len(), 4);
    // The oldest sample (50) was overwritten by 30, leaving 10, 20, 30, 40.
    let expected = Some(Summary {
        samples: 4,
        p50_us: 20,
        p95_us: 40,
    });
    assert_eq!(s.snapshot(1), expected);
    assert_eq!(s.snapshot(4), expected);
    assert_eq!(s.snapshot(5), None);

    let mut twenty = Series::new(20);
    for v in 1..=20 {
        twenty.push(v);
    }
    assert_eq!(
        twenty.snapshot(20),
        Some(Summary {
            samples: 20,
            p50_us: 10,
            p95_us: 19
        })
    );
}

#[test]
fn store_and_legacy_window_agree_on_the_same_rounds() {
    let mut window = Window::new(8);
    let mut store = TimelineStore::new(config(8, 1));
    let k = key(&store, "deepseek-flash", "official", Effort::None);
    for (sent, first, action, done) in [
        (0, Some(120_000), Some(250_000), 350_000),
        (10, None, Some(400_000), 500_000),
        (20, Some(300_000), None, 450_000),
    ] {
        assert!(window.record_action(sent, first, action, done));
        assert!(store.record(
            &k,
            &RoundTimeline {
                sent_us: Some(sent),
                first_token_us: first,
                first_action_us: action,
                round_end_us: Some(done),
                ..Default::default()
            }
        ));
    }
    let w = window.snapshot();
    let s = store.snapshot(&k);
    assert_eq!(w.ttft, s.ttft);
    assert_eq!(w.ttfa, s.ttfa);
    assert_eq!(w.response, s.response);
    assert_eq!(s.net_rtt, None);
    assert_eq!(s.device_commit, None);
    assert_eq!(s.capture_prep, None);
    assert_eq!(s.effect_observed, None);
}
