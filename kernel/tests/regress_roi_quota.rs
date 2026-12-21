//! The per-frame ROI cache byte quota must hold at the boundary: no underflow, no
//! wrap-around, and cached entries stay readable.
use hyperreactor_kernel::{frames::FramePool, roi::Roi};
use std::io;

#[test]
fn roi_cache_quota_holds_on_a_frame_larger_than_the_quota() {
    // 3840x4320 BGRA is 66_355_200 bytes. Two halves of 33_177_600 bytes fit the
    // 64 MiB quota and leave 753_664 bytes.
    let mut pool = FramePool::new(Roi::new(0, 0, 3840, 4320).unwrap(), 2).unwrap();
    pool.try_publish(1, |b| {
        b.fill(7);
        Ok(())
    })
    .unwrap();
    let f = pool.latest().unwrap();
    let top = Roi::new(0, 0, 3840, 2160).unwrap();
    let bottom = Roi::new(0, 2160, 3840, 2160).unwrap();
    assert_eq!(f.isolated_roi(top).unwrap().bytes().len(), 33_177_600);
    assert_eq!(f.isolated_roi(bottom).unwrap().bytes().len(), 33_177_600);
    let small = Roi::new(0, 0, 100, 100).unwrap();
    assert_eq!(f.isolated_roi(small).unwrap().bytes().len(), 40_000);
    // 66_395_200 bytes are cached, so 4_000_000 more exceed the quota.
    let too_big = Roi::new(0, 0, 1000, 1000).unwrap();
    assert_eq!(
        f.isolated_roi(too_big).unwrap_err().kind(),
        io::ErrorKind::QuotaExceeded
    );
    // The quota never wraps: the smallest region still fits the remaining budget.
    assert!(f.isolated_roi(Roi::new(0, 0, 1, 1).unwrap()).is_ok());
    assert_eq!(f.isolated_roi(top).unwrap().bytes()[0], 7);
    assert_eq!(f.isolated_roi(bottom).unwrap().bytes()[0], 7);
}
