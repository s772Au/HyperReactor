//! Microseconds on one monotonic clock. One window per comparable model/route/workload.
//! `Window` is the single-bucket view kept for existing callers; `TimelineStore` is the
//! staged, bucketed view. Both share `Summary` and the same nearest-rank quantiles.
use crate::inference::{Effort, Protocol};
use std::collections::HashMap;
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub samples: usize,
    pub p50_us: u64,
    pub p95_us: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub ttft: Option<Summary>,
    pub ttfa: Option<Summary>,
    pub response: Option<Summary>,
}

/// Nearest-rank quantiles over `v`. `None` while fewer than `min_samples` are known,
/// so a thin bucket never yields a low-confidence percentile.
fn summarize(mut v: Vec<u64>, min_samples: usize) -> Option<Summary> {
    let n = v.len();
    if n == 0 || n < min_samples {
        return None;
    }
    v.sort_unstable();
    Some(Summary {
        samples: n,
        p50_us: v[n.div_ceil(2) - 1],
        p95_us: v[(95 * n).div_ceil(100) - 1],
    })
}

/// One metric in a fixed-length ring. Pushing never sorts or allocates after
/// construction; quantiles exist only in the snapshot the host takes off the
/// dispatch path.
#[derive(Clone)]
pub struct Series {
    data: Vec<u64>,
    next: usize,
    capacity: usize,
}

impl Series {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            data: Vec::with_capacity(capacity),
            next: 0,
            capacity,
        }
    }

    /// Overwrite the oldest sample once the ring is full.
    pub fn push(&mut self, value: u64) {
        if self.data.len() < self.capacity {
            self.data.push(value);
        } else {
            self.data[self.next] = value;
            self.next = (self.next + 1) % self.capacity;
        }
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Off the dispatch path. `None` while fewer than `min_samples` are known.
    pub fn snapshot(&self, min_samples: usize) -> Option<Summary> {
        summarize(self.data.clone(), min_samples)
    }
}

#[derive(Default, Clone, Copy)]
struct Sample {
    first: Option<u64>,
    action: Option<u64>,
    response: u64,
}

/// One slot per round: a round without a first token still ages out the
/// oldest round, so the three metrics always describe the same recent rounds.
pub struct Window {
    data: Vec<Sample>,
    next: usize,
}

impl Window {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            data: Vec::with_capacity(capacity),
            next: 0,
        }
    }

    /// Record successful requests only. A nonstreaming response has no known first token.
    pub fn record(&mut self, sent: u64, first: Option<u64>, done: u64) -> bool {
        self.record_action(sent, first, None, done)
    }

    /// An action queued on resources can start after the model stream closes.
    pub fn record_action(
        &mut self,
        sent: u64,
        first: Option<u64>,
        action: Option<u64>,
        done: u64,
    ) -> bool {
        if action.is_some_and(|a| a < first.unwrap_or(sent)) {
            return false;
        }
        if done < sent || first.is_some_and(|t| t < sent || t > done) {
            return false;
        }
        let sample = Sample {
            first: first.map(|t| t - sent),
            action: action.map(|t| t - sent),
            response: done - sent,
        };
        if self.data.len() < self.data.capacity() {
            self.data.push(sample);
        } else {
            self.data[self.next] = sample;
            self.next = (self.next + 1) % self.data.len();
        }
        true
    }

    /// Off the dispatch path. Reuse the returned snapshot across requests.
    pub fn snapshot(&self) -> Timing {
        Timing {
            ttfa: summarize(self.data.iter().filter_map(|s| s.action).collect(), 1),
            ttft: summarize(self.data.iter().filter_map(|s| s.first).collect(), 1),
            response: summarize(self.data.iter().map(|s| s.response).collect(), 1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Once {
        due_us: u64,
    },
    Periodic {
        next_us: u64,
        interval_us: std::num::NonZeroU64,
    },
    Event,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Forecast {
    pub before_first: Option<(u64, u64)>,
    pub before_action: Option<(u64, u64)>,
    pub before_done: Option<(u64, u64)>,
}
impl Schedule {
    /// Count future slots in [now, min(now+delay, expiry)), excluding the current turn.
    /// next_us must already be advanced past the dispatched turn.
    pub fn forecast(self, now: u64, expiry: u64, remaining: u64, timing: Timing) -> Forecast {
        let count = |delay: u64| {
            let end = now.saturating_add(delay).min(expiry);
            match self {
                Self::Event => None,
                Self::Once { due_us } => {
                    Some(remaining.min(u64::from(now <= due_us && due_us < end)))
                }
                Self::Periodic {
                    next_us,
                    interval_us,
                } => {
                    let period = interval_us.get();
                    let slots = |t: u64| t.saturating_sub(next_us).div_ceil(period);
                    Some(remaining.min(slots(end).saturating_sub(slots(now))))
                }
            }
        };
        let pair = |s: Summary| Some((count(s.p50_us)?, count(s.p95_us)?));
        Forecast {
            before_first: timing.ttft.and_then(pair),
            before_action: timing.ttfa.and_then(pair),
            before_done: timing.response.and_then(pair),
        }
    }
}

/// Stage timestamps of one round on the host's monotonic microsecond clock.
/// `None` means the stage was not observed; it is never inferred from a neighbour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RoundTimeline {
    /// Capture preprocessing (sampling and encoding) started.
    pub capture_start_us: Option<u64>,
    /// Capture preprocessing ended.
    pub capture_end_us: Option<u64>,
    /// Input assembly finished.
    pub input_ready_us: Option<u64>,
    /// The request was issued; on a new connection this is when dialling started.
    pub sent_us: Option<u64>,
    /// A new connection finished its handshake. Only set for new connections.
    pub connected_us: Option<u64>,
    /// The first response byte arrived.
    pub first_byte_us: Option<u64>,
    /// The first valid token arrived.
    pub first_token_us: Option<u64>,
    /// The first complete intent was parsed.
    pub first_intent_us: Option<u64>,
    /// The first action passed validation and dependency checks and holds its resources.
    pub first_action_us: Option<u64>,
    /// Device commit started.
    pub commit_start_us: Option<u64>,
    /// Device commit ended.
    pub commit_end_us: Option<u64>,
    /// The effect was observed.
    pub observed_us: Option<u64>,
    /// The receipt arrived.
    pub receipt_us: Option<u64>,
    /// The round ended, i.e. the model response is complete.
    pub round_end_us: Option<u64>,
}

/// Stage durations of one round in microseconds. `None` means unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Derived {
    pub ttft_us: Option<u64>,
    pub ttfa_us: Option<u64>,
    pub response_us: Option<u64>,
    pub net_rtt_us: Option<u64>,
    pub device_commit_us: Option<u64>,
    pub capture_prep_us: Option<u64>,
    pub effect_observed_us: Option<u64>,
}

impl RoundTimeline {
    /// Stage durations, or `None` when two known stages contradict each other.
    /// `handshake_round_trips` is how many network round trips a new connection
    /// handshake is assumed to take; the RTT estimate divides by it.
    pub fn derived(self, handshake_round_trips: NonZeroU32) -> Option<Derived> {
        let mut contradiction = false;
        let mut span = |start: Option<u64>, end: Option<u64>| match (start, end) {
            (Some(s), Some(e)) if e >= s => Some(e - s),
            (Some(_), Some(_)) => {
                contradiction = true;
                None
            }
            _ => None,
        };
        let ttft = span(self.sent_us, self.first_token_us);
        let ttfa = span(self.sent_us, self.first_action_us);
        let response = span(self.sent_us, self.round_end_us);
        let handshake = span(self.sent_us, self.connected_us);
        let device_commit = span(self.commit_start_us, self.commit_end_us);
        let capture_prep = span(self.capture_start_us, self.capture_end_us);
        let effect_observed = span(self.commit_start_us, self.observed_us);
        // The first byte and the first token can neither precede the request nor follow its end.
        for t in [self.first_byte_us, self.first_token_us]
            .into_iter()
            .flatten()
        {
            if self.sent_us.is_some_and(|s| t < s) || self.round_end_us.is_some_and(|e| t > e) {
                contradiction = true;
            }
        }
        if contradiction {
            return None;
        }
        Some(Derived {
            ttft_us: ttft,
            ttfa_us: ttfa,
            response_us: response,
            net_rtt_us: handshake.map(|h| h / u64::from(handshake_round_trips.get())),
            device_commit_us: device_commit,
            capture_prep_us: capture_prep,
            effect_observed_us: effect_observed,
        })
    }
}

/// Raw image payload of one round: how many images and their total pixel area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub struct ImageLoad {
    pub images: u32,
    pub pixels: u64,
}

impl ImageLoad {
    pub const fn new(images: u32, pixels: u64) -> Self {
        Self { images, pixels }
    }

    /// Total pixel area of `(width, height)` pairs. Counting and area saturate.
    pub fn from_sizes(sizes: impl IntoIterator<Item = (u64, u64)>) -> Self {
        let mut load = Self::default();
        for (w, h) in sizes {
            load.images = load.images.saturating_add(1);
            load.pixels = load.pixels.saturating_add(w.saturating_mul(h));
        }
        load
    }
}

/// Index of an image-load tier, counted from zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ImageTier(u32);

impl ImageTier {
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Inclusive upper limits of the image-load tiers before the open last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageTiers {
    bounds: Vec<ImageLoad>,
}

impl Default for ImageTiers {
    /// Three tiers: no images; at most 2 images and 4 MP; anything heavier.
    fn default() -> Self {
        Self::new([ImageLoad::new(0, 0), ImageLoad::new(2, 4_000_000)])
    }
}

impl ImageTiers {
    pub fn new(bounds: impl IntoIterator<Item = ImageLoad>) -> Self {
        Self {
            bounds: bounds.into_iter().collect(),
        }
    }

    pub fn tiers(&self) -> usize {
        self.bounds.len() + 1
    }

    pub fn bounds(&self) -> &[ImageLoad] {
        &self.bounds
    }

    /// The first tier whose image count and pixel area are both within bounds.
    /// A load that fits none falls into the open last tier.
    pub fn tier(&self, load: ImageLoad) -> ImageTier {
        ImageTier(
            self.bounds
                .iter()
                .position(|b| load.images <= b.images && load.pixels <= b.pixels)
                .unwrap_or(self.bounds.len()) as u32,
        )
    }
}

/// What makes two rounds comparable. Rounds in different buckets never share samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketKey {
    pub model: String,
    pub provider: String,
    pub effort: Effort,
    pub protocol: Protocol,
    pub image_tier: ImageTier,
}

impl std::hash::Hash for BucketKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.model.hash(state);
        self.provider.hash(state);
        std::mem::discriminant(&self.effort).hash(state);
        std::mem::discriminant(&self.protocol).hash(state);
        self.image_tier.hash(state);
    }
}

/// Sample policy of a `TimelineStore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatencyConfig {
    /// Samples kept per metric in each bucket.
    pub capacity: usize,
    /// A metric with fewer known samples yields no quantile and no overrun.
    pub min_samples: usize,
    /// Round trips assumed for a new connection handshake (TCP plus TLS).
    pub handshake_round_trips: NonZeroU32,
    /// Image-load tier boundaries.
    pub image_tiers: ImageTiers,
}

impl Default for LatencyConfig {
    fn default() -> Self {
        Self {
            capacity: 64,
            min_samples: 20,
            handshake_round_trips: NonZeroU32::new(2).expect("two round trips"),
            image_tiers: ImageTiers::default(),
        }
    }
}

impl LatencyConfig {
    /// The bucket for a round with this route and raw image load.
    pub fn key(
        &self,
        model: &str,
        provider: &str,
        effort: Effort,
        protocol: Protocol,
        load: ImageLoad,
    ) -> BucketKey {
        BucketKey {
            model: model.to_owned(),
            provider: provider.to_owned(),
            effort,
            protocol,
            image_tier: self.image_tiers.tier(load),
        }
    }

    pub fn derived(&self, timeline: &RoundTimeline) -> Option<Derived> {
        timeline.derived(self.handshake_round_trips)
    }
}

/// Quantiles per stage of one bucket. `None` means unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StageTiming {
    pub ttft: Option<Summary>,
    pub ttfa: Option<Summary>,
    pub response: Option<Summary>,
    pub net_rtt: Option<Summary>,
    pub device_commit: Option<Summary>,
    pub capture_prep: Option<Summary>,
    pub effect_observed: Option<Summary>,
}

#[derive(Clone)]
struct StageSeries {
    ttft: Series,
    ttfa: Series,
    response: Series,
    net_rtt: Series,
    device_commit: Series,
    capture_prep: Series,
    effect_observed: Series,
}

impl StageSeries {
    fn new(capacity: usize) -> Self {
        Self {
            ttft: Series::new(capacity),
            ttfa: Series::new(capacity),
            response: Series::new(capacity),
            net_rtt: Series::new(capacity),
            device_commit: Series::new(capacity),
            capture_prep: Series::new(capacity),
            effect_observed: Series::new(capacity),
        }
    }

    fn push(&mut self, d: &Derived) {
        for (series, value) in [
            (&mut self.ttft, d.ttft_us),
            (&mut self.ttfa, d.ttfa_us),
            (&mut self.response, d.response_us),
            (&mut self.net_rtt, d.net_rtt_us),
            (&mut self.device_commit, d.device_commit_us),
            (&mut self.capture_prep, d.capture_prep_us),
            (&mut self.effect_observed, d.effect_observed_us),
        ] {
            if let Some(v) = value {
                series.push(v);
            }
        }
    }

    fn snapshot(&self, min_samples: usize) -> StageTiming {
        StageTiming {
            ttft: self.ttft.snapshot(min_samples),
            ttfa: self.ttfa.snapshot(min_samples),
            response: self.response.snapshot(min_samples),
            net_rtt: self.net_rtt.snapshot(min_samples),
            device_commit: self.device_commit.snapshot(min_samples),
            capture_prep: self.capture_prep.snapshot(min_samples),
            effect_observed: self.effect_observed.snapshot(min_samples),
        }
    }
}

/// What produces the round being forecast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Round {
    /// A model round on a known clock.
    Model(Schedule),
    /// A program round; model latency says nothing about it.
    Program,
    /// A condition, signal or external trigger; no known clock.
    Condition,
}

/// Planned fires before the first token and before the first action of the round
/// now in flight, as `(at P50, at P95)`. `None` means unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RoundForecast {
    pub before_token: Option<(u64, u64)>,
    pub before_action: Option<(u64, u64)>,
}

/// Staged latency statistics, one fixed-length set of series per bucket.
pub struct TimelineStore {
    config: LatencyConfig,
    buckets: HashMap<BucketKey, StageSeries>,
}

impl Default for TimelineStore {
    fn default() -> Self {
        Self::new(LatencyConfig::default())
    }
}

impl TimelineStore {
    pub fn new(config: LatencyConfig) -> Self {
        assert!(config.capacity > 0);
        Self {
            config,
            buckets: HashMap::new(),
        }
    }

    pub fn config(&self) -> &LatencyConfig {
        &self.config
    }

    /// The bucket for a round with this route and raw image load.
    pub fn key(
        &self,
        model: &str,
        provider: &str,
        effort: Effort,
        protocol: Protocol,
        load: ImageLoad,
    ) -> BucketKey {
        self.config.key(model, provider, effort, protocol, load)
    }

    /// Record one successful round. `false` rejects the whole timeline: a known
    /// stage precedes the stage it is measured from, and nothing is written.
    pub fn record(&mut self, key: &BucketKey, timeline: &RoundTimeline) -> bool {
        self.record_with_network(key, timeline, None)
    }

    /// The request's connector duration is measured on the transport clock.
    /// Do not synthesize an absolute connected_us on the host clock.
    pub(crate) fn record_with_network(
        &mut self, key: &BucketKey, timeline: &RoundTimeline, network_us: Option<u64>,
    ) -> bool {
        let Some(mut derived) = self.config.derived(timeline) else {
            return false;
        };
        derived.net_rtt_us = network_us.or(derived.net_rtt_us);
        let capacity = self.config.capacity;
        self.buckets
            .entry(key.clone())
            .or_insert_with(|| StageSeries::new(capacity))
            .push(&derived);
        true
    }

    pub fn bucket_count(&self) -> usize {
        self.buckets.len()
    }

    /// Off the dispatch path. An unknown bucket and a metric below `min_samples` are `None`.
    pub fn snapshot(&self, key: &BucketKey) -> StageTiming {
        self.buckets
            .get(key)
            .map_or_else(StageTiming::default, |s| {
                s.snapshot(self.config.min_samples)
            })
    }

    /// How much the bucket's TTFA P95 exceeds `target_ms`, saturating at zero.
    /// `None` while the bucket has too few TTFA samples.
    pub fn overrun_us(&self, key: &BucketKey, target_ms: u64) -> Option<u64> {
        let target = target_ms.saturating_mul(1000);
        Some(self.snapshot(key).ttfa?.p95_us.saturating_sub(target))
    }

    /// Planned fires before the first token and before the first action, from the
    /// bucket's own P50 and P95. Program and condition triggers are unknown.
    pub fn forecast(
        &self,
        key: &BucketKey,
        round: Round,
        now: u64,
        expiry: u64,
        remaining: u64,
    ) -> RoundForecast {
        let Round::Model(schedule) = round else {
            return RoundForecast::default();
        };
        let t = self.snapshot(key);
        let f = schedule.forecast(
            now,
            expiry,
            remaining,
            Timing {
                ttft: t.ttft,
                ttfa: t.ttfa,
                response: t.response,
            },
        );
        RoundForecast {
            before_token: f.before_first,
            before_action: f.before_action,
        }
    }
}
