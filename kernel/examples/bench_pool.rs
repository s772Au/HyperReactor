//! Submit-to-start latency of a warm resident pool against one thread per
//! task, on the same machine and in the same process.
//!
//! ```text
//! cargo run --offline --release --all-features --example bench_pool
//! cargo run --offline --release --all-features --example bench_pool -- --samples 40000 --workers 8 --load 4
//! ```
//!
//! Both methods run the same empty task, one at a time, and measure the time
//! from just before the submit call to the first instruction of the task body.
//! The two methods alternate in blocks, so neither of them owns the machine
//! state for the whole run.
//!
//! Three costs are reported per method: the latency distribution, the number
//! of threads created, and the CPU spent per task. The CPU comes in two
//! columns: what the submitting thread burns to get the task started (the
//! enqueue and wake of the pool, the thread creation of the other method), and
//! what the whole process burns per task, worker side included. The CPU of a
//! single fresh thread is not reported: the scheduler accounts it in quanta,
//! so a thread that lives for 100 µs reads either zero or a whole quantum.
use hyperreactor_kernel::pool::{CancelToken, Pool, PoolConfig, Ticket};
use std::{
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// How many samples one block of one method takes before the other method
/// runs.
const BLOCK: usize = 2_000;
/// Submits that are thrown away before the first measured block.
const WARMUP: usize = 4_000;
/// A hang bound for one sample.
const LONG: Duration = Duration::from_secs(30);

struct Args {
    samples: usize,
    workers: usize,
    load: usize,
}

fn parse_args() -> Args {
    match parse_args_from(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("usage: bench_pool [--samples N] [--workers N] [--load N]");
            std::process::exit(2);
        }
    }
}

fn parse_args_from(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        samples: 20_000,
        workers: 4,
        load: 0,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--samples" => args.samples = value_arg(&mut it, "--samples")?,
            "--workers" => args.workers = value_arg(&mut it, "--workers")?,
            "--load" => args.load = value_arg(&mut it, "--load")?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.samples == 0 {
        return Err("--samples must be positive".into());
    }
    if args.workers == 0 {
        return Err("--workers must be positive".into());
    }
    Ok(args)
}

fn value_arg(it: &mut impl Iterator<Item = String>, name: &str) -> Result<usize, String> {
    let raw = it.next().ok_or_else(|| format!("{name} needs a value"))?;
    raw.parse::<usize>()
        .map_err(|_| format!("{name} needs a non-negative integer, got {raw:?}"))
}

/// What one task reports back.
struct Sample {
    at_start: Instant,
}

/// The task body of both methods: stamp the first instruction.
fn body(tx: mpsc::Sender<Sample>) {
    tx.send(Sample {
        at_start: Instant::now(),
    })
    .expect("the sample was dropped");
}

#[derive(Default)]
struct Accum {
    latency: Vec<u64>,
    caller_cpu_ns: u64,
    process_cpu_ns: u64,
    threads: u64,
}

impl Accum {
    fn push(&mut self, submitted: Instant, sample: Sample, caller_cpu_ns: u64) {
        self.latency
            .push(sample.at_start.saturating_duration_since(submitted).as_nanos() as u64);
        self.caller_cpu_ns += caller_cpu_ns;
    }

    fn report(&mut self, label: &str) {
        self.latency.sort_unstable();
        let samples = self.latency.len().max(1);
        println!(
            "{label:>18}  {:>8}  {:>8.3}  {:>8.3}  {:>8.3}  {:>9.3}  {:>8.3}",
            self.latency.len(),
            micros(percentile(&self.latency, 0.50)),
            micros(percentile(&self.latency, 0.95)),
            micros(percentile(&self.latency, 0.99)),
            micros(percentile(&self.latency, 1.0)),
            micros(self.latency.iter().sum::<u64>() / samples as u64),
        );
    }

    fn report_costs(&mut self, label: &str) {
        let samples = self.latency.len().max(1) as f64;
        println!(
            "{label:>18}  {:>16}  {:>20.0}  {:>20.0}",
            self.threads,
            self.caller_cpu_ns as f64 / samples,
            self.process_cpu_ns as f64 / samples,
        );
    }
}

/// Nearest-rank percentile of sorted nanosecond samples.
fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let last = sorted.len() - 1;
    let index = ((last as f64) * p).round() as usize;
    sorted[index.min(last)]
}

fn micros(nanos: u64) -> f64 {
    nanos as f64 / 1e3
}

/// One pool sample: the submit-to-start latency, what the caller burned to
/// get the task started, and what a fresh thread burned to come up.
fn pool_sample(pool: &Pool) -> (Instant, Sample, u64) {
    let (tx, rx) = mpsc::channel();
    let caller_before = sys::thread_cpu();
    let submitted = Instant::now();
    let ticket: Ticket = pool
        .submit_short(move |_| body(tx), CancelToken::new())
        .expect("the warm pool refused a task");
    let sample = rx.recv_timeout(LONG).expect("the task never started");
    let caller_cpu_ns = sys::thread_cpu().saturating_sub(caller_before);
    pool.wait(ticket, LONG).expect("the pool lost the ticket");
    (submitted, sample, caller_cpu_ns)
}

fn thread_sample() -> (Instant, Sample, u64) {
    let (tx, rx) = mpsc::channel();
    let caller_before = sys::thread_cpu();
    let submitted = Instant::now();
    let handle = thread::Builder::new()
        .name("hr-bench-task".to_owned())
        .spawn(move || body(tx))
        .expect("the task thread could not be started");
    let sample = rx.recv_timeout(LONG).expect("the task never started");
    let caller_cpu_ns = sys::thread_cpu().saturating_sub(caller_before);
    handle.join().expect("the task panicked");
    (submitted, sample, caller_cpu_ns)
}

#[cfg(windows)]
mod sys {
    use std::{ffi::c_void, time::Duration};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut c_void;
        fn GetCurrentProcess() -> *mut c_void;
        fn GetThreadTimes(
            thread: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }

    /// FILETIME values are 100 nanosecond units.
    fn ticks(value: u64) -> Duration {
        Duration::from_nanos(value.saturating_mul(100))
    }

    /// Kernel plus user time of the calling thread, in nanoseconds.
    pub fn thread_cpu() -> u64 {
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: the pseudo-handle of the current thread needs no closing and
        // every out parameter is valid for the duration of the call.
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0, "bench_pool: GetThreadTimes failed");
        (ticks(kernel) + ticks(user)).as_nanos() as u64
    }

    /// Kernel plus user time of this process.
    pub fn process_cpu() -> Duration {
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: the pseudo-handle of this process needs no closing and every
        // out parameter is valid for the duration of the call.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0, "bench_pool: GetProcessTimes failed");
        ticks(kernel) + ticks(user)
    }

    /// Busy and total time of the whole machine.
    pub fn system_busy() -> (Duration, Duration) {
        let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
        // SAFETY: every out parameter is valid for the duration of the call.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        assert_ne!(ok, 0, "bench_pool: GetSystemTimes failed");
        (
            ticks(kernel.saturating_sub(idle) + user),
            ticks(kernel + user),
        )
    }
}

#[cfg(not(windows))]
mod sys {
    use std::time::Duration;

    /// Not available without Win32: the report then carries no CPU numbers.
    pub fn thread_cpu() -> u64 {
        0
    }

    pub fn process_cpu() -> Duration {
        Duration::ZERO
    }

    pub fn system_busy() -> (Duration, Duration) {
        (Duration::ZERO, Duration::ZERO)
    }
}

fn main() {
    let args = parse_args();
    let processors = thread::available_parallelism().map_or(0, |n| n.get());
    println!(
        "bench_pool: {processors} logical processors, {} short workers, {} busy load threads",
        args.workers, args.load
    );

    let stop = Arc::new(AtomicBool::new(false));
    let load: Vec<_> = (0..args.load)
        .map(|_| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut x = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    x = x
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    black_box(x);
                }
            })
        })
        .collect();

    let pool = Pool::new(PoolConfig {
        short_workers: args.workers,
        short_queue: 1_024,
        long_workers: 1,
        shutdown_grace: Duration::from_secs(2),
    })
    .expect("pool");
    for _ in 0..WARMUP {
        pool_sample(&pool);
    }

    let (busy_before, total_before) = sys::system_busy();
    let wall_before = Instant::now();
    let mut pool_acc = Accum::default();
    let mut thread_acc = Accum::default();
    let blocks = args.samples.div_ceil(BLOCK);
    let mut remaining = args.samples;
    for _ in 0..blocks {
        let per_block = remaining.min(BLOCK);
        remaining -= per_block;
        let cpu = sys::process_cpu();
        for _ in 0..per_block {
            let (submitted, sample, caller_cpu_ns) = pool_sample(&pool);
            pool_acc.push(submitted, sample, caller_cpu_ns);
        }
        pool_acc.process_cpu_ns += sys::process_cpu().saturating_sub(cpu).as_nanos() as u64;

        let cpu = sys::process_cpu();
        for _ in 0..per_block {
            let (submitted, sample, caller_cpu_ns) = thread_sample();
            thread_acc.push(submitted, sample, caller_cpu_ns);
        }
        thread_acc.process_cpu_ns += sys::process_cpu().saturating_sub(cpu).as_nanos() as u64;
        thread_acc.threads += per_block as u64;
    }
    let wall = wall_before.elapsed();
    let (busy_after, total_after) = sys::system_busy();
    let busy = busy_after.saturating_sub(busy_before);
    let total = total_after.saturating_sub(total_before);

    let metrics = pool.metrics();
    pool_acc.threads = metrics.threads_created;
    stop.store(true, Ordering::Relaxed);
    for thread in load {
        thread.join().expect("a load thread panicked");
    }
    pool.shutdown();

    println!("\nsubmit to the first instruction of the task, µs");
    println!(
        "             method    samples       p50       p95       p99       max      mean"
    );
    pool_acc.report("resident pool");
    thread_acc.report("thread per task");

    println!("\nthreads and CPU per task, ns");
    println!(
        "             method  threads created   caller CPU / task   process CPU / task"
    );
    pool_acc.report_costs("resident pool");
    thread_acc.report_costs("thread per task");

    println!(
        "\npool metrics: {} threads created, {} submitted, {} started, {} finished, queue high water {}, queue wait max {:.3} µs",
        metrics.threads_created,
        metrics.submitted,
        metrics.started,
        metrics.finished,
        metrics.queue_high_water,
        micros(metrics.queue_wait_max_ns),
    );
    let percent = |part: Duration, whole: Duration| {
        if whole.is_zero() {
            f64::NAN
        } else {
            part.as_secs_f64() / whole.as_secs_f64() * 100.0
        }
    };
    println!("wall {:.2} s", wall.as_secs_f64());
    println!(
        "machine busy {:.1} % over the measurement (whole system, other processes included)",
        percent(busy, total)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(usize, usize, usize), String> {
        parse_args_from(args.iter().map(|arg| (*arg).to_owned()))
            .map(|args| (args.samples, args.workers, args.load))
    }

    #[test]
    fn parses_defaults_and_explicit_values() {
        assert_eq!(parse(&[]), Ok((20_000, 4, 0)));
        assert_eq!(
            parse(&["--samples", "12", "--workers", "2", "--load", "3"]),
            Ok((12, 2, 3))
        );
        assert_eq!(parse(&["--load", "0"]), Ok((20_000, 4, 0)));
    }

    #[test]
    fn rejects_missing_invalid_unknown_and_zero_values() {
        assert!(parse(&["--samples"]).is_err());
        assert!(parse(&["--samples", "x"]).is_err());
        assert!(parse(&["--samples", "--workers", "2"]).is_err());
        assert!(parse(&["--workers", "-1"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["--samples", "0"]).is_err());
        assert!(parse(&["--workers", "0"]).is_err());
    }
}
