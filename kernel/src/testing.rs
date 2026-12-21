//! Test facilities shared by integration tests: mock clock, scripted model,
//! recording device and synthetic frame sources.
//!
//! See `docs/ARCHITECTURE.md` section 11.
use std::sync::atomic::{AtomicU64, Ordering};

/// Manually advanced monotonic microsecond clock.
#[derive(Debug, Default)]
pub struct MockClock {
    now: AtomicU64,
}

impl MockClock {
    pub fn new(start_us: u64) -> Self {
        Self { now: AtomicU64::new(start_us) }
    }
    pub fn now(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    pub fn advance(&self, delta_us: u64) -> u64 {
        self.now.fetch_add(delta_us, Ordering::SeqCst) + delta_us
    }
    pub fn set(&self, now_us: u64) {
        self.now.store(now_us, Ordering::SeqCst);
    }
}
