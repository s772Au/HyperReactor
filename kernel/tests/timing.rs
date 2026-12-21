use hyperreactor_kernel::timing::*;
#[test]
fn sliding_latency_and_unknown_first_token() {
    let mut w = Window::new(2);
    assert_eq!(w.snapshot().response, None);
    assert!(!w.record(5, Some(4), 10));
    assert!(!w.record(5, Some(12), 10));
    assert!(w.record(10, Some(11), 12));
    assert!(w.record(10, None, 360));
    assert!(w.record(10, Some(130), 460));
    let t = w.snapshot();
    assert_eq!(t.ttft.unwrap().samples, 1);
    assert_eq!(
        t.response.unwrap(),
        Summary {
            samples: 2,
            p50_us: 350,
            p95_us: 450
        }
    );
}

#[test]
fn phase_deadline_fire_cap_and_events() {
    let mut w = Window::new(8);
    w.record(0, Some(120000), 350000);
    w.record(0, Some(200000), 550000);
    let t = w.snapshot();
    let p = Schedule::Periodic {
        next_us: 100000,
        interval_us: 100000.try_into().unwrap(),
    };
    let f = p.forecast(0, 900000, 10, t);
    assert_eq!(f.before_first, Some((1, 1)));
    assert_eq!(f.before_done, Some((3, 5)));
    assert_eq!(p.forecast(0, 300000, 10, t).before_done, Some((2, 2)));
    assert_eq!(p.forecast(0, 900000, 1, t).before_done, Some((1, 1)));
    assert_eq!(p.forecast(250000, 900000, 10, t).before_done, Some((3, 5)));
    assert_eq!(Schedule::Event.forecast(0, 900000, 10, t).before_done, None);
    assert_eq!(
        Schedule::Once { due_us: 350000 }
            .forecast(0, 900000, 10, t)
            .before_done,
        Some((0, 1))
    );
}

#[test]
fn forecast_agrees_with_enumeration() {
    let mut w = Window::new(1);
    w.record(0, None, 13);
    let t = w.snapshot();
    for period in 1u64..9 {
        for now in 0u64..25 {
            for start in 0u64..12 {
                let p = Schedule::Periodic {
                    next_us: start,
                    interval_us: period.try_into().unwrap(),
                };
                let f = p.forecast(now, 22, 6, t);
                let expected = (start..22)
                    .step_by(period as usize)
                    .filter(|&at| at >= now && at < now + 13)
                    .take(6)
                    .count() as u64;
                assert_eq!(f.before_first, None);
                assert_eq!(f.before_done, Some((expected, expected)));
            }
        }
    }
}
