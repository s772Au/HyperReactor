//! Process-level counters for one Linux child of the phase 2 fixture.
//! Adapted from the GPerf sampler in ab159f886dc05c6b53c133301bb9e86b1616940c.

use super::ProcSample;

fn linux_proc_sample(stat: &str, status: &str, ticks_per_second: u64) -> ProcSample {
    // Field 2 (comm) may contain spaces and closing parentheses. The suffix
    // starts with state (field 3), then utime and stime are fields 14 and 15.
    let mut times = stat
        .rsplit_once(") ")
        .map_or("", |(_, rest)| rest)
        .split_ascii_whitespace()
        .skip(11);
    let micros = |s: &str| {
        let ticks = u128::from(s.parse::<u64>().ok()?);
        let us = (ticks * 1_000_000).checked_div(u128::from(ticks_per_second))?;
        u64::try_from(us).ok()
    };
    let bytes = |field: &str| {
        let line = status.lines().find_map(|s| s.strip_prefix(field))?;
        let kib = line
            .trim()
            .strip_suffix(" kB")?
            .trim()
            .parse::<u64>()
            .ok()?;
        kib.checked_mul(1024)
    };
    ProcSample {
        user_us: times.next().and_then(micros),
        system_us: times.next().and_then(micros),
        rss_bytes: bytes("VmRSS:"),
        peak_rss_bytes: bytes("VmHWM:"),
        private_bytes: None,
    }
}

pub(super) fn proc_sample() -> ProcSample {
    let stat = std::fs::read("/proc/self/stat").unwrap_or_default();
    let status = std::fs::read("/proc/self/status").unwrap_or_default();
    linux_proc_sample(
        &String::from_utf8_lossy(&stat),
        &String::from_utf8_lossy(&status),
        rustix::param::clock_ticks_per_second(),
    )
}

#[test]
fn ticks_exclude_child_times_and_memory_uses_kib() {
    let stat = "42 (name ) with spaces) S 1 2 3 4 5 6 7 8 9 10 75 25 500 600\n";
    let status = "VmSize:\t999 kB\nVmHWM:\t 80 kB\nVmRSS:\t 64 kB\nRssAnon:\t40 kB\n";
    let sample = linux_proc_sample(stat, status, 250);
    assert_eq!(sample.user_us, Some(300_000));
    assert_eq!(sample.system_us, Some(100_000));
    assert_eq!(sample.rss_bytes, Some(64 * 1024));
    assert_eq!(sample.peak_rss_bytes, Some(80 * 1024));
    assert_eq!(sample.private_bytes, None);
}

#[test]
fn unavailable_counters_are_distinct_from_zero_ticks() {
    let bad = linux_proc_sample("incomplete", "VmRSS: 7 MB\nVmHWM: 8 kB\n", 100);
    assert_eq!(bad.user_us, None);
    assert_eq!(bad.system_us, None);
    assert_eq!(bad.rss_bytes, None);
    assert_eq!(bad.peak_rss_bytes, Some(8192));
    let stat = "1 (test) S 1 2 3 4 5 6 7 8 9 10 1 0";
    let no_hz = linux_proc_sample(stat, "VmRSS: 18446744073709551615 kB", 0);
    assert_eq!(no_hz.user_us, None);
    assert_eq!(no_hz.rss_bytes, None);
    assert_eq!(linux_proc_sample(stat, "", 100).system_us, Some(0));
}

#[test]
fn valid_zero_deltas_count_but_missing_or_regressing_counters_do_not() {
    let stat = "1 (test) S 1 2 3 4 5 6 7 8 9 10 5 1";
    let status = "VmRSS: 4 kB\nVmHWM: 8 kB\n";
    let start = linux_proc_sample(stat, status, 100);
    let zero = super::child_sample_report(&start, &start);
    assert_eq!(zero["measured"], true);
    assert_eq!(zero["cpu_total_us"], 0);
    assert!(zero["private_end_bytes"].is_null());

    for end in [
        linux_proc_sample("", status, 100),
        linux_proc_sample(stat, "VmRSS: 4 kB", 100),
        linux_proc_sample(stat, "VmHWM: 8 kB", 100),
        linux_proc_sample(&stat.replace("5 1", "4 1"), status, 100),
    ] {
        let report = super::child_sample_report(&start, &end);
        assert_eq!(report["measured"], false);
    }
}
