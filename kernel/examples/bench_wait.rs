//! Extra wait of the current host wait against the deadline module, on the
//! same machine and in the same process.
//!
//! ```text
//! cargo run --offline --release --all-features --example bench_wait
//! cargo run --offline --release --all-features --example bench_wait -- --scale 4 --load 4
//! ```
//!
//! `--scale N` multiplies every sample count, `--load N` runs N busy threads
//! so the machine is saturated while the waits are measured. The first table
//! is the extra wait of a wait that nobody notifies; the second is how long a
//! blocked waiter takes to return after `wake`.
use hyperreactor_kernel::{
    host::StopHandle,
    wait::{DeadlineWait, WaitOutcome},
};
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

const DURATIONS_MS: [u64; 3] = [1, 20, 100];
const SAMPLES: [usize; 3] = [400, 200, 100];
const WARMUP: usize = 4;
const WAKE_SAMPLES: usize = 100;
const METHODS: [&str; 2] = ["current StopHandle::wait", "DeadlineWait::wait_until"];

struct Args {
    scale: usize,
    load: usize,
}

fn parse_args() -> Args {
    match parse_args_from(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}");
            eprintln!("usage: bench_wait [--scale N] [--load N]");
            std::process::exit(2);
        }
    }
}

fn parse_args_from(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args { scale: 1, load: 0 };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--scale" => args.scale = value_arg(&mut it, "--scale")?,
            "--load" => args.load = value_arg(&mut it, "--load")?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if args.scale == 0 {
        return Err("--scale must be positive".into());
    }
    let largest = SAMPLES.iter().copied().max().unwrap_or(1);
    if args.scale > (usize::MAX - WARMUP) / largest {
        return Err("--scale is too large".into());
    }
    Ok(args)
}

fn value_arg(it: &mut impl Iterator<Item = String>, name: &str) -> Result<usize, String> {
    let raw = it.next().ok_or_else(|| format!("{name} needs a value"))?;
    raw.parse::<usize>()
        .map_err(|_| format!("{name} needs a non-negative integer, got {raw:?}"))
}

struct Stat {
    samples: usize,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

impl Stat {
    fn of(mut values: Vec<u64>) -> Self {
        values.sort_unstable();
        Self {
            samples: values.len(),
            p50: percentile(&values, 0.50),
            p95: percentile(&values, 0.95),
            p99: percentile(&values, 0.99),
            max: percentile(&values, 1.0),
        }
    }
}

/// Nearest-rank percentile of sorted nanosecond samples, in milliseconds.
fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let last = sorted.len() - 1;
    let index = ((last as f64) * p).round() as usize;
    sorted[index.min(last)] as f64 / 1e6
}

/// Extra wait of a wait that nobody notifies, alternating the two methods so
/// neither of them owns the machine state.
fn measure_overshoot(scale: usize) -> Vec<(u64, &'static str, Stat)> {
    let stop = StopHandle::new();
    let waiter = DeadlineWait::new();
    let mut rows = Vec::new();
    for (index, ms) in DURATIONS_MS.iter().enumerate() {
        let duration = Duration::from_millis(*ms);
        let pairs = SAMPLES[index] * scale + WARMUP;
        let mut late = [Vec::new(), Vec::new()];
        for i in 0..pairs {
            for j in 0..2 {
                let k = (i + j) % 2;
                let seen = if k == 0 {
                    stop.generation()
                } else {
                    waiter.generation()
                };
                let start = Instant::now();
                if k == 0 {
                    stop.wait(Some(duration), seen);
                } else {
                    let outcome = waiter.wait_until(start + duration, seen);
                    assert_eq!(outcome, WaitOutcome::Timeout, "bench_wait: {outcome:?}");
                }
                let over = start.elapsed().saturating_sub(duration);
                if i >= WARMUP {
                    late[k].push(over.as_nanos() as u64);
                }
            }
        }
        for (k, method) in METHODS.into_iter().enumerate() {
            rows.push((*ms, method, Stat::of(std::mem::take(&mut late[k]))));
        }
    }
    rows
}

/// Time from `wake` to the return of a waiter that is already blocked.
fn measure_wake_latency() -> Vec<(&'static str, Stat)> {
    let stop = StopHandle::new();
    let waiter = DeadlineWait::new();
    let mut rows = Vec::new();
    for (k, method) in METHODS.into_iter().enumerate() {
        let mut samples = Vec::with_capacity(WAKE_SAMPLES);
        for _ in 0..WAKE_SAMPLES {
            let (tx, rx) = mpsc::channel();
            let seen = if k == 0 {
                stop.generation()
            } else {
                waiter.generation()
            };
            let blocked = if k == 0 {
                let stop = stop.clone();
                thread::spawn(move || {
                    stop.wait(Some(Duration::from_secs(30)), seen);
                    let _ = tx.send(Instant::now());
                })
            } else {
                let waiter = waiter.clone();
                thread::spawn(move || {
                    waiter.wait_until(Instant::now() + Duration::from_secs(30), seen);
                    let _ = tx.send(Instant::now());
                })
            };
            thread::sleep(Duration::from_millis(2));
            let before = Instant::now();
            if k == 0 {
                stop.wake();
            } else {
                waiter.wake();
            }
            let returned = rx.recv().expect("bench_wait: the waiter did not return");
            samples.push(returned.saturating_duration_since(before).as_nanos() as u64);
            blocked.join().expect("bench_wait: the waiter panicked");
        }
        rows.push((method, Stat::of(samples)));
    }
    rows
}

#[cfg(windows)]
mod sys {
    use std::{ffi::c_void, time::Duration};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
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

    /// User plus kernel time of this process.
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
        assert_ne!(ok, 0, "bench_wait: GetProcessTimes failed");
        ticks(kernel) + ticks(user)
    }

    /// Busy and total time of the whole machine.
    pub fn system_busy() -> (Duration, Duration) {
        let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
        // SAFETY: every out parameter is valid for the duration of the call.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        assert_ne!(ok, 0, "bench_wait: GetSystemTimes failed");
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
    pub fn process_cpu() -> Duration {
        Duration::ZERO
    }

    pub fn system_busy() -> (Duration, Duration) {
        (Duration::ZERO, Duration::ZERO)
    }
}

fn print_row(label: &str, method: &str, stat: &Stat) {
    println!(
        "{label:>11}  {method:<26}  {:>7}  {:>7.3}  {:>7.3}  {:>7.3}  {:>7.3}",
        stat.samples, stat.p50, stat.p95, stat.p99, stat.max
    );
}

fn main() {
    let args = parse_args();
    let processors = thread::available_parallelism().map_or(0, |n| n.get());
    println!(
        "bench_wait: {processors} logical processors, {} busy load threads, backend {:?}",
        args.load,
        DeadlineWait::new().backend()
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

    let cpu_before = sys::process_cpu();
    let (busy_before, total_before) = sys::system_busy();
    let wall_before = Instant::now();

    let overshoot = measure_overshoot(args.scale);
    let wake = measure_wake_latency();

    let wall = wall_before.elapsed();
    let cpu = sys::process_cpu().saturating_sub(cpu_before);
    let (busy_after, total_after) = sys::system_busy();
    let busy = busy_after.saturating_sub(busy_before);
    let total = total_after.saturating_sub(total_before);

    stop.store(true, Ordering::Relaxed);
    for thread in load {
        thread.join().expect("bench_wait: a load thread panicked");
    }

    println!("\nextra wait of a wait that nobody notifies, ms");
    println!("    duration  method                      samples      p50      p95      p99      max");
    for (ms, method, stat) in &overshoot {
        print_row(&format!("{ms} ms"), method, stat);
    }

    println!("\ntime from wake() to the return of a blocked waiter, ms");
    println!("    duration  method                      samples      p50      p95      p99      max");
    for (method, stat) in &wake {
        print_row("blocked", method, stat);
    }

    let percent = |part: Duration, whole: Duration| {
        if whole.is_zero() {
            f64::NAN
        } else {
            part.as_secs_f64() / whole.as_secs_f64() * 100.0
        }
    };
    println!(
        "\nwall {:.2} s, process CPU {:.3} s ({:.2} % of wall, {:.2} % of one processor)",
        wall.as_secs_f64(),
        cpu.as_secs_f64(),
        percent(cpu, wall),
        percent(cpu, wall) / processors.max(1) as f64,
    );
    println!(
        "machine busy {:.1} % over the measurement (whole system, other processes included)",
        percent(busy, total)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(usize, usize), String> {
        parse_args_from(args.iter().map(|arg| (*arg).to_owned()))
            .map(|args| (args.scale, args.load))
    }

    #[test]
    fn parses_defaults_and_explicit_values() {
        assert_eq!(parse(&[]), Ok((1, 0)));
        assert_eq!(parse(&["--scale", "4", "--load", "2"]), Ok((4, 2)));
        assert_eq!(parse(&["--load", "0"]), Ok((1, 0)));
    }

    #[test]
    fn rejects_missing_invalid_unknown_zero_and_overflowing_values() {
        assert!(parse(&["--scale"]).is_err());
        assert!(parse(&["--scale", "x"]).is_err());
        assert!(parse(&["--scale", "--load", "2"]).is_err());
        assert!(parse(&["--load", "-1"]).is_err());
        assert!(parse(&["--bogus"]).is_err());
        assert!(parse(&["--scale", "0"]).is_err());
        let too_large = usize::MAX.to_string();
        assert!(parse(&["--scale", &too_large]).is_err());
    }
}
