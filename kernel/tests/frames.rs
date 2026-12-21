use hyperreactor_kernel::{frames::FramePool, roi::Roi};
use std::{io, thread};

#[test]
fn saturation_and_failed_fill_preserve_latest() {
    let bounds = Roi::new(-2, 0, 4, 2).unwrap();
    assert!(FramePool::new(bounds, 1).is_err());
    let mut p = FramePool::new(bounds, 3).unwrap();
    assert!(p.latest().is_none());
    let publish = |p: &mut FramePool, n: u8| {
        p.try_publish(n as u64, |b| {
            b.fill(n);
            Ok(())
        })
        .unwrap()
    };
    publish(&mut p, 1);
    let a = p.latest().unwrap();
    publish(&mut p, 2);
    let b = p.latest().unwrap();
    publish(&mut p, 3);
    assert_eq!(p.try_publish(4, |_| panic!()).unwrap(), None);
    assert_eq!(p.dropped(), 1);
    assert_eq!(a.bytes(), &[1; 32]);
    assert_eq!(b.bytes(), &[2; 32]);
    drop(b);
    assert!(
        p.try_publish(5, |b| {
            b[0] = 9;
            Err(io::ErrorKind::Interrupted.into())
        })
        .is_err()
    );
    assert_eq!(p.latest().unwrap().bytes(), &[3; 32]);
    assert_eq!(publish(&mut p, 6), Some(4));
    let frame = p.latest().unwrap();
    assert_eq!(frame.captured_us(), 6);
    let rows: Vec<_> = frame
        .rows(Roi::new(-1, 0, 2, 2).unwrap())
        .unwrap()
        .collect();
    assert_eq!(rows[1].as_ptr(), frame.bytes()[20..].as_ptr());
    assert_eq!(rows[0], &[6; 8]);
}

#[test]
fn concurrent_snapshots_never_tear() {
    let mut p = FramePool::new(Roi::new(0, 0, 64, 64).unwrap(), 6).unwrap();
    thread::scope(|s| {
        let mut writers = Vec::new();
        for _ in 0..4 {
            let (tx, rx) = std::sync::mpsc::sync_channel::<hyperreactor_kernel::frames::Frame>(1);
            writers.push(tx);
            s.spawn(move || {
                let mut seen = 0;
                for f in rx {
                    assert!(f.bytes().iter().all(|&n| n == f.sequence() as u8));
                    seen += 1;
                }
                assert!(seen > 0);
            });
        }
        let mut n = 1u64;
        for _ in 0..10000 {
            if p.try_publish(n, |b| {
                b.fill(n as u8);
                Ok(())
            })
            .unwrap()
            .is_some()
            {
                let f = p.latest().unwrap();
                for tx in &writers {
                    let _ = tx.try_send(f.clone());
                }
                n += 1;
            }
        }
    });
}

#[test]
fn concurrent_crop_shared_once_and_detached_from_source() {
    let mut pool = FramePool::new(Roi::new(-10, -1, 5, 4).unwrap(), 2).unwrap();
    let region = Roi::new(-9, 0, 2, 2).unwrap();
    pool.try_publish(71, |buf| {
        for (i, p) in buf.iter_mut().enumerate() {
            *p = i as u8;
        }
        Ok(())
    })
    .unwrap();
    let frame = pool.latest().unwrap();
    let start = std::sync::Barrier::new(8);
    let crops = thread::scope(|s| {
        let jobs: Vec<_> = (0..8)
            .map(|_| {
                s.spawn(|| {
                    start.wait();
                    frame.isolated_roi(region).unwrap()
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    let bytes = crops[0].bytes();
    assert!(crops.iter().all(|f| f.bytes().as_ptr() == bytes.as_ptr()
        && f.bounds() == region
        && f.captured_us() == 71));
    assert_eq!(
        bytes,
        [
            24, 25, 26, 27, 28, 29, 30, 31, 44, 45, 46, 47, 48, 49, 50, 51
        ]
    );
    assert_ne!(bytes.as_ptr(), frame.bytes()[24..].as_ptr());
    assert_ne!(
        frame
            .isolated_roi(Roi::new(-8, 0, 2, 2).unwrap())
            .unwrap()
            .bytes(),
        bytes
    );
    assert!(frame.isolated_roi(Roi::new(-11, 0, 2, 2).unwrap()).is_err());
    drop(frame);
    for i in 2..=3 {
        assert_eq!(
            pool.try_publish(i, |b| {
                b.fill(90);
                Ok(())
            })
            .unwrap(),
            Some(i)
        );
    }
    let other = pool.latest().unwrap().isolated_roi(region).unwrap();
    assert_eq!(other.bytes(), &[90; 16]);
    assert_eq!(bytes[0], 24);
}

#[test]
fn bounded_roi_cache_never_falls_back_to_the_full_frame() {
    let mut pool = FramePool::new(Roi::new(0, 0, 18, 1).unwrap(), 2).unwrap();
    pool.try_publish(1, |b| {
        b.fill(55);
        Ok(())
    })
    .unwrap();
    let f = pool.latest().unwrap();
    for x in 0..16 {
        f.isolated_roi(Roi::new(x, 0, 1, 1).unwrap()).unwrap();
    }
    assert_eq!(
        f.isolated_roi(Roi::new(16, 0, 1, 1).unwrap())
            .unwrap_err()
            .kind(),
        io::ErrorKind::QuotaExceeded
    );
    assert_eq!(
        f.isolated_roi(Roi::new(0, 0, 1, 1).unwrap())
            .unwrap()
            .bytes(),
        &[55; 4]
    );
}
