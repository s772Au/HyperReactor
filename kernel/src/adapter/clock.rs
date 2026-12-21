//! Conversion between the adapter's monotonic nanosecond clock and the host's
//! injected monotonic microseconds.
//!
//! Both ends read the same Windows monotonic clock (Rust `Instant`, Node
//! `process.hrtime.bigint()`), but from different origins. `hello` exchanges
//! one reading from each side; the adapter's `started_ns` / `finished_ns`
//! are then mapped onto the host timeline anchored at the host reading taken
//! when the adapter was spawned.

/// Offset and anchor of one adapter clock relative to the host timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSync {
    /// Adapter nanoseconds minus local nanoseconds when the `hello` reply
    /// arrived.
    offset_ns: i128,
    /// Host microseconds that correspond to local nanosecond zero.
    anchor_us: u64,
    /// Local nanoseconds between sending `hello` and reading its reply.
    round_trip_ns: u64,
}

impl ClockSync {
    /// No conversion: adapter nanoseconds are read as nanoseconds since the
    /// host's zero. Used until `hello` completes.
    pub const IDENTITY: Self = Self {
        offset_ns: 0,
        anchor_us: 0,
        round_trip_ns: 0,
    };

    /// `local_before_ns` and `local_after_ns` bracket the `hello` exchange on
    /// the local clock, `remote_ns` is the adapter reading carried by the
    /// reply and `anchor_us` is the host reading at local zero.
    ///
    /// An adapter samples its clock when it answers, so the arrival of the
    /// reply is the closest local instant to that sample. Every mapped
    /// reading is therefore later than the true instant by the time the
    /// reply spent on the wire plus the reader's wake-up. That delay does not
    /// grow with the time the adapter took to start, but under CPU
    /// contention it can be tens of milliseconds; it is never more than the
    /// round trip, which [`Self::round_trip_ns`] reports. Measure the offset
    /// with the adapter already running: a round trip that includes its
    /// start-up bounds the error only loosely.
    pub fn from_reply(
        local_before_ns: u64,
        local_after_ns: u64,
        remote_ns: u64,
        anchor_us: u64,
    ) -> Self {
        Self {
            offset_ns: i128::from(remote_ns) - i128::from(local_after_ns),
            anchor_us,
            round_trip_ns: local_after_ns.saturating_sub(local_before_ns),
        }
    }

    /// Adapter nanoseconds to host microseconds. A reading that would fall
    /// before the anchor (clock skew) clamps to the anchor; the mapping is
    /// monotonic, so `finished` never precedes `started`.
    pub fn to_us(self, remote_ns: u64) -> u64 {
        let local = i128::from(remote_ns) - self.offset_ns;
        let local = u64::try_from(local).unwrap_or(0);
        self.anchor_us.saturating_add(local / 1000)
    }

    /// Host microseconds to adapter nanoseconds, the inverse of [`Self::to_us`]
    /// up to microsecond rounding.
    pub fn to_ns(self, host_us: u64) -> u64 {
        let local = u128::from(host_us.saturating_sub(self.anchor_us)) * 1000;
        let local = u64::try_from(local).unwrap_or(u64::MAX);
        u64::try_from(i128::from(local) + self.offset_ns).unwrap_or(0)
    }

    /// Adapter nanoseconds minus local nanoseconds.
    pub fn offset_ns(self) -> i128 {
        self.offset_ns
    }

    /// Upper bound, in nanoseconds, of the delay by which mapped readings are
    /// later than the true instants. It is the local time between sending
    /// `hello` and reading its reply.
    pub fn round_trip_ns(self) -> u64 {
        self.round_trip_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_remote_readings_onto_the_host_timeline() {
        // Hello was sent at local 1_000 ns and its reply arrived at 1_500 ns;
        // the adapter read
        // 1_000_001_500 ns, i.e. 1_500 ns on the local clock, and local zero
        // is host microsecond 500.
        let sync = ClockSync::from_reply(1_000, 1_500, 1_000_001_500, 500);
        assert_eq!(sync.offset_ns(), 1_000_000_000);
        assert_eq!(sync.round_trip_ns(), 500);
        assert_eq!(sync.to_us(1_000_001_500), 501);
        assert_eq!(sync.to_us(1_000_001_999), 501);
        assert_eq!(sync.to_us(1_000_002_000), 502);
        assert_eq!(sync.to_ns(502), 1_000_002_000);
    }

    #[test]
    fn clamps_readings_before_the_anchor() {
        let sync = ClockSync::from_reply(0, 0, 5_000_000, 700);
        assert_eq!(sync.to_us(4_999_000), 700);
        assert_eq!(sync.to_us(5_000_000), 700);
        assert_eq!(sync.to_us(6_500_000), 2200);
    }

    #[test]
    fn a_late_reply_shifts_readings_by_at_most_the_round_trip() {
        // The reply was read 40 ms after hello was sent. The adapter's sample
        // is attributed to that arrival, so its readings map 40 ms late and
        // the round trip bounds the error.
        let sync = ClockSync::from_reply(0, 40_000_000, 5_000_000, 700);
        assert_eq!(sync.round_trip_ns(), 40_000_000);
        assert_eq!(sync.to_us(5_000_000), 40_700);
        assert_eq!(sync.to_us(6_000_000), 41_700);
        // Durations are unaffected.
        assert_eq!(sync.to_us(6_000_000) - sync.to_us(5_000_000), 1_000);
    }

    #[test]
    fn identity_divides_by_a_thousand() {
        assert_eq!(ClockSync::IDENTITY.to_us(12_345), 12);
        assert_eq!(ClockSync::IDENTITY.to_ns(12), 12_000);
    }
}
