//! Synthetic target-set benchmark: no browser, no device, no network.
//!
//! The kernel, the dynamic ledger and the published set are the real ones;
//! the members are synthetic observations. Every sample is one call (or one
//! named group of calls); building the next observation and the correctness
//! checks are outside the timed section.
//!
//! The numbers are synthetic costs of the ledger and the kernel round. They
//! are not TTFA and say nothing about a real model or device.
//!
//! Run: `cargo run --offline --all-features --example bench_targets`
//! (`--release` for optimized numbers).

use hyperreactor_kernel::{
    Decision, Handle, Kernel, Rights,
    roi::Roi,
    targets::{
        Candidate, Disposition, LedgerLimits, Member, Observation, Receipt, Resolution, Scene,
        TargetSet, TaskKey,
    },
    tools::{Status, Submission, Ticket},
    tracking::Identity,
    triggers::{Event, Source, Target, Trigger},
};
use std::{
    hint::black_box,
    sync::{Arc, Mutex},
    time::Instant,
};

const MEMBERS: usize = 32;
/// The ledger accepts at most 256 members in one observation.
const CROWD: usize = 256;
const KEYS: usize = 32;
const WARMUP: usize = 50;
const CYCLES: usize = 2000;
/// Rounds of the lease-timeout measurement.
const ROUNDS: usize = 50;
/// Open leases per round of the lease-timeout measurement, one per kernel.
const LEASES: usize = 16;
const TICK_US: u64 = 1_000;
const LEASE_TTL_US: u64 = 100_000;
const TASK_TTL_US: u64 = 10_000_000;
const MAX_AGE_US: u64 = 1_000_000;
const TASK: TaskKey = TaskKey { scope: 1, id: 1 };

fn region() -> Roi {
    Roi::new(0, 0, 1920, 1080).unwrap()
}

fn fixture() -> (Kernel, Handle) {
    let mut kernel = Kernel::new(1);
    let handle = kernel
        .register_trigger(
            0,
            Rights::ALL,
            Trigger {
                target: Target::Program(90),
                source: Source::External,
                expires_us: u64::MAX,
                max_fires: u32::MAX.try_into().unwrap(),
                policy: None,
            },
        )
        .expect("slot 0");
    (kernel, handle)
}

fn identity(epoch: usize, index: usize) -> Identity {
    Identity {
        namespace: 1,
        object: epoch as u64 * 1000 + index as u64 + 1,
        generation: 1,
    }
}

fn bounds(index: usize) -> Roi {
    Roi::new(
        16 + (index % 16) as i32 * 64,
        16 + (index / 16) as i32 * 64,
        32,
        32,
    )
    .unwrap()
}

fn members(epoch: usize, count: usize) -> Vec<Member> {
    (0..count)
        .map(|index| Member {
            id: identity(epoch, index),
            bounds: bounds(index),
            visible: true,
        })
        .collect()
}

fn candidates(epoch: usize, count: usize) -> Vec<Candidate> {
    (0..count)
        .map(|index| Candidate {
            id: identity(epoch, index),
            bounds: bounds(index),
        })
        .collect()
}

/// Synthetic page: whatever it shows is the latest observation.
#[derive(Clone, Default)]
struct Page(Arc<Mutex<Option<Observation>>>);

impl Page {
    fn show(&self, version: u64, at: u64, epoch: usize, count: usize) {
        *self.0.lock().unwrap() = Some(Observation {
            scene: Scene {
                namespace: 1,
                epoch: epoch as u64,
            },
            version,
            captured_us: at,
            members: members(epoch, count),
        });
    }

    fn source(&self) -> impl Fn(u64) -> Option<Observation> + Send + Sync + 'static {
        let cell = self.0.clone();
        move |_| cell.lock().unwrap().clone()
    }
}

fn dynamic_set(page: &Page) -> TargetSet {
    TargetSet::with_source(
        region(),
        MAX_AGE_US,
        page.source(),
        LedgerLimits::new(LEASE_TTL_US, TASK_TTL_US),
    )
    .expect("dynamic set")
}

/// One row of the result table.
struct Row {
    label: String,
    samples: Vec<u64>,
}

impl Row {
    fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            samples: Vec::new(),
        }
    }

    fn print(&self) {
        let mut samples = self.samples.clone();
        samples.sort_unstable();
        let count = samples.len();
        if count == 0 {
            println!("{:<34} {:>8}", self.label, count);
            return;
        }
        let quantile = |percent: usize| {
            samples[(percent * count).div_ceil(100).max(1) - 1] as f64 / 1000.0
        };
        let total_us = samples.iter().sum::<u64>() as f64 / 1000.0;
        let per_s = count as f64 * 1_000_000.0 / total_us;
        println!(
            "{:<34} {:>8} {:>11.3} {:>11.3} {:>12.0}",
            self.label,
            count,
            quantile(50),
            quantile(99),
            per_s
        );
    }
}

fn timed<T>(call: impl FnOnce() -> T) -> (T, u64) {
    let start = Instant::now();
    let value = call();
    (value, start.elapsed().as_nanos() as u64)
}

/// Queue one dynamic any-click round.
fn queue_dynamic(
    kernel: &mut Kernel,
    handle: Handle,
    grant: &hyperreactor_kernel::targets::AnyMatching,
    task: TaskKey,
    now: u64,
) -> hyperreactor_kernel::tools::Stream {
    let turn = kernel
        .trigger(handle, Event::External, now, || panic!())
        .expect("a turn");
    kernel
        .program_any_click_dynamic(turn, grant, task, now, |_, _| true)
        .expect("a queued round")
}

/// One task key, one member consumed per cycle, a new scene every `count`
/// cycles: refresh, queue, reserve and dispatch, receipt, collect.
fn dynamic_cycles(label: &str, count: usize) -> Vec<Row> {
    let (mut kernel, handle) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page);
    let grant = set.grant(handle);
    let mut rows = [
        Row::new(format!("{label}/refresh")),
        Row::new(format!("{label}/kernel-queue")),
        Row::new(format!("{label}/reserve-dispatch")),
        Row::new(format!("{label}/receipt-consume")),
        Row::new(format!("{label}/kernel-collect")),
        Row::new(format!("{label}/cycle")),
    ];
    for cycle in 0..WARMUP + CYCLES {
        let now = 1_000_000 + cycle as u64 * TICK_US;
        let epoch = cycle / count;
        page.show(cycle as u64 + 1, now, epoch, count);

        let (refreshed, refresh) = timed(|| set.refresh(now));
        assert!(refreshed, "cycle {cycle}");
        let (stream, queue) = timed(|| queue_dynamic(&mut kernel, handle, &grant, TASK, now));
        let ((_, status), dispatch) = timed(|| {
            kernel
                .dispatch_next(|| now, |_, job, _| {
                    black_box(&job.action);
                    Submission::Complete
                })
                .expect("dispatch")
                .expect("a queued round")
        });
        assert_eq!(status, Status::Success, "cycle {cycle}");
        let (disposition, receipt) = timed(|| set.receipt(stream, Receipt::Success, now));
        assert_eq!(disposition, Disposition::Consumed, "cycle {cycle}");
        let (collected, collect) =
            timed(|| kernel.collect_program(stream, Decision::Renew).expect("collect").0);
        assert_eq!(collected, Status::Success, "cycle {cycle}");

        // Exactly one member of this scene is consumed per cycle.
        let stats = set.ledger_stats(TASK);
        assert_eq!(stats.consumed, cycle % count + 1, "cycle {cycle}");
        assert_eq!(stats.held, 0, "cycle {cycle}");
        if cycle >= WARMUP {
            let pieces = [refresh, queue, dispatch, receipt, collect];
            for (row, sample) in rows.iter_mut().zip(pieces.iter().copied()) {
                row.samples.push(sample);
            }
            rows[5].samples.push(pieces.iter().sum());
        }
    }
    Vec::from(rows)
}

/// `KEYS` task keys share one set. Every key consumes every member once per
/// scene, so a key's ledger grows to `MEMBERS` entries before it is confirmed.
fn task_keys() -> Vec<Row> {
    let (mut kernel, handle) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page);
    let grant = set.grant(handle);
    let per_scene = MEMBERS * KEYS;
    let mut rows = [
        Row::new("keys/kernel-queue"),
        Row::new("keys/reserve-dispatch"),
        Row::new("keys/receipt-consume"),
        Row::new("keys/kernel-collect"),
        Row::new("keys/cycle"),
        Row::new("keys/ledger-stats"),
        Row::new("keys/confirm-task"),
    ];
    for cycle in 0..WARMUP + CYCLES {
        let now = 1_000_000 + cycle as u64 * TICK_US;
        let epoch = cycle / per_scene;
        let key = TaskKey {
            scope: 1,
            id: (cycle % KEYS) as u64 + 1,
        };
        page.show(cycle as u64 + 1, now, epoch, MEMBERS);

        let (stream, queue) = timed(|| queue_dynamic(&mut kernel, handle, &grant, key, now));
        let ((_, status), dispatch) = timed(|| {
            kernel
                .dispatch_next(|| now, |_, job, _| {
                    black_box(&job.action);
                    Submission::Complete
                })
                .expect("dispatch")
                .expect("a queued round")
        });
        assert_eq!(status, Status::Success, "cycle {cycle}");
        let (disposition, receipt) = timed(|| set.receipt(stream, Receipt::Success, now));
        assert_eq!(disposition, Disposition::Consumed, "cycle {cycle}");
        let (collected, collect) =
            timed(|| kernel.collect_program(stream, Decision::Renew).expect("collect").0);
        assert_eq!(collected, Status::Success, "cycle {cycle}");

        // The key holds one more consumed member than a full key set earlier.
        let expected = (cycle % per_scene) / KEYS + 1;
        assert_eq!(set.ledger_stats(key).consumed, expected, "cycle {cycle}");
        if cycle >= WARMUP {
            let pieces = [queue, dispatch, receipt, collect];
            for (row, sample) in rows.iter_mut().zip(pieces.iter().copied()) {
                row.samples.push(sample);
            }
            rows[4].samples.push(pieces.iter().sum());
        }

        // At the end of a scene every key holds `MEMBERS` consumed members.
        if cycle % per_scene == per_scene - 1 {
            for id in 1..=KEYS as u64 {
                let key = TaskKey { scope: 1, id };
                let (stats, read) = timed(|| set.ledger_stats(key));
                assert_eq!(stats.consumed, MEMBERS, "key {id}");
                let (confirmed, confirm) = timed(|| set.confirm_task(key, now));
                assert!(confirmed, "key {id}");
                assert_eq!(set.ledger_stats(key).consumed, 0, "key {id}");
                rows[5].samples.push(read);
                rows[6].samples.push(confirm);
            }
        }
    }
    Vec::from(rows)
}

/// Leases: the in-flight path with a device report, then a sweep past the
/// lease TTL that quarantines every open reservation.
fn leases() -> Vec<Row> {
    let (mut kernel, handle) = fixture();
    let page = Page::default();
    let set = dynamic_set(&page);
    let grant = set.grant(handle);
    let mut rows = [
        Row::new("lease/dispatch-inflight"),
        Row::new("lease/device-report"),
        Row::new("lease/receipt-consume"),
        Row::new("lease/sweep-expired"),
        Row::new("lease/resolve-quarantine"),
    ];
    let mut version = 0u64;
    let mut now = 1_000_000u64;

    // Part 1: the device accepts the start, reports later, the host confirms.
    for cycle in 0..WARMUP + CYCLES {
        now += TICK_US;
        version += 1;
        page.show(version, now, cycle / MEMBERS, MEMBERS);
        let stream = queue_dynamic(&mut kernel, handle, &grant, TASK, now);
        let ((ticket, status), dispatch) = timed(|| {
            kernel
                .dispatch_next(|| now, |_, _, _| Submission::InFlight)
                .expect("dispatch")
                .expect("a queued round")
        });
        assert_eq!(status, Status::Running, "cycle {cycle}");
        // A device report alone consumes nothing: the member stays held.
        assert_eq!(set.ledger_stats(TASK).held, 1, "cycle {cycle}");
        let (reported, report) = timed(|| {
            kernel.job_done(ticket, true, now).expect("device report");
            kernel.collect_program(stream, Decision::Renew).expect("collect").0
        });
        assert_eq!(reported, Status::Success, "cycle {cycle}");
        // The members of earlier cycles stay consumed; this one is only held.
        assert_eq!(set.ledger_stats(TASK).consumed, cycle % MEMBERS, "cycle {cycle}");
        let (disposition, receipt) = timed(|| set.receipt(stream, Receipt::Success, now));
        assert_eq!(disposition, Disposition::Consumed, "cycle {cycle}");
        if cycle >= WARMUP {
            rows[0].samples.push(dispatch);
            rows[1].samples.push(report);
            rows[2].samples.push(receipt);
        }
    }

    // Part 2: `LEASES` leases of one key stay open past the TTL. One sweep
    // quarantines all of them; the host then releases each one. One kernel
    // dispatches one pointer effect at a time, so each lease is held by its
    // own kernel against the same set and the same key.
    let mut kernels: Vec<(Kernel, Handle)> = (0..LEASES).map(|_| fixture()).collect();
    let grants: Vec<_> = kernels
        .iter()
        .map(|(_, handle)| set.grant(*handle))
        .collect();
    for round in 0..ROUNDS {
        now += TICK_US;
        version += 1;
        page.show(version, now, 0, MEMBERS);
        let mut open: Vec<(hyperreactor_kernel::tools::Stream, Ticket)> = Vec::new();
        for (index, (kernel, handle)) in kernels.iter_mut().enumerate() {
            let stream = queue_dynamic(kernel, *handle, &grants[index], TASK, now);
            let (ticket, status) = kernel
                .dispatch_next(|| now, |_, _, _| Submission::InFlight)
                .expect("dispatch")
                .expect("a queued round");
            assert_eq!(status, Status::Running, "round {round}");
            open.push((stream, ticket));
        }
        assert_eq!(set.ledger_stats(TASK).held, LEASES, "round {round}");
        let expired = now + LEASE_TTL_US;
        let (swept, sweep) = timed(|| set.sweep(expired));
        assert_eq!(swept.quarantined, LEASES, "round {round}");
        assert_eq!(set.ledger_stats(TASK).quarantined, LEASES, "round {round}");
        rows[3].samples.push(sweep);
        // The reserved members are the first ones of the scene.
        for member in members(0, LEASES) {
            let (disposition, resolve) =
                timed(|| set.resolve_quarantine(TASK, member.id, Resolution::Released, expired));
            assert_eq!(disposition, Disposition::Released, "round {round}");
            rows[4].samples.push(resolve);
        }
        assert_eq!(set.ledger_stats(TASK).quarantined, 0, "round {round}");
        // The kernel rounds end without a device report of success.
        for ((kernel, _), (stream, ticket)) in kernels.iter_mut().zip(open) {
            kernel.job_done(ticket, false, expired).expect("device report");
            let status = kernel
                .collect_program(stream, Decision::Renew)
                .expect("collect")
                .0;
            assert_eq!(status, Status::Failed, "round {round}");
        }
        // The host clock never goes back: the next round starts after the sweep.
        now = expired;
    }
    Vec::from(rows)
}

/// The published set: a full replacement per cycle, then reserve, dispatch and
/// collect. A member stays consumed until the next publication.
fn published() -> Vec<Row> {
    let (mut kernel, handle) = fixture();
    let set = TargetSet::new(region(), MAX_AGE_US);
    let mut rows = [
        Row::new("published/publish-32"),
        Row::new("published/kernel-queue"),
        Row::new("published/reserve-dispatch"),
        Row::new("published/kernel-collect"),
        Row::new("published/cycle"),
    ];
    for cycle in 0..WARMUP + CYCLES {
        let now = 1_000_000 + cycle as u64 * TICK_US;
        let epoch = cycle / MEMBERS;
        let (published, publish) =
            timed(|| set.publish(cycle as u64 + 1, now, candidates(epoch, MEMBERS)));
        assert!(published, "cycle {cycle}");
        let (stream, queue) = timed(|| {
            let turn = kernel
                .trigger(handle, Event::External, now, || panic!())
                .expect("a turn");
            kernel
                .program_any_click(turn, &set.grant(handle), now, |_, _| true)
                .expect("a queued round")
        });
        let ((_, status), dispatch) = timed(|| {
            kernel
                .dispatch_next(|| now, |_, job, _| {
                    black_box(&job.action);
                    Submission::Complete
                })
                .expect("dispatch")
                .expect("a queued round")
        });
        assert_eq!(status, Status::Success, "cycle {cycle}");
        let (collected, collect) =
            timed(|| kernel.collect_program(stream, Decision::Renew).expect("collect").0);
        assert_eq!(collected, Status::Success, "cycle {cycle}");
        if cycle >= WARMUP {
            let pieces = [publish, queue, dispatch, collect];
            for (row, sample) in rows.iter_mut().zip(pieces.iter().copied()) {
                row.samples.push(sample);
            }
            rows[4].samples.push(pieces.iter().sum());
        }
    }
    Vec::from(rows)
}

fn main() {
    let profile = if cfg!(debug_assertions) {
        "dev (unoptimized)"
    } else {
        "release"
    };
    println!("bench_targets: synthetic members, no browser, no device, no network");
    println!(
        "profile {profile}; region 1920x1080; {MEMBERS} members ({CROWD} in the crowd rows); \
         {KEYS} task keys in the keys rows; {LEASES} kernels in the sweep rows; \
         {WARMUP} warmup cycles"
    );
    println!("a cycle row is the sum of its pieces; the host clock advances 1 ms per cycle");
    println!(
        "{:<34} {:>8} {:>11} {:>11} {:>12}",
        "operation", "samples", "p50_us", "p99_us", "ops_per_s"
    );
    let mut rows = dynamic_cycles("dynamic-32", MEMBERS);
    rows.extend(dynamic_cycles("dynamic-256", CROWD));
    rows.extend(task_keys());
    rows.extend(leases());
    rows.extend(published());
    for row in &rows {
        row.print();
    }
}
