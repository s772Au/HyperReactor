//! Read-only latency analysis over an observability event snapshot.
//!
//! [`LatencyReport::from_events`] restores, per round, the stage timestamps the
//! event vocabulary of `docs/ARCHITECTURE.md` section 9 carries, derives the
//! stage durations and nearest-rank quantiles per T-L1 bucket, attributes the
//! main wait source of every round and summarizes drop reasons.
//!
//! It is a pure function over a slice: it emits nothing, touches no bus, reads
//! no clock and never infers a stage the events do not carry. A stage without
//! an event kind stays empty for every round; see [`Stage::sources`].
//!
//! See `docs/PERF.md` for the field table, the formulas and the usage.

use super::event::{EventKind, ObsEvent, TriggerRef};
use super::projection::LatencyStats;
use super::{number, percentile, text};
use crate::{
    inference::{Effort, Protocol},
    security::Rule,
    timing::{BucketKey, ImageLoad, ImageTier, LatencyConfig},
};
use serde::{Deserialize, Serialize, Serializer};
use serde::de::value::{Error as DeValueError, StrDeserializer};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

/// One stage of a round, in pipeline order.
///
/// The first eight are the stages the audit asks to be recorded; `Committed`
/// and `Finished` close the round. A stage whose [`Stage::sources`] is empty
/// has no event kind in the vocabulary and is never filled in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// The plan fired: `trigger.fired`.
    PlanFired,
    /// The round entered the program queue: an accepted `program.enqueued`.
    Enqueued,
    /// The request was issued (T-L1 `sent_us`). No event kind carries it.
    RequestSent,
    /// First content: `round.first_token`.
    FirstToken,
    /// The first complete action was parsed (T-L1 `first_intent_us`). No event
    /// kind carries it.
    FirstCompleteAction,
    /// The first action passed validation and holds its resources (T-L1
    /// `first_action_us`): `round.first_action`.
    ResourcesHeld,
    /// First `effect.applied` with a device ticket or matching dispatch.
    DeviceAck,
    /// The effect was observed (T-L1 `observed_us`). No event kind carries it.
    VisibleChange,
    /// The round was committed: `round.committed`.
    Committed,
    /// The round ended: `round.finished` or `round.aborted`.
    Finished,
}

impl Stage {
    /// Every stage, in pipeline order.
    pub const ALL: [Stage; 10] = [
        Stage::PlanFired,
        Stage::Enqueued,
        Stage::RequestSent,
        Stage::FirstToken,
        Stage::FirstCompleteAction,
        Stage::ResourcesHeld,
        Stage::DeviceAck,
        Stage::VisibleChange,
        Stage::Committed,
        Stage::Finished,
    ];

    /// Wire names of the event kinds that restore the stage. Empty means the
    /// vocabulary of section 9 has no event for it; the stage is a gap and is
    /// reported as such, never derived from a neighbour.
    pub fn sources(self) -> &'static [&'static str] {
        match self {
            Stage::PlanFired => &["trigger.fired"],
            Stage::Enqueued => &["program.enqueued"],
            Stage::RequestSent => &[],
            Stage::FirstToken => &["round.first_token"],
            Stage::FirstCompleteAction => &[],
            Stage::ResourcesHeld => &["round.first_action"],
            Stage::DeviceAck => &["effect.applied"],
            Stage::VisibleChange => &[],
            Stage::Committed => &["round.committed"],
            Stage::Finished => &["round.finished", "round.aborted"],
        }
    }
}

/// Stage timestamps of one round on the host's monotonic microsecond clock.
/// `None` means the stage was not observed; it is never inferred.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RoundStages {
    pub plan_fired_us: Option<u64>,
    pub enqueued_us: Option<u64>,
    /// Always `None`: no event kind carries it.
    pub request_sent_us: Option<u64>,
    pub first_token_us: Option<u64>,
    /// Always `None`: no event kind carries it.
    pub first_complete_action_us: Option<u64>,
    pub resources_held_us: Option<u64>,
    pub device_ack_us: Option<u64>,
    /// Always `None`: no event kind carries it.
    pub visible_change_us: Option<u64>,
    pub committed_us: Option<u64>,
    pub finished_us: Option<u64>,
    /// `round.started`: the anchor every "time to X" duration is measured from.
    pub started_us: Option<u64>,
    /// `round.assembled`: input assembly finished.
    pub assembled_us: Option<u64>,
    /// `program.started`: the round left the program queue.
    pub program_started_us: Option<u64>,
    /// Earliest `effect.queued` of the round.
    pub effect_queued_us: Option<u64>,
    /// Earliest `effect.dispatched` of the round.
    pub effect_dispatched_us: Option<u64>,
}

impl RoundStages {
    /// Timestamp of one of the ten stages.
    pub fn get(&self, stage: Stage) -> Option<u64> {
        match stage {
            Stage::PlanFired => self.plan_fired_us,
            Stage::Enqueued => self.enqueued_us,
            Stage::RequestSent => self.request_sent_us,
            Stage::FirstToken => self.first_token_us,
            Stage::FirstCompleteAction => self.first_complete_action_us,
            Stage::ResourcesHeld => self.resources_held_us,
            Stage::DeviceAck => self.device_ack_us,
            Stage::VisibleChange => self.visible_change_us,
            Stage::Committed => self.committed_us,
            Stage::Finished => self.finished_us,
        }
    }

    /// The stages this round has no timestamp for, in pipeline order.
    pub fn missing(&self) -> Vec<Stage> {
        Stage::ALL
            .into_iter()
            .filter(|&stage| self.get(stage).is_none())
            .collect()
    }
}

/// Stage durations of one round in microseconds. A duration needs both of its
/// stages; a pair in the wrong order yields `None` and counts as a
/// contradiction, it is never negated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RoundDurations {
    /// `started − plan_fired`.
    pub plan_to_start_us: Option<u64>,
    /// `program_started − enqueued`: the round waited in the program queue.
    pub queue_wait_us: Option<u64>,
    /// `first_token − started`.
    pub to_first_token_us: Option<u64>,
    /// `resources_held − started`.
    pub to_resources_held_us: Option<u64>,
    /// `device_ack − started`.
    pub to_device_ack_us: Option<u64>,
    /// `committed − started`.
    pub to_commit_us: Option<u64>,
    /// `finished − started`.
    pub span_us: Option<u64>,
    /// Dispatch minus queue time of the first dispatched effect.
    pub first_effect_queue_us: Option<u64>,
    /// First device acknowledgement minus that effect's own dispatch time.
    pub first_device_commit_us: Option<u64>,
}

/// Last state an effect event put an effect in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    Queued,
    Dispatched,
    Applied,
    Rejected,
    Uncertain,
}

/// One effect of a round, keyed by `(round, effect_id)`. An effect event that
/// carries no `effect_id` is never merged with another one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EffectReport {
    pub effect_id: Option<u64>,
    pub op: Option<String>,
    pub status: Option<EffectStatus>,
    pub queued_us: Option<u64>,
    pub dispatched_us: Option<u64>,
    /// `effect.applied`, `effect.rejected` or `effect.uncertain`.
    pub settled_us: Option<u64>,
    pub reason: Option<String>,
    /// Guard rule id of a host-side refusal, for example `S01`.
    pub rule: Option<String>,
    /// `settled − dispatched` for an applied effect: the device commit sample
    /// of `docs/OBSERVABILITY.md` section 5.
    pub device_commit_us: Option<u64>,
    /// `settled − dispatched` whatever the outcome: how long the device took
    /// to answer.
    pub device_settle_us: Option<u64>,
    /// `direct`, `macro_step` or `unattributed`; missing in an old event.
    pub origin: Option<String>,
    pub root_round: Option<u64>,
    pub parent_round: Option<u64>,
    pub invocation: Option<u64>,
    pub step: Option<String>,
    pub step_ticket: Option<u64>,
    /// `[kernel, sequence]` of the macro step's local kernel stream.
    pub stream: Option<Vec<u64>>,
    /// Adapter ticket of a dispatched/settled device request.
    pub ticket: Option<u64>,
}

/// What makes two rounds comparable: the five parts of the T-L1
/// `timing::BucketKey`. The event vocabulary does not define where a route is
/// carried, so every part is optional; a part the events do not carry stays
/// `None` and a round with an unknown part never shares a bucket with a known
/// one.
///
/// The image part is the T-L1 tier, not the raw load: two rounds whose raw
/// loads fall in the same tier of the default `ImageTiers` share a bucket.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub protocol: Option<Protocol>,
    /// Tier of the round's raw image load under the default T-L1 bounds.
    pub image_tier: Option<ImageTier>,
}

impl Bucket {
    /// The T-L1 bucket key, when the events carried every part of the route.
    /// It is the key the host records its own timelines under.
    pub fn timing_key(&self) -> Option<BucketKey> {
        Some(BucketKey {
            model: self.model.clone()?,
            provider: self.provider.clone()?,
            effort: self.effort?,
            protocol: self.protocol?,
            image_tier: self.image_tier?,
        })
    }

    fn order(&self) -> BucketOrder<'_> {
        BucketOrder {
            provider: self.provider.as_deref(),
            model: self.model.as_deref(),
            effort: self.effort.map(effort_rank),
            protocol: self.protocol.map(protocol_rank),
            image_tier: self.image_tier.map(ImageTier::index),
        }
    }
}

/// The fixed order of buckets in a report: an unknown part sorts before a
/// known one, and the fields compare in declaration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BucketOrder<'a> {
    provider: Option<&'a str>,
    model: Option<&'a str>,
    effort: Option<u8>,
    protocol: Option<u8>,
    image_tier: Option<usize>,
}

impl std::hash::Hash for Bucket {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.provider.hash(state);
        self.model.hash(state);
        self.effort.map(effort_rank).hash(state);
        self.protocol.map(protocol_rank).hash(state);
        self.image_tier.hash(state);
    }
}

impl Serialize for Bucket {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = serializer.serialize_struct("Bucket", 5)?;
        out.serialize_field("provider", &self.provider)?;
        out.serialize_field("model", &self.model)?;
        out.serialize_field("effort", &self.effort)?;
        out.serialize_field("protocol", &self.protocol)?;
        out.serialize_field("image_tier", &self.image_tier.map(ImageTier::index))?;
        out.end()
    }
}

fn effort_rank(effort: Effort) -> u8 {
    match effort {
        Effort::None => 0,
        Effort::Low => 1,
        Effort::Medium => 2,
        Effort::High => 3,
        Effort::Xhigh => 4,
        Effort::Max => 5,
    }
}

#[derive(Hash, PartialEq, Eq)]
struct BucketRef<'a> {
    provider: Option<&'a str>,
    model: Option<&'a str>,
    effort: Option<u8>,
    protocol: Option<u8>,
    image_tier: Option<ImageTier>,
}

impl<'a> BucketRef<'a> {
    fn of(bucket: &'a Bucket) -> Self {
        Self {
            provider: bucket.provider.as_deref(),
            model: bucket.model.as_deref(),
            effort: bucket.effort.map(effort_rank),
            protocol: bucket.protocol.map(protocol_rank),
            image_tier: bucket.image_tier,
        }
    }
}

fn protocol_rank(protocol: Protocol) -> u8 {
    match protocol {
        Protocol::Functions => 0,
        Protocol::Compact => 1,
        Protocol::Symbols => 2,
    }
}

/// The raw load on the wire: `[images, pixels]`.
fn serialize_image_load<S: Serializer>(
    load: &Option<ImageLoad>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    load.map(|load| (load.images, load.pixels))
        .serialize(serializer)
}

/// Why a round waited.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitSource {
    /// Budget admission: `admission.wait` or `admission.denied`.
    Admission,
    /// The program queue or the effect queue before dispatch.
    Queue,
    /// The device: a rejected or uncertain effect, or the time it took to answer.
    Device,
    /// The program itself: its own execution, or a cancellation.
    Program,
    /// The model itself: an LLM round from start to first content.
    Model,
    /// The events do not say.
    Unknown,
}

/// Measured wait per source, in microseconds. `None` means the events do not
/// carry both ends of the wait.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WaitTimes {
    /// Sum of `waited_us` over the round's `admission.wait` events. Zero when
    /// the round has none.
    pub admission_us: u64,
    /// Program queue wait plus the queue wait of every effect before dispatch.
    pub queue_us: Option<u64>,
    /// Sum over effects of `settled − dispatched`.
    pub device_us: Option<u64>,
    /// For a round with `program.started`: `finished − program_started` minus
    /// the time its effects spent queued or on the device and minus the
    /// admission waits reported inside that window, saturating at zero.
    pub program_us: Option<u64>,
    /// For an LLM round: `first_token − started`, or `resources_held − started`
    /// when no first token was observed, minus the admission waits reported
    /// inside that window, saturating at zero. Without a `sent` event this
    /// still includes everything else between the start of the round and the
    /// first content.
    pub model_us: Option<u64>,
}

/// Wait attribution of one round.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WaitAttribution {
    /// The source with the greatest measured wait among those with evidence.
    /// Ties go to the earlier source in the order `Admission`, `Queue`,
    /// `Device`, `Program`, `Model`. `Unknown` when no source has evidence.
    pub source: WaitSource,
    pub waited: WaitTimes,
    pub admission_waits: u32,
    pub admission_denied: u32,
    /// `program.enqueued` events that reported `queued: false`.
    pub queue_retries: u32,
    pub device_rejected: u32,
    pub device_uncertain: u32,
    pub program_cancelled: u32,
}

/// One round as the events describe it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RoundReport {
    pub round: u64,
    /// Trigger label, `T1` or `T1.2`.
    pub trigger: Option<String>,
    /// `round.started` `target`: `llm`, `program` or `macro`.
    pub target: Option<String>,
    pub bucket: Bucket,
    /// Raw image load the round's events reported: image count and total pixel
    /// area. It is not part of the bucket; the bucket uses its tier.
    #[serde(serialize_with = "serialize_image_load")]
    pub image_load: Option<ImageLoad>,
    pub stages: RoundStages,
    pub durations: RoundDurations,
    /// Direct effects of this round, in order of first appearance.
    pub effects: Vec<EffectReport>,
    /// Macro-step effects attributed to this round as their direct parent.
    /// They stay separate from `effects` and round stage timings so derived work
    /// is never mixed into model/program TTFA; each effect appears in exactly
    /// one round's list.
    pub derived_effects: Vec<EffectReport>,
    pub wait: WaitAttribution,
    pub outcome: Option<String>,
    pub abort_reason: Option<String>,
    pub branch: Option<String>,
    /// `trigger.fired` events could belong to this round but cannot be told
    /// apart, so `stages.plan_fired_us` is empty on purpose. See
    /// `LatencyReport::from_events`.
    pub plan_fired_unknown: bool,
    /// Durations whose end precedes their start. Each is reported as `None`.
    /// Round-level and per-effect durations are counted separately, so one
    /// contradictory pair can count more than once.
    pub contradictions: u32,
    /// Earliest and latest `at_us` among the events of this round.
    pub first_at_us: u64,
    pub last_at_us: u64,
}

/// Quantiles of every duration, in microseconds. Each series uses the
/// nearest-rank percentile of `docs/OBSERVABILITY.md` section 5.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StageStats {
    pub plan_to_start: LatencyStats,
    pub queue_wait: LatencyStats,
    pub to_first_token: LatencyStats,
    pub to_resources_held: LatencyStats,
    pub to_device_ack: LatencyStats,
    pub to_commit: LatencyStats,
    pub span: LatencyStats,
    pub first_effect_queue: LatencyStats,
    pub first_device_commit: LatencyStats,
    /// One sample per applied effect.
    pub device_commit: LatencyStats,
}

/// One bucket and the rounds in it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct BucketReport {
    pub bucket: Bucket,
    pub rounds: u64,
    pub stats: StageStats,
}

/// How many rounds had each main wait source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WaitSourceCounts {
    pub admission: u64,
    pub queue: u64,
    pub device: u64,
    pub program: u64,
    pub model: u64,
    pub unknown: u64,
}

impl WaitSourceCounts {
    fn add(&mut self, source: WaitSource) {
        match source {
            WaitSource::Admission => self.admission += 1,
            WaitSource::Queue => self.queue += 1,
            WaitSource::Device => self.device += 1,
            WaitSource::Program => self.program += 1,
            WaitSource::Model => self.model += 1,
            WaitSource::Unknown => self.unknown += 1,
        }
    }
}

/// Measured wait summed over all rounds, per source, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WaitTotals {
    pub admission_us: u64,
    pub queue_us: u64,
    pub device_us: u64,
    pub program_us: u64,
    pub model_us: u64,
}

impl WaitTotals {
    fn add(&mut self, waited: &WaitTimes) {
        self.admission_us = self.admission_us.saturating_add(waited.admission_us);
        self.queue_us = self.queue_us.saturating_add(waited.queue_us.unwrap_or(0));
        self.device_us = self.device_us.saturating_add(waited.device_us.unwrap_or(0));
        self.program_us = self.program_us.saturating_add(waited.program_us.unwrap_or(0));
        self.model_us = self.model_us.saturating_add(waited.model_us.unwrap_or(0));
    }
}

/// Why things were dropped, in the four classes the audit names plus a
/// remainder. A class counts units: frames for frame events, effects for
/// effect events, rounds or programs otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DropSummary {
    /// `frame.missing`, by `count`.
    pub frame_missing: u64,
    /// Effects rejected as too old (guard rule `stale_scene`, or a reason that
    /// says stale, too old or expired) and frames dropped for the same reason.
    pub stale: u64,
    /// Effects a guard rule refused.
    pub guard_veto: u64,
    /// Frames dropped for budget or capacity, and `admission.denied`.
    pub budget_degraded: u64,
    /// Everything else that did not complete: other rejected or uncertain
    /// effects, aborted rounds and cancelled programs.
    pub other: u64,
    /// Every drop event by `"<kind> <reason>"`, in lexical order. The value is
    /// the number of events, so the map sums to the number of drop events.
    pub reasons: BTreeMap<String, u64>,
}

/// How many rounds carry each stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StageCoverage {
    pub stage: Stage,
    pub rounds: u64,
}

/// Everything the analyzer restores from one event snapshot.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LatencyReport {
    pub events: u64,
    pub first_at_us: Option<u64>,
    pub last_at_us: Option<u64>,
    /// Rounds by first event time, then by round id.
    pub rounds: Vec<RoundReport>,
    /// Buckets in a fixed order; the bucket with no known part is the unknown
    /// route and never shares samples with a known one.
    pub buckets: Vec<BucketReport>,
    /// Every round, plus the applied effects that carry no round.
    pub overall: StageStats,
    pub wait_sources: WaitSourceCounts,
    /// Measured wait per source. Every source is the sum over rounds, except
    /// `admission_us`: the admission waits that carry no round are part of it
    /// as well, so it is all the admission waiting the stream measured. A
    /// round's own `wait` is unchanged.
    pub waited_us: WaitTotals,
    pub drops: DropSummary,
    /// Rounds whose plan trigger is `unknown`.
    pub plan_fired_unknown: u64,
    /// Effect events that carried neither a `round` nor macro attribution.
    pub effects_without_round: u64,
    /// One entry per unattributed effect event without a `round`, in stream
    /// order. Such an event is never merged with another one, whatever
    /// `effect_id` it carries, as in the projection.
    pub unassigned_effects: Vec<EffectReport>,
    /// Attributed macro-step effects (all parents), grouped by `(invocation,
    /// effect_id, step)` instead of by `round`. The same reports are referenced
    /// from their direct parent round's `derived_effects`.
    pub derived_effects: Vec<EffectReport>,
    /// Number of attributed effect events that carried no `round`.
    pub derived_effect_events: u64,
    /// `admission.wait` events that carried no `round`, and their `waited_us`.
    /// The host reports an admission wait before the round exists, so a real
    /// host stream has all of its admission waits here; they are part of
    /// `waited_us.admission_us` too, and are not counted in `wait_sources`.
    pub admission_waits_without_round: u64,
    pub admission_waited_us_without_round: u64,
    /// Rounds that carry each stage.
    pub coverage: Vec<StageCoverage>,
    /// Stages no event kind can restore.
    pub stages_without_event: Vec<Stage>,
}

impl Default for LatencyReport {
    /// The report of no events.
    fn default() -> Self {
        Self::from_events(&[])
    }
}

impl LatencyReport {
    /// Analyze one snapshot. The result does not depend on the order of
    /// `events`: they are read by host time, then by bus sequence.
    pub fn from_events<'a>(events: &'a [ObsEvent]) -> Self {
        let mut rounds: HashMap<u64, RoundBuilder> = HashMap::new();
        let mut round_order: Vec<u64> = Vec::new();
        let mut unassigned_effects: Vec<EffectReport> = Vec::new();
        let mut effects_without_round = 0u64;
        let mut derived_builders: Vec<EffectBuilder> = Vec::new();
        let mut derived_index: HashMap<(Option<u64>, Option<u64>, Option<&'a str>), usize> =
            HashMap::new();
        let mut derived_effect_events = 0u64;
        let mut drops = DropTally::default();
        let mut fired: HashMap<TriggerRef, Vec<Fired>> = HashMap::new();
        let mut fired_by_round: HashMap<u64, u64> = HashMap::new();
        let mut waits_without_round = (0u64, 0u64);
        let mut first_at_us: Option<u64> = None;
        let mut last_at_us: Option<u64> = None;

        let mut observe_event = |event: &'a ObsEvent| {
            first_at_us = Some(first_at_us.map_or(event.at_us, |first| first.min(event.at_us)));
            last_at_us = Some(last_at_us.map_or(event.at_us, |last| last.max(event.at_us)));
            drops.observe(event);

            if event.kind == EventKind::TriggerFired {
                if let Some(reference) = event.trigger_ref() {
                    fired.entry(reference).or_default().push(Fired {
                        at_us: event.at_us,
                        seq: event.seq,
                        round: event.round,
                    });
                }
                if let Some(id) = event.round {
                    fired_by_round.entry(id).or_insert(event.at_us);
                }
            }

            let Some(id) = event.round else {
                if is_effect_kind(&event.kind) {
                    if number(&event.data, "invocation").is_some() {
                        // Attributed macro-step effect: no round of its own, but
                        // grouped by invocation and effect id (step disambiguates
                        // any future duplicates). Concurrent macros can share the
                        // same local effect_id without merging here.
                        derived_effect_events += 1;
                        let step = event.data.get("step").and_then(Value::as_str);
                        let key = (
                            number(&event.data, "invocation"),
                            number(&event.data, "effect_id"),
                            step,
                        );
                        let position = *derived_index.entry(key).or_insert_with(|| {
                            derived_builders.push(EffectBuilder {
                                effect_id: number(&event.data, "effect_id"),
                                ..EffectBuilder::default()
                            });
                            derived_builders.len() - 1
                        });
                        apply_effect(&mut derived_builders[position], event);
                    } else {
                        effects_without_round += 1;
                        // No round and no attribution: as in the projection, the
                        // event is an entry of its own whatever `effect_id` it carries.
                        let mut effect = EffectBuilder {
                            effect_id: number(&event.data, "effect_id"),
                            ..EffectBuilder::default()
                        };
                        apply_effect(&mut effect, event);
                        unassigned_effects.push(effect.into_report(&mut 0));
                    }
                } else if event.kind == EventKind::AdmissionWait {
                    waits_without_round.0 += 1;
                    waits_without_round.1 = waits_without_round
                        .1
                        .saturating_add(waited_us(&event.data).unwrap_or(0));
                }
                return;
            };

            let builder = rounds.entry(id).or_insert_with(|| {
                round_order.push(id);
                RoundBuilder::new(event.at_us, event.seq)
            });
            builder.observe(event);
        };

        let already_sorted = events
            .windows(2)
            .all(|w| (w[0].at_us, w[0].seq) <= (w[1].at_us, w[1].seq));
        if already_sorted {
            for event in events {
                observe_event(event);
            }
        } else {
            let mut order: Vec<usize> = (0..events.len()).collect();
            order.sort_by_key(|&index| (events[index].at_us, events[index].seq));
            for index in order {
                observe_event(&events[index]);
            }
        }

        // Derived macro effects belong to the direct parent round as a separate
        // list and are never folded into that round's direct `effects` or its
        // stages. They are counted once in `Samples::add_round` below.
        let mut derived_by_parent: HashMap<u64, Vec<EffectReport>> = HashMap::new();
        let mut derived_contradictions: HashMap<u64, u32> = HashMap::new();
        let mut all_derived: Vec<EffectReport> = Vec::with_capacity(derived_builders.len());
        for builder in derived_builders {
            let mut contradictions = 0u32;
            let effect = builder.into_report(&mut contradictions);
            let parent = effect.parent_round.or(effect.root_round);
            if let Some(parent) = parent {
                *derived_contradictions.entry(parent).or_default() += contradictions;
                derived_by_parent.entry(parent).or_default().push(effect.clone());
            }
            all_derived.push(effect);
        }

        // `trigger.fired` carries no round in the host's stream, so a round's
        // fire has to be inferred; see `plan_fired`. The started events of
        // every trigger bound the window a round's fire can lie in.
        let mut starts: HashMap<TriggerRef, Vec<EventKey>> = HashMap::new();
        for &id in &round_order {
            let builder = &rounds[&id];
            if let (Some(reference), Some(key)) = (builder.trigger, builder.started_key) {
                starts.entry(reference).or_default().push(key);
            }
        }
        for list in starts.values_mut() {
            list.sort_unstable();
        }
        let mut overall = Samples::default();
        let mut wait_sources = WaitSourceCounts::default();
        let mut waited_us = WaitTotals::default();
        let mut coverage = [0u64; Stage::ALL.len()];
        let mut plan_fired_unknown = 0u64;

        let mut reports: Vec<RoundReport> = Vec::with_capacity(round_order.len());
        for &id in &round_order {
            let builder = rounds.remove(&id).expect("round was just indexed");
            let plan = plan_fired(id, &builder, &fired, &fired_by_round, &starts);
            let mut report = builder.finish(id, plan);
            if let Some(list) = derived_by_parent.remove(&id) {
                report.derived_effects = list;
            }
            if let Some(extra) = derived_contradictions.remove(&id) {
                report.contradictions = report.contradictions.saturating_add(extra);
            }
            if report.plan_fired_unknown {
                plan_fired_unknown += 1;
            }
            for (position, stage) in Stage::ALL.into_iter().enumerate() {
                if report.stages.get(stage).is_some() {
                    coverage[position] += 1;
                }
            }
            wait_sources.add(report.wait.source);
            waited_us.add(&report.wait.waited);
            overall.add_round(&report);
            reports.push(report);
        }
        reports.sort_by_key(|report| (report.first_at_us, report.round));

        let mut bucket_index: HashMap<BucketRef<'_>, usize> = HashMap::new();
        let mut bucket_samples: Vec<(&Bucket, u64, Samples)> = Vec::new();
        for report in &reports {
            let key = BucketRef::of(&report.bucket);
            let slot = *bucket_index.entry(key).or_insert_with(|| {
                bucket_samples.push((&report.bucket, 0, Samples::default()));
                bucket_samples.len() - 1
            });
            let (_, count, samples) = &mut bucket_samples[slot];
            *count += 1;
            samples.add_round(report);
        }

        let mut buckets: Vec<BucketReport> = bucket_samples
            .into_iter()
            .map(|(bucket, rounds, samples)| BucketReport {
                bucket: bucket.clone(),
                rounds,
                stats: samples.finish(),
            })
            .collect();
        buckets.sort_by(|left, right| left.bucket.order().cmp(&right.bucket.order()));

        // The host reports an admission wait before the round exists, so the
        // event carries no round. It is counted in
        // `admission_waited_us_without_round` and also in the admission total,
        // which is then all the admission waiting this stream measured.
        // `wait_sources` and the other sources stay per-round.
        waited_us.admission_us = waited_us.admission_us.saturating_add(waits_without_round.1);

        LatencyReport {
            events: events.len() as u64,
            first_at_us,
            last_at_us,
            rounds: reports,
            buckets,
            overall: overall.finish(),
            wait_sources,
            waited_us,
            drops: drops.finish(),
            plan_fired_unknown,
            effects_without_round,
            unassigned_effects,
            derived_effects: all_derived,
            derived_effect_events,
            admission_waits_without_round: waits_without_round.0,
            admission_waited_us_without_round: waits_without_round.1,
            coverage: Stage::ALL
                .into_iter()
                .zip(coverage)
                .map(|(stage, rounds)| StageCoverage { stage, rounds })
                .collect(),
            stages_without_event: Stage::ALL
                .into_iter()
                .filter(|stage| stage.sources().is_empty())
                .collect(),
        }
    }

    /// Analyze the lines of a JSONL file written by `obs::sink::JsonlSink`.
    /// Blank lines are skipped; a line that is not one event is an error.
    pub fn from_jsonl(text: &str) -> Result<Self, serde_json::Error> {
        let mut events = Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            events.push(serde_json::from_str::<ObsEvent>(line)?);
        }
        Ok(Self::from_events(&events))
    }

    /// The report of one round.
    pub fn round(&self, id: u64) -> Option<&RoundReport> {
        self.rounds.iter().find(|report| report.round == id)
    }

    /// The report of one bucket.
    pub fn bucket(&self, bucket: &Bucket) -> Option<&BucketReport> {
        self.buckets.iter().find(|report| report.bucket == *bucket)
    }
}

/// One `trigger.fired` event.
struct Fired {
    at_us: u64,
    seq: u64,
    round: Option<u64>,
}

/// Position of an event in canonical order: host time, then bus sequence.
type EventKey = (u64, u64);

/// How the plan trigger of a round was determined.
enum PlanFired {
    Known(u64),
    /// Candidates exist but cannot be told apart.
    Unknown,
    /// No candidate at all.
    Absent,
}

/// The `trigger.fired` event that started a round.
///
/// A fire that names its round is taken as it is. Otherwise the host's
/// invariant is used: a fire is immediately followed by the `round.started`
/// of its own round, on the same trigger. A round whose `round.started` is in
/// the snapshot therefore owns the fires of its trigger between the start of
/// the previous started round of that trigger and its own start. Exactly one
/// candidate is its fire, more than one is `Unknown`, none is `Absent`.
///
/// A round without `round.started` cannot be told from a later round that
/// took the fire: any fire of its trigger before its first event makes it
/// `Unknown`. An incomplete snapshot or a producer that does not pair a fire
/// with a start is reported, never guessed.
fn plan_fired(
    id: u64,
    builder: &RoundBuilder,
    fired: &HashMap<TriggerRef, Vec<Fired>>,
    fired_by_round: &HashMap<u64, u64>,
    starts: &HashMap<TriggerRef, Vec<EventKey>>,
) -> PlanFired {
    if let Some(at_us) = fired_by_round.get(&id) {
        return PlanFired::Known(*at_us);
    }
    let Some(reference) = builder.trigger else {
        return PlanFired::Absent;
    };
    let Some(fires) = fired.get(&reference) else {
        return PlanFired::Absent;
    };
    let candidate = |fire: &Fired, key: (u64, u64)| {
        fire.round.is_none() && (fire.at_us, fire.seq) <= key
    };
    let Some(started) = builder.started_key else {
        return if fires.iter().any(|fire| candidate(fire, builder.first_key)) {
            PlanFired::Unknown
        } else {
            PlanFired::Absent
        };
    };
    let previous = starts.get(&reference).and_then(|list| {
        let before = list.partition_point(|key| *key < started);
        before.checked_sub(1).map(|index| list[index])
    });
    let mut candidates = fires.iter().filter(|fire| {
        candidate(fire, started) && previous.is_none_or(|key| (fire.at_us, fire.seq) > key)
    });
    match (candidates.next(), candidates.next()) {
        (Some(fire), None) => PlanFired::Known(fire.at_us),
        (Some(_), Some(_)) => PlanFired::Unknown,
        (None, _) => PlanFired::Absent,
    }
}

#[derive(Default)]
struct RoundBuilder {
    trigger: Option<TriggerRef>,
    target: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    effort: Option<Effort>,
    protocol: Option<Protocol>,
    image_load: Option<ImageLoad>,
    stages: RoundStages,
    outcome: Option<String>,
    abort_reason: Option<String>,
    branch: Option<String>,
    effects: Vec<EffectBuilder>,
    effect_index: HashMap<u64, usize>,
    first_dispatch: Option<usize>,
    admission_waits: u32,
    admission_denied: u32,
    admission_waited_us: u64,
    /// `(at_us, waited_us)` of every `admission.wait` event of the round.
    admission_wait_list: Vec<(u64, u64)>,
    queue_retries: u32,
    program_cancelled: u32,
    /// Key of the earliest `round.started` event of the round.
    started_key: Option<(u64, u64)>,
    first_key: (u64, u64),
    first_at_us: u64,
    last_at_us: u64,
}

impl RoundBuilder {
    fn new(at_us: u64, seq: u64) -> Self {
        Self {
            first_key: (at_us, seq),
            first_at_us: at_us,
            last_at_us: at_us,
            ..Self::default()
        }
    }

    fn observe(&mut self, event: &ObsEvent) {
        self.first_at_us = self.first_at_us.min(event.at_us);
        self.last_at_us = self.last_at_us.max(event.at_us);
        if self.trigger.is_none() {
            self.trigger = event.trigger_ref();
        }
        self.read_route(&event.data);
        let data = &event.data;
        match &event.kind {
            EventKind::RoundStarted => {
                earliest(&mut self.stages.started_us, event.at_us);
                if self.started_key.is_none() {
                    self.started_key = Some((event.at_us, event.seq));
                }
                if self.target.is_none() {
                    self.target = text(data, "target");
                }
            }
            EventKind::RoundAssembled => earliest(&mut self.stages.assembled_us, event.at_us),
            EventKind::RoundFirstToken => earliest(&mut self.stages.first_token_us, event.at_us),
            EventKind::RoundFirstAction => {
                earliest(&mut self.stages.resources_held_us, event.at_us);
            }
            EventKind::RoundCommitted => {
                earliest(&mut self.stages.committed_us, event.at_us);
                if self.branch.is_none() {
                    self.branch = text(data, "branch");
                }
            }
            EventKind::RoundFinished => {
                earliest(&mut self.stages.finished_us, event.at_us);
                if self.outcome.is_none() {
                    self.outcome = text(data, "outcome");
                }
            }
            EventKind::RoundAborted => {
                earliest(&mut self.stages.finished_us, event.at_us);
                if self.abort_reason.is_none() {
                    self.abort_reason = text(data, "reason");
                }
            }
            EventKind::ProgramEnqueued => {
                // `queued: false` means the lane was full and the host retries:
                // the round is not in the queue yet.
                if flag(data, "queued") == Some(false) {
                    self.queue_retries += 1;
                } else {
                    earliest(&mut self.stages.enqueued_us, event.at_us);
                }
            }
            EventKind::ProgramStarted => {
                earliest(&mut self.stages.program_started_us, event.at_us);
            }
            EventKind::ProgramCancelled => self.program_cancelled += 1,
            EventKind::AdmissionWait => {
                self.admission_waits += 1;
                let waited = waited_us(data).unwrap_or(0);
                self.admission_waited_us = self.admission_waited_us.saturating_add(waited);
                self.admission_wait_list.push((event.at_us, waited));
            }
            EventKind::AdmissionDenied => self.admission_denied += 1,
            kind if is_effect_kind(kind) => {
                let slot = effect_slot(&mut self.effects, &mut self.effect_index, event);
                if event.kind == EventKind::EffectDispatched {
                    // Events arrive in (host time, bus sequence) order.
                    self.first_dispatch.get_or_insert(slot);
                }
                apply_effect(&mut self.effects[slot], event);
            }
            _ => {}
        }
    }

    /// The route is not part of the event vocabulary. A producer may put
    /// `model`, `provider`, `effort`, `protocol`, `images` and `pixels` on any
    /// event of the round; the first event that carries a field supplies it.
    fn read_route(&mut self, data: &Value) {
        if self.model.is_none() {
            self.model = text(data, "model");
        }
        if self.provider.is_none() {
            self.provider = text(data, "provider");
        }
        if self.effort.is_none() {
            self.effort = data.get("effort").and_then(Value::as_str).and_then(|name| {
                Effort::deserialize(StrDeserializer::<DeValueError>::new(name)).ok()
            });
        }
        if self.protocol.is_none() {
            self.protocol = data.get("protocol").and_then(Value::as_str).and_then(|name| {
                Protocol::deserialize(StrDeserializer::<DeValueError>::new(name)).ok()
            });
        }
        if self.image_load.is_none() {
            self.image_load = match (number(data, "images"), number(data, "pixels")) {
                (Some(images), Some(pixels)) => Some(ImageLoad::new(
                    u32::try_from(images).unwrap_or(u32::MAX),
                    pixels,
                )),
                _ => None,
            };
        }
    }

    fn finish(self, id: u64, plan: PlanFired) -> RoundReport {
        let mut contradictions = 0u32;
        let mut stages = self.stages;
        let plan_fired_unknown = matches!(plan, PlanFired::Unknown);
        stages.plan_fired_us = match plan {
            PlanFired::Known(at_us) => Some(at_us),
            PlanFired::Unknown | PlanFired::Absent => None,
        };

        let mut effects: Vec<EffectReport> = Vec::with_capacity(self.effects.len());
        let mut effect_queue_us: Option<u64> = None;
        let mut device_us: Option<u64> = None;
        let mut queued_to_settled_us = 0u64;
        let dispatched = self.first_dispatch.map(|slot| &self.effects[slot]);
        let first_dispatched_queued_us = dispatched.and_then(|effect| effect.queued_us);
        stages.effect_dispatched_us = dispatched.and_then(|effect| effect.dispatched_us);
        // Effect order follows the first event for each id, not receipt order.
        // Resolve the final state first so a superseded outcome never counts.
        let acknowledged = self.effects.iter()
            .filter(|effect| effect.status == Some(EffectStatus::Applied) && effect.ack_key.is_some())
            .min_by_key(|effect| effect.ack_key);
        let first_ack_dispatched_us = acknowledged.and_then(|effect| effect.dispatched_us);
        stages.device_ack_us = acknowledged.and_then(|effect| effect.settled_us);
        for effect in self.effects {
            if let Some(at) = effect.queued_us {
                earliest(&mut stages.effect_queued_us, at);
            }
            let settle = span(effect.dispatched_us, effect.settled_us, &mut contradictions);
            if let Some(wait) = span(effect.queued_us, effect.dispatched_us, &mut contradictions) {
                effect_queue_us = Some(effect_queue_us.unwrap_or(0).saturating_add(wait));
            }
            if let Some(wait) = settle {
                device_us = Some(device_us.unwrap_or(0).saturating_add(wait));
            }
            if let Some(wait) = span(effect.queued_us, effect.settled_us, &mut contradictions) {
                queued_to_settled_us = queued_to_settled_us.saturating_add(wait);
            }
            effects.push(effect.into_report(&mut contradictions));
        }

        let durations = RoundDurations {
            plan_to_start_us: span(stages.plan_fired_us, stages.started_us, &mut contradictions),
            queue_wait_us: span(
                stages.enqueued_us,
                stages.program_started_us,
                &mut contradictions,
            ),
            to_first_token_us: span(
                stages.started_us,
                stages.first_token_us,
                &mut contradictions,
            ),
            to_resources_held_us: span(
                stages.started_us,
                stages.resources_held_us,
                &mut contradictions,
            ),
            to_device_ack_us: span(stages.started_us, stages.device_ack_us, &mut contradictions),
            to_commit_us: span(stages.started_us, stages.committed_us, &mut contradictions),
            span_us: span(stages.started_us, stages.finished_us, &mut contradictions),
            first_effect_queue_us: span(
                first_dispatched_queued_us,
                stages.effect_dispatched_us,
                &mut contradictions,
            ),
            first_device_commit_us: span(
                first_ack_dispatched_us,
                stages.device_ack_us,
                &mut contradictions,
            ),
        };

        let program_span = span(
            stages.program_started_us,
            stages.finished_us,
            &mut contradictions,
        );
        // An admission wait reported inside a window is that window's wait,
        // not the model's or the program's: it is attributed to admission only.
        let admission_inside = |start: Option<u64>, end: Option<u64>| -> u64 {
            match (start, end) {
                (Some(start), Some(end)) => self
                    .admission_wait_list
                    .iter()
                    .filter(|(at_us, _)| *at_us >= start && *at_us <= end)
                    .fold(0u64, |sum, (_, waited)| sum.saturating_add(*waited)),
                _ => 0,
            }
        };
        let model_us = if self.target.as_deref() == Some("llm") {
            let end = stages
                .first_token_us
                .or(stages.resources_held_us);
            span(stages.started_us, end, &mut contradictions).map(|elapsed| {
                elapsed.saturating_sub(admission_inside(stages.started_us, end))
            })
        } else {
            None
        };
        let waited = WaitTimes {
            admission_us: self.admission_waited_us,
            queue_us: match (durations.queue_wait_us, effect_queue_us) {
                (None, None) => None,
                (program, effects) => {
                    Some(program.unwrap_or(0).saturating_add(effects.unwrap_or(0)))
                }
            },
            device_us,
            program_us: program_span.map(|elapsed| {
                elapsed
                    .saturating_sub(queued_to_settled_us)
                    .saturating_sub(admission_inside(
                        stages.program_started_us,
                        stages.finished_us,
                    ))
            }),
            model_us,
        };
        let mut wait = WaitAttribution {
            source: WaitSource::Unknown,
            waited,
            admission_waits: self.admission_waits,
            admission_denied: self.admission_denied,
            queue_retries: self.queue_retries,
            device_rejected: effects
                .iter()
                .filter(|effect| effect.status == Some(EffectStatus::Rejected))
                .count() as u32,
            device_uncertain: effects
                .iter()
                .filter(|effect| effect.status == Some(EffectStatus::Uncertain))
                .count() as u32,
            program_cancelled: self.program_cancelled,
        };
        wait.source = main_wait_source(&wait);

        let image_tier = self
            .image_load
            .map(|load| LatencyConfig::default().image_tiers.tier(load));
        RoundReport {
            round: id,
            trigger: self.trigger.map(|reference| reference.label()),
            target: self.target,
            bucket: Bucket {
                provider: self.provider,
                model: self.model,
                effort: self.effort,
                protocol: self.protocol,
                image_tier,
            },
            image_load: self.image_load,
            stages,
            durations,
            effects,
            derived_effects: Vec::new(),
            wait,
            outcome: self.outcome,
            abort_reason: self.abort_reason,
            branch: self.branch,
            plan_fired_unknown,
            contradictions,
            first_at_us: self.first_at_us,
            last_at_us: self.last_at_us,
        }
    }
}

/// The source with the greatest measured wait among those with evidence.
/// Ties go to the earlier source in the listed order.
fn main_wait_source(wait: &WaitAttribution) -> WaitSource {
    let waited = &wait.waited;
    let candidates = [
        (
            WaitSource::Admission,
            waited.admission_us,
            wait.admission_waits + wait.admission_denied > 0,
        ),
        (
            WaitSource::Queue,
            waited.queue_us.unwrap_or(0),
            waited.queue_us.is_some_and(|wait| wait > 0) || wait.queue_retries > 0,
        ),
        (
            WaitSource::Device,
            waited.device_us.unwrap_or(0),
            waited.device_us.is_some_and(|wait| wait > 0)
                || wait.device_rejected + wait.device_uncertain > 0,
        ),
        (
            WaitSource::Program,
            waited.program_us.unwrap_or(0),
            waited.program_us.is_some_and(|wait| wait > 0) || wait.program_cancelled > 0,
        ),
        (
            WaitSource::Model,
            waited.model_us.unwrap_or(0),
            waited.model_us.is_some_and(|wait| wait > 0),
        ),
    ];
    candidates
        .into_iter()
        .enumerate()
        .filter(|(_, (_, _, evidence))| *evidence)
        .max_by_key(|(position, (_, waited, _))| (*waited, std::cmp::Reverse(*position)))
        .map_or(WaitSource::Unknown, |(_, (source, _, _))| source)
}

#[derive(Default)]
struct EffectBuilder {
    effect_id: Option<u64>,
    op: Option<String>,
    status: Option<EffectStatus>,
    queued_us: Option<u64>,
    dispatched_us: Option<u64>,
    settled_us: Option<u64>,
    ack_key: Option<EventKey>,
    reason: Option<String>,
    rule: Option<String>,
    origin: Option<String>,
    root_round: Option<u64>,
    parent_round: Option<u64>,
    invocation: Option<u64>,
    step: Option<String>,
    step_ticket: Option<u64>,
    stream: Option<Vec<u64>>,
    ticket: Option<u64>,
}

impl EffectBuilder {
    fn into_report(self, contradictions: &mut u32) -> EffectReport {
        let settle = span(self.dispatched_us, self.settled_us, contradictions);
        EffectReport {
            effect_id: self.effect_id,
            op: self.op,
            status: self.status,
            queued_us: self.queued_us,
            dispatched_us: self.dispatched_us,
            settled_us: self.settled_us,
            reason: self.reason,
            rule: self.rule,
            device_commit_us: (self.status == Some(EffectStatus::Applied))
                .then_some(settle)
                .flatten(),
            device_settle_us: settle,
            origin: self.origin,
            root_round: self.root_round,
            parent_round: self.parent_round,
            invocation: self.invocation,
            step: self.step,
            step_ticket: self.step_ticket,
            stream: self.stream,
            ticket: self.ticket,
        }
    }
}

fn is_effect_kind(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::EffectQueued
            | EventKind::EffectDispatched
            | EventKind::EffectApplied
            | EventKind::EffectRejected
            | EventKind::EffectUncertain
    )
}

/// The entry an effect event belongs to. An event without `effect_id` always
/// opens its own entry, so it is never merged with another effect.
fn effect_slot(
    list: &mut Vec<EffectBuilder>,
    index: &mut HashMap<u64, usize>,
    event: &ObsEvent,
) -> usize {
    match number(&event.data, "effect_id") {
        Some(id) => *index.entry(id).or_insert_with(|| {
            list.push(EffectBuilder {
                effect_id: Some(id),
                ..EffectBuilder::default()
            });
            list.len() - 1
        }),
        None => {
            list.push(EffectBuilder::default());
            list.len() - 1
        }
    }
}

fn apply_effect(effect: &mut EffectBuilder, event: &ObsEvent) {
    let data = &event.data;
    if effect.op.is_none() {
        effect.op = text(data, "op");
    }
    if effect.origin.is_none() {
        let default_origin = if event.round.is_some() {
            "direct"
        } else {
            "unattributed"
        };
        effect.origin = text(data, "origin").or_else(|| Some(default_origin.to_owned()));
    }
    if effect.root_round.is_none() {
        effect.root_round = number(data, "root_round").or(event.round);
    }
    if effect.parent_round.is_none() {
        effect.parent_round = number(data, "parent_round").or(event.round);
    }
    if effect.invocation.is_none() {
        effect.invocation = number(data, "invocation");
    }
    if effect.step.is_none() {
        effect.step = text(data, "step");
    }
    if effect.step_ticket.is_none() {
        effect.step_ticket = number(data, "step_ticket");
    }
    if effect.stream.is_none()
        && let Some(parts) = data.get("stream").and_then(Value::as_array)
        && parts.len() == 2
        && let (Some(kernel), Some(sequence)) = (parts[0].as_u64(), parts[1].as_u64())
    {
        effect.stream = Some(vec![kernel, sequence]);
    }
    let ticket = number(data, "ticket");
    if let Some(ticket) = ticket {
        effect.ticket = Some(ticket);
    }
    let status = match event.kind {
        EventKind::EffectQueued => {
            earliest(&mut effect.queued_us, event.at_us);
            EffectStatus::Queued
        }
        EventKind::EffectDispatched => {
            earliest(&mut effect.dispatched_us, event.at_us);
            EffectStatus::Dispatched
        }
        EventKind::EffectApplied | EventKind::EffectRejected | EventKind::EffectUncertain => {
            // An effect settles once. If a stream reports two outcomes, the
            // last one is the state, as in the projection.
            effect.settled_us = Some(event.at_us);
            // Local outputs also emit effect.applied. A terminal ticket still
            // identifies a device receipt in a clipped log. Older logs may
            // have no ticket, but record a dispatch for the same effect id.
            effect.ack_key = (event.kind == EventKind::EffectApplied
                && (ticket.is_some() || effect.dispatched_us.is_some()))
                .then_some((event.at_us, event.seq));
            if let Some(reason) = text(data, "reason") {
                effect.reason = Some(reason);
            }
            if let Some(rule) = text(data, "rule") {
                effect.rule = Some(rule);
            }
            match event.kind {
                EventKind::EffectApplied => EffectStatus::Applied,
                EventKind::EffectRejected => EffectStatus::Rejected,
                _ => EffectStatus::Uncertain,
            }
        }
        _ => return,
    };
    effect.status = Some(status);
}

#[derive(Clone, Copy)]
enum DropClass {
    FrameMissing,
    Stale,
    GuardVeto,
    Budget,
    Other,
}

#[derive(Default)]
struct DropTally {
    frame_missing: u64,
    stale: u64,
    guard_veto: u64,
    budget: u64,
    other: u64,
    reasons: BTreeMap<String, u64>,
    reason_buf: String,
}

impl DropTally {
    fn observe(&mut self, event: &ObsEvent) {
        let data = &event.data;
        let count = number(data, "count").unwrap_or(1);
        let reason_str = data.get("reason").and_then(Value::as_str);
        let class = match event.kind {
            EventKind::FrameMissing => DropClass::FrameMissing,
            EventKind::FrameDropped => frame_drop_class(reason_str),
            EventKind::EffectRejected => effect_reject_class(data, reason_str),
            EventKind::AdmissionDenied => DropClass::Budget,
            EventKind::EffectUncertain | EventKind::RoundAborted | EventKind::ProgramCancelled => {
                DropClass::Other
            }
            _ => return,
        };
        match class {
            DropClass::FrameMissing => self.frame_missing = self.frame_missing.saturating_add(count),
            DropClass::Stale => self.stale = self.stale.saturating_add(count),
            DropClass::GuardVeto => self.guard_veto = self.guard_veto.saturating_add(count),
            DropClass::Budget => self.budget = self.budget.saturating_add(count),
            DropClass::Other => self.other = self.other.saturating_add(count),
        }
        let reason = reason_str.unwrap_or("(none)");
        self.reason_buf.clear();
        let _ = write!(self.reason_buf, "{} {reason}", event.kind);
        if let Some(tally) = self.reasons.get_mut(&self.reason_buf) {
            *tally += 1;
        } else {
            self.reasons.insert(self.reason_buf.clone(), 1);
        }
    }

    fn finish(self) -> DropSummary {
        DropSummary {
            frame_missing: self.frame_missing,
            stale: self.stale,
            guard_veto: self.guard_veto,
            budget_degraded: self.budget,
            other: self.other,
            reasons: self.reasons,
        }
    }
}

/// The host writes `budget` for a frame dropped to satisfy a budget and
/// `capacity` for a frame evicted by capacity pressure; both are budget.
fn frame_drop_class(reason: Option<&str>) -> DropClass {
    let reason = reason.unwrap_or_default();
    if contains_ascii_ignore_case(reason, b"budget")
        || contains_ascii_ignore_case(reason, b"capacity")
    {
        DropClass::Budget
    } else if mentions_age(reason) {
        DropClass::Stale
    } else {
        DropClass::Other
    }
}

/// A guard rule is read by name, so the class follows the rule and not the
/// spelling of its id. Without a rule only the reason text is left.
fn effect_reject_class(data: &Value, reason_str: Option<&str>) -> DropClass {
    let rule = data
        .get("rule_name")
        .or_else(|| data.get("rule"))
        .and_then(Value::as_str);
    if let Some(rule) = rule {
        let stale = Rule::deserialize(StrDeserializer::<DeValueError>::new(rule))
            .ok()
            .is_some_and(|rule| rule == Rule::StaleScene)
            || rule == Rule::StaleScene.id();
        return if stale {
            DropClass::Stale
        } else {
            DropClass::GuardVeto
        };
    }
    let reason = reason_str.unwrap_or_default();
    if mentions_age(reason) {
        DropClass::Stale
    } else {
        DropClass::Other
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let bytes = haystack.as_bytes();
    bytes
        .windows(needle_lower.len())
        .any(|window| window.eq_ignore_ascii_case(needle_lower))
}

fn mentions_age(reason: &str) -> bool {
    contains_ascii_ignore_case(reason, b"stale")
        || contains_ascii_ignore_case(reason, b"too old")
        || contains_ascii_ignore_case(reason, b"expired")
}

#[derive(Default)]
struct Samples {
    plan_to_start: Vec<u64>,
    queue_wait: Vec<u64>,
    to_first_token: Vec<u64>,
    to_resources_held: Vec<u64>,
    to_device_ack: Vec<u64>,
    to_commit: Vec<u64>,
    span: Vec<u64>,
    first_effect_queue: Vec<u64>,
    first_device_commit: Vec<u64>,
    device_commit: Vec<u64>,
}

impl Samples {
    fn add_round(&mut self, report: &RoundReport) {
        let d = &report.durations;
        push(&mut self.plan_to_start, d.plan_to_start_us);
        push(&mut self.queue_wait, d.queue_wait_us);
        push(&mut self.to_first_token, d.to_first_token_us);
        push(&mut self.to_resources_held, d.to_resources_held_us);
        push(&mut self.to_device_ack, d.to_device_ack_us);
        push(&mut self.to_commit, d.to_commit_us);
        push(&mut self.span, d.span_us);
        push(&mut self.first_effect_queue, d.first_effect_queue_us);
        push(&mut self.first_device_commit, d.first_device_commit_us);
        // Direct and derived effects are disjoint lists; each applied effect
        // contributes its device-commit sample exactly once overall.
        for effect in report.effects.iter().chain(&report.derived_effects) {
            push(&mut self.device_commit, effect.device_commit_us);
        }
    }

    fn finish(mut self) -> StageStats {
        StageStats {
            plan_to_start: stats(&mut self.plan_to_start),
            queue_wait: stats(&mut self.queue_wait),
            to_first_token: stats(&mut self.to_first_token),
            to_resources_held: stats(&mut self.to_resources_held),
            to_device_ack: stats(&mut self.to_device_ack),
            to_commit: stats(&mut self.to_commit),
            span: stats(&mut self.span),
            first_effect_queue: stats(&mut self.first_effect_queue),
            first_device_commit: stats(&mut self.first_device_commit),
            device_commit: stats(&mut self.device_commit),
        }
    }
}

fn push(samples: &mut Vec<u64>, value: Option<u64>) {
    if let Some(value) = value {
        samples.push(value);
    }
}

fn stats(samples: &mut [u64]) -> LatencyStats {
    samples.sort_unstable();
    LatencyStats {
        count: samples.len() as u64,
        min: samples.first().copied(),
        p50: percentile(samples, 50),
        p90: percentile(samples, 90),
        p99: percentile(samples, 99),
        max: samples.last().copied(),
    }
}

/// `end − start` when both stages are known and the order holds. A pair in the
/// wrong order is counted as a contradiction and yields `None`.
fn span(start: Option<u64>, end: Option<u64>, contradictions: &mut u32) -> Option<u64> {
    match (start, end) {
        (Some(start), Some(end)) if end >= start => Some(end - start),
        (Some(_), Some(_)) => {
            *contradictions += 1;
            None
        }
        _ => None,
    }
}

fn earliest(slot: &mut Option<u64>, at_us: u64) {
    *slot = Some(slot.map_or(at_us, |current| current.min(at_us)));
}

fn flag(data: &Value, key: &str) -> Option<bool> {
    data.get(key).and_then(Value::as_bool)
}

/// `waited_us` of an `admission.wait` event, under the names the projection
/// accepts.
fn waited_us(data: &Value) -> Option<u64> {
    number(data, "waited_us")
        .or_else(|| number(data, "wait_us"))
        .or_else(|| number(data, "waited_ms").map(|ms| ms.saturating_mul(1000)))
}
