//! Every page taken from the reserve is refilled, so a long-lived pool keeps its
//! inventory instead of shrinking one frame at a time.
use hyperreactor_kernel::{
    frames::{FramePool, RoiReserve},
    roi::Roi,
};
use std::time::{Duration, Instant};

fn wait_ready(reserve: &RoiReserve, n: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while reserve.ready() < n {
        assert!(
            Instant::now() < deadline,
            "inventory did not recover: {} of {n}",
            reserve.ready()
        );
        std::thread::yield_now();
    }
}

#[test]
fn inventory_recovers_after_every_page_is_taken() {
    let regions = [
        Roi::new(0, 0, 64, 64).unwrap(),
        Roi::new(0, 0, 32, 32).unwrap(),
    ];
    let reserve = RoiReserve::start(&regions).unwrap();
    wait_ready(&reserve, regions.len());
    let mut pool = FramePool::new(Roi::new(0, 0, 64, 64).unwrap(), 2).unwrap();
    pool.set_reserve(Some(reserve.clone()));
    for frame in 1..=64u64 {
        pool.try_publish(frame, |b| {
            b.fill(frame as u8);
            Ok(())
        })
        .unwrap();
        let f = pool.latest().unwrap();
        for region in regions {
            let crop = f.isolated_roi(region).unwrap();
            assert_eq!(crop.bytes()[0], frame as u8);
        }
        wait_ready(&reserve, regions.len());
    }
    assert_eq!(reserve.failures(), 0);
    assert_eq!(reserve.hits(), 128);
}
