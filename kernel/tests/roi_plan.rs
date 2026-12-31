use hyperreactor_kernel::{
    Decision, Kernel, Rights,
    frames::{FramePool, RoiReserve},
    programs::*,
    roi::Roi,
    triggers::*,
};
use std::time::{Duration, Instant};
fn config(k: &mut Kernel, id: u64) -> Trigger {
    let rights = Rights::FIRE | Rights::RUN;
    assert!(k.install_program(
        id,
        Limits {
            rights,
            concurrency: 1.try_into().unwrap(),
            pending_per_trigger: 2.try_into().unwrap(),
            default: Policy::Ordered
        }
    ));
    Trigger {
        target: Target::Program(id),
        source: Source::Signal,
        expires_us: 100,
        max_fires: 2.try_into().unwrap(),
        policy: None,
    }
}
fn rect(x: i32, y: i32, w: u32, h: u32) -> Roi {
    Roi::new(x, y, w, h).unwrap()
}

#[test]
fn overlap_containment_and_duplicate_share_only_authorized_pixels() {
    let mut k = Kernel::new(5);
    let sender = k.register(4, Rights::ALL).unwrap();
    let a = k.dispatch(sender).unwrap();
    let regions = [
        rect(-3, 0, 6, 5),
        rect(0, 1, 6, 3),
        rect(-2, 1, 1, 2),
        rect(-3, 0, 6, 5),
    ];
    let mut handles = vec![];
    for (i, r) in regions.iter().enumerate() {
        let cfg = config(&mut k, 17 + i as u64);
        handles.push(
            k.register_roi_trigger(i, Rights::FIRE | Rights::RUN, cfg, *r)
                .unwrap(),
        );
    }
    let plan = k.roi_plan(&handles).unwrap();
    assert!(plan.split());
    let inventory = plan.inventory();
    let reserve = RoiReserve::start(&inventory).unwrap();
    let mut pool = FramePool::new(rect(-3, 0, 9, 5), 2).unwrap();
    pool.set_reserve(Some(reserve.clone()));
    pool.try_publish(1, |b| {
        for (i, px) in b.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.fill(i as u8)
        }
        Ok(())
    })
    .unwrap();
    let start = Instant::now();
    while reserve.ready() != inventory.len() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::yield_now();
    }
    assert!(
        k.signal(&a, handles[0], 1, |_, _| true, || panic!())
            .is_none()
    );
    let too_small = k
        .frame_ref(&a, &pool)
        .unwrap()
        .restrict(regions[2])
        .unwrap();
    assert!(
        k.call(
            &a,
            handles[0],
            (serde_json::Value::Null, too_small),
            1,
            |_, _| true,
            || panic!()
        )
        .is_none()
    );
    let mut seen = [None; 45];
    let mut turns = Vec::new();
    for (i, &h) in handles.iter().enumerate() {
        let r = k.frame_ref(&a, &pool).unwrap();
        let (turn, _) = k
            .call(
                &a,
                h,
                (serde_json::Value::Null, r),
                1,
                |_, _| true,
                || panic!(),
            )
            .unwrap();
        k.enqueue_program(Invocation { turn, event: 0 }).unwrap();
        let mut t = k.next_program(17 + i as u64, 1, |_| panic!()).unwrap().turn;
        assert!(k.received_frame(&t).is_none());
        let tiles = k.received_tiles(&mut t, &plan).unwrap();
        let mut pixels = vec![];
        for tile in tiles {
            for px in tile.bytes().as_chunks::<4>().0 {
                let n = px[0] as usize;
                assert_eq!(*seen[n].get_or_insert(px.as_ptr()), px.as_ptr());
                pixels.push(n);
            }
        }
        pixels.sort();
        let expected: Vec<_> = pool
            .latest()
            .unwrap()
            .rows(regions[i])
            .unwrap()
            .flat_map(|row| row.as_chunks::<4>().0.iter().map(|p| p[0] as usize))
            .collect();
        assert_eq!(pixels, expected);
        turns.push(t);
    }
    assert_eq!(seen.iter().flatten().count(), 39);
    assert_eq!(reserve.hits(), inventory.len());
    assert!(k.revoke(None, handles[0], Rights::RUN, |_, _, _| true));
    assert!(k.received_tiles(&mut turns[0], &plan).is_err());
    assert!(k.received_tiles(&mut turns[1], &plan).is_ok());
    assert!(k.revoke(None, sender, Rights::VIEW, |_, _, _| true));
    for mut turn in turns {
        assert!(k.received_tiles(&mut turn, &plan).is_err());
        k.finish(turn, Decision::Renew);
    }
    k.finish(a, Decision::Renew);
}

#[test]
fn excessive_fragmentation_uses_exact_rectangles_and_never_expands() {
    let mut k = Kernel::new(8);
    let mut handles = vec![];
    for i in 0..8 {
        let cfg = config(&mut k, 17 + i);
        let r = if i < 4 {
            rect(2 * i as i32, 0, 1, 9)
        } else {
            rect(0, 2 * (i as i32 - 4), 9, 1)
        };
        handles.push(
            k.register_roi_trigger(i as usize, Rights::FIRE | Rights::RUN, cfg, r)
                .unwrap(),
        );
    }
    let plan = k.roi_plan(&handles).unwrap();
    assert!(!plan.split());
    assert_eq!(plan.inventory().len(), 8);
    for region in plan.inventory() {
        assert_eq!(plan.parts(region).unwrap().collect::<Vec<_>>(), [region]);
    }
}

#[test]
fn unmatched_size_falls_back_and_spares_are_bounded() {
    let r = rect(0, 0, 2, 2);
    let reserve = RoiReserve::start(&[r]).unwrap();
    assert!(RoiReserve::start(&[rect(0, 0, 4096, 4096); 3]).is_err());
    let mut pool = FramePool::new(r, 2).unwrap();
    pool.set_reserve(Some(reserve.clone()));
    pool.try_publish(0, |b| {
        b.fill(9);
        Ok(())
    })
    .unwrap();
    let f = pool
        .latest()
        .unwrap()
        .isolated_roi(rect(0, 0, 1, 1))
        .unwrap();
    assert_eq!(f.bytes(), &[9; 4]);
    assert_eq!(reserve.hits(), 0);
}

#[test]
fn plan_accepts_sixteen_regions_and_rejects_empty_or_seventeen() {
    use hyperreactor_kernel::roi::RoiPlan;
    assert!(RoiPlan::new(&[]).is_none());
    let disjoint: Vec<_> = (0..16).map(|i| rect(i * 2, 0, 2, 1)).collect();
    let plan = RoiPlan::new(&disjoint).unwrap();
    assert!(!plan.split());
    assert_eq!(plan.inventory(), disjoint);
    for &region in &disjoint {
        assert_eq!(
            plan.parts(region).unwrap().collect::<Vec<_>>(),
            vec![region]
        );
    }
    let shared = rect(-4, 7, 9, 3);
    let identical = [shared; 16];
    let plan = RoiPlan::new(&identical).unwrap();
    assert!(plan.split());
    assert_eq!(plan.inventory(), vec![shared]);
    for &region in &identical {
        assert_eq!(
            plan.parts(region).unwrap().collect::<Vec<_>>(),
            vec![shared]
        );
    }
    assert!(plan.parts(rect(0, 0, 1, 1)).is_none());
    let seventeen: Vec<_> = (0..17).map(|i| rect(i * 2, 0, 2, 1)).collect();
    assert!(RoiPlan::new(&seventeen).is_none());
}
