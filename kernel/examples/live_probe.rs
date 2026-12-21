use hyperreactor_kernel::{
    Decision, Kernel, Rights,
    frames::FramePool,
    history::SqlProgram,
    inference::Protocol,
    prompt::{CachePoint, Feed, Kind},
    roi::Roi,
    timing::Window,
    tracking::{Method, Policy, State, Tracker},
    vision::{Icon, Match},
};
use std::{hint::black_box, sync::Arc, time::Instant};
fn stats(label: &str, mut v: Vec<u128>) {
    v.sort_unstable();
    println!(
        "{} ns p50={} p95={}",
        label,
        v[v.len() / 2],
        v[v.len() * 95 / 100]
    );
}
fn main() {
    let mut k = Kernel::new(2);
    let a = k.register(0, Rights::ALL).unwrap();
    let b = k.register(1, Rights::ALL).unwrap();
    let cp = CachePoint::committed(vec![], vec![], Protocol::Functions).unwrap();
    k.bind_prompt(a, cp, vec![]);
    let mut sql = SqlProgram::new(
        a,
        b,
        1,
        8,
        "SELECT json_extract(body,'$.content') FROM items ORDER BY cp DESC,pos DESC LIMIT 1",
        vec![],
    )
    .unwrap();
    let feed = Feed {
        id: 1,
        kind: Kind::Text,
        pre_roll_us: 0,
    };
    let mut w = Window::new(10);
    let (mut refresh, mut reads) = (vec![], vec![]);
    for i in 0..1100 {
        let t = k.dispatch(a).unwrap();
        let s = k.open_stream(t, i).unwrap();
        k.close_stream(s, i).unwrap();
        let mut t = k.collect_stream(s, &mut w).unwrap().unwrap();
        let p = k
            .commit_branch(
                &mut t,
                vec![serde_json::json!({"role":"assistant","content":format!("event {i}")})],
            )
            .unwrap();
        k.finish(t, Decision::Renew);
        let start = Instant::now();
        sql.publish(&p).unwrap();
        let elapsed = start.elapsed().as_nanos();
        let start = Instant::now();
        for _ in 0..128 {
            black_box(sql.sample(b, feed, sql.revision()).unwrap());
        }
        let read = start.elapsed().as_nanos() / 128;
        if i >= 100 {
            refresh.push(elapsed);
            reads.push(read)
        }
    }
    stats("commit refresh", refresh);
    stats("read (batch means)", reads);
    let patch: Vec<u8> = (0..16 * 16 * 4)
        .map(|i| ((i * 7 + 151) % 251) as u8)
        .collect();
    let icon = Arc::new(Icon::bgra(16, 16, patch.clone(), 2).unwrap());
    for (w, h) in [(128, 128), (320, 180), (640, 360)] {
        let area = Roi::new(-100, 0, w, h).unwrap();
        let mut pool = FramePool::new(area, 2).unwrap();
        pool.try_publish(10, |bytes| {
            let mut seed = 13u32;
            for v in bytes.iter_mut() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *v = (seed >> 24) as u8
            }
            for y in 0..16 {
                let base = ((h as usize / 2 + y) * w as usize + w as usize / 2) * 4;
                bytes[base..base + 64].copy_from_slice(&patch[y * 64..(y + 1) * 64]);
            }
            Ok(())
        })
        .unwrap()
        .unwrap();
        let frame = pool.latest().unwrap();
        let mut latency = vec![];
        let mut verify = vec![];
        for n in 0..220 {
            let start = Instant::now();
            let Match::Unique(hit) = icon.locate(black_box(&frame), area).unwrap() else {
                panic!()
            };
            let elapsed = start.elapsed().as_nanos();
            let start = Instant::now();
            for _ in 0..32 {
                black_box(icon.recheck(hit, black_box(&frame), 11, 10).unwrap());
            }
            let v = start.elapsed().as_nanos() / 32;
            if n >= 20 {
                latency.push(elapsed);
                verify.push(v)
            }
        }
        stats(&format!("{w}x{h}"), latency);
        stats("recheck (batch means)", verify);
        let mut tracker = Tracker::start(
            a,
            icon.clone(),
            area,
            &frame,
            area.desktop(w / 2 + 8, h / 2 + 8).unwrap(),
            Policy {
                speed_px_s: 500,
                max_gap_us: 50000,
                max_age_us: 20000,
                max_error_px: 10,
            },
            Method::ConstantVelocity,
            None,
        )
        .unwrap();
        drop(frame);
        let mut follow = Vec::new();
        let mut baseline = Vec::new();
        for i in 1..=220 {
            pool.try_publish(10 + i * 10000, |bytes| {
                bytes.fill(0);
                for y in 0..16 {
                    let x = w as usize / 2 + 8 - (i as usize % 16).abs_diff(8);
                    let base = ((h as usize / 2 + y) * w as usize + x) * 4;
                    bytes[base..base + 64].copy_from_slice(&patch[y * 64..(y + 1) * 64]);
                }
                Ok(())
            })
            .unwrap()
            .unwrap();
            let frame = pool.latest().unwrap();
            let scan = || {
                let start = Instant::now();
                let hit = icon.locate(black_box(&frame), area);
                let elapsed = start.elapsed().as_nanos();
                assert!(matches!(hit, Some(Match::Unique(_))));
                elapsed
            };
            let before = (i % 2 == 0).then(scan);
            let start = Instant::now();
            let state = tracker.observe(black_box(&frame));
            let elapsed = start.elapsed().as_nanos();
            let single = before.unwrap_or_else(scan);
            assert_eq!(state, State::Visible);
            if i > 20 {
                baseline.push(single);
                follow.push(elapsed);
            }
        }
        stats("moving icon scan only", baseline);
        stats("moving icon scan + tracking", follow);
    }
}
