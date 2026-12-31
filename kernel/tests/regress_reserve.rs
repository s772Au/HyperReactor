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

#[test]
fn start_enforces_documented_item_page_and_total_caps() {
    let tiny = Roi::new(0, 0, 1, 1).unwrap();
    let full = Roi::new(0, 0, 4096, 4096).unwrap();
    let oversize = Roi::new(0, 0, 4097, 4096).unwrap();
    let kind = |regions: &[Roi]| {
        RoiReserve::start(regions)
            .err()
            .expect("inventory must be rejected")
            .kind()
    };
    assert_eq!(kind(&[tiny; 65]), std::io::ErrorKind::InvalidInput);
    assert_eq!(kind(&[oversize]), std::io::ErrorKind::InvalidInput);
    // Two exact 64 MiB pages fill the 128 MiB total, leaving no room for one more item.
    assert_eq!(kind(&[full, full, tiny]), std::io::ErrorKind::QuotaExceeded);
    let reserve = RoiReserve::start(&[tiny; 64]).unwrap();
    wait_ready(&reserve, 64);
    assert_eq!(reserve.ready(), 64);
    assert_eq!(reserve.failures(), 0);
}

#[test]
fn hint_inventory_caps_at_64_items_and_skips_oversized_regions() {
    let tiny = Roi::new(0, 0, 1, 1).unwrap();
    let oversize = Roi::new(0, 0, 8192, 8192).unwrap();
    assert!(RoiReserve::from_hints([tiny; 0]).unwrap().is_none());
    let skipped = RoiReserve::from_hints([oversize, tiny, tiny])
        .unwrap()
        .expect("hints after an oversized region must still be selected");
    wait_ready(&skipped, 2);
    assert_eq!(skipped.ready(), 2);
    assert_eq!(skipped.failures(), 0);
    let capped = RoiReserve::from_hints([tiny; 70])
        .unwrap()
        .expect("the first 64 hints are selected");
    wait_ready(&capped, 64);
    assert_eq!(capped.ready(), 64);
    assert_eq!(capped.failures(), 0);
}
