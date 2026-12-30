//! P07/G-18 host glue: bounded local change watchers and anchor capture.
//!
//! A watcher exists only for live, VIEW+CAPTURE-authorized Triggers whose
//! source is `frame_change` and whose own capture feed exists. One watcher is
//! keyed by (feed id, feed ROI, feed scale); multiple Triggers on that same
//! key share local captures. Captures are local raw observations; only a
//! ChangeDecision::Emit (settle / forced max-wait / anchor) produces one
//! `frame.change` observation and one `Event::FrameChange` per subscriber.
//! Nothing here bypasses kernel admission: delivery calls Kernel::deliver and
//! goes through the ordinary round/executor path.
use super::Host;
use crate::{
    Handle, Rights, State,
    admission::Refusal,
    adapter::{CaptureReply, CaptureRequest, Caret, Scale as AdapterScale, Ticket},
    change::{ChangeDecision, ChangeDetector, ChangeFrame, ChangePolicy, ChangeReason},
    contract::config::{FeedSpec as ContractFeed, Scale, SourceKind},
    host::preroll::{self, FrameGeometry},
    media::frame::StoredFrame,
    obs::EventKind,
    roi::Roi,
    triggers::Event,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Arc;

/// Observability counters for local change watchers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeWatchStats {
    pub watchers_created: u64,
    pub watchers_dropped: u64,
    pub subscribers_added: u64,
    pub watchers_capped: u64,
    pub requests: u64,
    pub replies: u64,
    pub frames: u64,
    pub rejected: u64,
    pub stale: u64,
    pub timeouts: u64,
    pub emits: u64,
    pub noise: u64,
    pub pending: u64,
    pub anchors: u64,
    pub scene_resets: u64,
    pub retried_events: u64,
    pub last_reject: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WatchKey { feed: u32, roi: Option<(i32, i32, u32, u32)>, scale: u8 }
impl WatchKey {
    fn of(feed: &ContractFeed) -> Self {
        let scale = match feed.scale { Scale::Device => 0, Scale::Css => 1 };
        Self { feed: feed.id, roi: feed.roi.map(|r| (r.x, r.y, r.w, r.h)), scale }
    }
}

struct Subscriber {
    trigger: Handle,
    version: u64,
    policy: ChangePolicy,
    detector: ChangeDetector,
    anchor_pending: bool,
}

struct PendingWatch {
    ticket: Ticket,
    issued_us: u64,
    epoch: u64,
    generation: u64,
    expected: Roi,
    scale: AdapterScale,
}

struct Watcher {
    key: WatchKey,
    feed: ContractFeed,
    subscribers: Vec<Subscriber>,
    pending: Option<PendingWatch>,
    next_due_us: u64,
    last_frame: Option<Arc<StoredFrame>>,
    frame_report: Option<FrameGeometry>,
}

struct PendingChange {
    trigger: Handle,
    // The subscriber that made the decision may already have been replaced
    // by the time a busy Trigger has room for another round.
    version: u64,
    event: Event,
    sample: ChangeSample,
    wait: Option<ChangeWait>,
}

struct ChangeWait {
    since_us: u64,
    reason: Refusal,
    releases: u64,
    refund: Option<u64>,
    /// Absolute fallback recorded at refusal time for a quota wait whose pool
    /// is not full. Projection refusals have no certified refund and can clear
    /// sooner than one; parking on an absolute base-rate slot keeps the
    /// bounded recheck while later wake queries cannot slide the instant (or
    /// turn it into a per-step retry).
    fallback_at: u64,
    burst: usize,
}

impl PendingChange {
    fn burst(&self, kernel: &crate::Kernel, now: u64) -> usize {
        kernel.active_burst().filter(|&(owner, _, until)| owner == self.trigger && now < until)
            .map_or(0, |(_, cap, _)| cap)
    }

    // None means a lane release is required. Only a genuinely full pool
    // certifies a refund deadline; reservation projections can change sooner,
    // so they park on the absolute fallback recorded when refused instead.
    fn retry_at(&self, kernel: &crate::Kernel, now: u64) -> Option<u64> {
        let Some(wait) = &self.wait else { return Some(now); };
        match wait.reason {
            Refusal::Concurrency | Refusal::Voice if wait.releases == kernel.admission_release_epoch() => None,
            Refusal::Clock => Some(kernel.admission_clock_floor_us()),
            Refusal::Rpm | Refusal::Boost | Refusal::VoiceQuota if self.burst(kernel, now) <= wait.burst => {
                Some(wait.refund.unwrap_or(wait.fallback_at))
            }
            _ => Some(now),
        }
    }
}

#[derive(Debug)]
pub(super) struct ChangeSample {
    frame: std::sync::Weak<StoredFrame>,
    generation: u64,
}

/// One active subscriber that could not be admitted because every watcher slot
/// is occupied and no existing same-key watcher can take it. Kept per active
/// (trigger, config version, watcher key) so watchers_capped counts distinct
/// rejection episodes rather than every sync pass.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CappedWaiter { trigger: Handle, version: u64, key: WatchKey }

/// Host-owned watcher table. The state is small and bounded: one in-flight
/// capture per watcher key, one latest raw frame per watcher, one baseline and
/// pending candidate per subscriber detector, and one deferred event per
/// subscribed Trigger.
pub struct ChangeWatch {
    watchers: Vec<Watcher>,
    forgotten: VecDeque<Ticket>,
    pending_events: VecDeque<PendingChange>,
    deferred_events: VecDeque<PendingChange>,
    capped_waiters: Vec<CappedWaiter>,
    desired_scratch: Vec<(WatchKey, Handle, u64, ChangePolicy)>,
    stats: ChangeWatchStats,
}
impl Default for ChangeWatch {
    fn default() -> Self {
        Self {
            watchers: Vec::new(),
            forgotten: VecDeque::new(),
            pending_events: VecDeque::new(),
            deferred_events: VecDeque::new(),
            capped_waiters: Vec::new(),
            desired_scratch: Vec::new(),
            stats: ChangeWatchStats::default(),
        }
    }
}
const RECENT_FORGOTTEN: usize = 64;

fn policy_of(spec: &crate::contract::config::FrameChangeSpec) -> ChangePolicy {
    ChangePolicy { settle_ms: spec.settle_ms, max_wait_ms: spec.max_wait_ms, cooldown_ms: spec.cooldown_ms, noise_filter: spec.noise_filter }
}
fn adapter_scale_of(scale: Scale) -> AdapterScale {
    match scale { Scale::Device => AdapterScale::Device, Scale::Css => AdapterScale::Css }
}
fn change_frame_of(frame: &StoredFrame, epoch: u64) -> ChangeFrame {
    ChangeFrame::new(frame.width, frame.height, frame.pixels.clone(), frame.captured_us, frame.sequence, epoch)
}

impl Host {
    /// Public observability snapshot of local change watchers.
    pub fn change_watch_stats(&self) -> &ChangeWatchStats { &self.change_watch.stats }

    fn change_enabled(&self) -> bool {
        self.config.capture.change.enabled && self.estopped.is_none() && !self.bridge.is_estopped()
    }
    fn change_forget_ticket(&mut self, ticket: Ticket) {
        if self.change_watch.forgotten.len() >= RECENT_FORGOTTEN { self.change_watch.forgotten.pop_front(); }
        self.change_watch.forgotten.push_back(ticket);
        self.bridge.forget_capture_request(ticket);
    }

    fn live_watch_version(kernel: &crate::Kernel, handle: Handle, now: u64) -> Option<u64> {
        // A running final turn can outlive its right to sample again. InGrace
        // can also hide a pause or a pending replacement. Keep sampling under
        // temporary admission pressure so the latest change can coalesce.
        let slot = kernel.lookup(handle)?;
        if !matches!(slot.state, State::Running | State::PendingGrace | State::InGrace)
            || super::halted(slot) || super::exhausted(slot) || super::single_round(slot)
            || slot.stopped || !slot.rights.contains(Rights::VIEW | Rights::CAPTURE)
            || kernel.expired_at(handle, now)
        {
            return None;
        }
        Some(slot.version.get())
    }

    /// Reconcile watcher subscribers with the live Trigger table. Inactive,
    /// revoked, stopped, paused, expired, exhausted or rewritten instances lose
    /// their detector and buffers at once; an empty watcher abandons its
    /// in-flight capture and is removed.
    fn collect_active_change_subscribers(
        &self,
        now: u64,
        desired: &mut Vec<(WatchKey, Handle, u64, ChangePolicy)>,
    ) {
        desired.clear();
        if !self.change_enabled() { return; }
        let kernel = self.harness.kernel();
        for handle in self.live_handles() {
            let Some(config) = kernel.config(handle) else { continue; };
            if config.source.kind != SourceKind::FrameChange { continue; }
            let Some(spec) = config.source.frame_change.as_ref() else { continue; };
            let Some(version) = Self::live_watch_version(kernel, handle, now) else { continue; };
            let Some(feed) = config.capture.feeds.iter().find(|feed| feed.id == spec.feed) else { continue; };
            desired.push((WatchKey::of(feed), handle, version, policy_of(spec)));
        }
    }

    pub(super) fn sync_change_watch(&mut self, now: u64) {
        if !self.change_enabled()
            && self.change_watch.watchers.is_empty()
            && self.change_watch.capped_waiters.is_empty()
        {
            return;
        }
        let mut desired = std::mem::take(&mut self.change_watch.desired_scratch);
        self.collect_active_change_subscribers(now, &mut desired);
        if desired.is_empty()
            && self.change_watch.watchers.is_empty()
            && self.change_watch.capped_waiters.is_empty()
        {
            desired.clear();
            self.change_watch.desired_scratch = desired;
            return;
        }
        // Drop subscribers whose version/policy vanished or are no longer eligible.
        let mut i = 0;
        let mut dropped_tickets = Vec::new();
        while i < self.change_watch.watchers.len() {
            let key = self.change_watch.watchers[i].key;
            self.change_watch.watchers[i].subscribers.retain(|sub| {
                desired.iter().any(|(d_key, handle, version, policy)| {
                    *d_key == key && *handle == sub.trigger && *version == sub.version && *policy == sub.policy
                })
            });
            if self.change_watch.watchers[i].subscribers.is_empty() {
                let mut watcher = self.change_watch.watchers.remove(i);
                if let Some(pending) = watcher.pending.take() {
                    if self.change_watch.forgotten.len() >= RECENT_FORGOTTEN {
                        self.change_watch.forgotten.pop_front();
                    }
                    self.change_watch.forgotten.push_back(pending.ticket);
                    dropped_tickets.push(pending.ticket);
                }
                self.change_watch.stats.watchers_dropped += 1;
            } else {
                i += 1;
            }
        }
        for ticket in dropped_tickets { self.bridge.forget_capture_request(ticket); }
        let max_watchers = self.config.capture.change.max_watchers.max(1);
        // A capped waiter counts once per active (trigger, version, watcher-key)
        // episode. Repeated sync passes (early/tail, register) must not inflate
        // watchers_capped; leaving the desired set drops the record so a later
        // reactivation is a new episode.
        if !self.change_watch.capped_waiters.is_empty() {
            self.change_watch.capped_waiters.retain(|waiter| {
                desired.iter().any(|(key, handle, version, _)| {
                    waiter.trigger == *handle && waiter.version == *version && waiter.key == *key
                })
            });
        }
        for (key, handle, version, policy) in desired.drain(..) {
            if let Some(watcher) = self.change_watch.watchers.iter_mut().find(|watcher| watcher.key == key) {
                if !watcher.subscribers.iter().any(|sub| sub.trigger == handle) {
                    let mut detector = ChangeDetector::new(policy.clone());
                    if let Some(frame) = watcher.last_frame.as_ref().filter(|frame| frame.scene == self.scene.epoch) {
                        detector.rebase(&change_frame_of(frame, self.scene.epoch));
                    }
                    watcher.subscribers.push(Subscriber { trigger: handle, version, policy, detector, anchor_pending: false });
                    self.change_watch.stats.subscribers_added += 1;
                }
                // Same-key subscriber appended/updated: no new watcher slot used.
                if !self.change_watch.capped_waiters.is_empty() {
                    self.change_watch.capped_waiters.retain(|existing| {
                        !(existing.trigger == handle && existing.version == version && existing.key == key)
                    });
                }
            } else if self.change_watch.watchers.len() < max_watchers {
                let Some(feed) = self
                    .harness
                    .kernel()
                    .config(handle)
                    .and_then(|config| config.capture.feeds.iter().find(|f| f.id == key.feed).cloned())
                else {
                    continue;
                };
                let detector = ChangeDetector::new(policy.clone());
                self.change_watch.watchers.push(Watcher {
                    key, feed, subscribers: vec![Subscriber { trigger: handle, version, policy, detector, anchor_pending: false }],
                    pending: None, next_due_us: now, last_frame: None, frame_report: None,
                });
                self.change_watch.stats.watchers_created += 1;
                if !self.change_watch.capped_waiters.is_empty() {
                    self.change_watch.capped_waiters.retain(|existing| {
                        !(existing.trigger == handle && existing.version == version && existing.key == key)
                    });
                }
            } else if !self
                .change_watch
                .capped_waiters
                .iter()
                .any(|existing| existing.trigger == handle && existing.version == version && existing.key == key)
            {
                self.change_watch.capped_waiters.push(CappedWaiter { trigger: handle, version, key });
                self.change_watch.stats.watchers_capped += 1;
            }
        }
        self.change_watch.desired_scratch = desired;
    }

    fn change_timeout(&mut self, ticket: Ticket, now: u64) {
        self.change_watch.stats.timeouts += 1;
        self.change_watch.stats.last_reject = Some("timeout");
        self.change_forget_ticket(ticket);
        self.bus.emit(now, EventKind::Other("change.capture_stale".to_owned()), None, None, json!({"reason": "timeout"}));
    }

    /// Issue local raw captures for watchers that are due and process bounded
    /// timeouts. Called after configuration drain, from drive(). A timeout is a
    /// stale local capture, never a model request or a synthesized frame.
    pub(super) fn pump_change_watch(&mut self, now: u64) {
        if !self.change_enabled() {
            self.clear_change_watch(now);
            return;
        }
        self.sync_change_watch(now);
        if self.change_watch.watchers.is_empty() || !self.scene.observed { return; }
        let Some(viewport_roi) = self.scene.viewport_roi() else { return; };
        let sample_us = self.config.capture.change.sample_ms.max(1).saturating_mul(1_000);
        let timeout_us = self.config.capture.change.timeout_ms.max(1).saturating_mul(1_000);
        // Timeouts and abandoned tickets first.
        let mut timed_out = Vec::new();
        for watcher in &mut self.change_watch.watchers {
            if let Some(pending) = watcher.pending.as_ref()
                && now >= pending.issued_us.saturating_add(timeout_us)
            {
                let pending = watcher.pending.take().expect("checked above");
                timed_out.push(pending.ticket);
                watcher.next_due_us = now.saturating_add(sample_us);
            }
        }
        for ticket in timed_out { self.change_timeout(ticket, now); }
        // Plan due requests without holding a mutable watcher borrow across bridge access.
        let mut issue: Vec<(usize, Roi, AdapterScale)> = Vec::new();
        for (index, watcher) in self.change_watch.watchers.iter().enumerate() {
            if watcher.pending.is_some() || now < watcher.next_due_us { continue; }
            let Some(expected) = preroll::feed_geometry(&watcher.feed).or(Some(viewport_roi)) else { continue; };
            issue.push((index, expected, adapter_scale_of(watcher.feed.scale)));
        }
        for (index, expected, scale) in issue {
            let Some(roi) = self.scene.css_rect(expected) else { continue; };
            let (ex, ey) = expected.desktop(0, 0).unwrap_or((0, 0));
            let (ew, eh) = expected.dimensions();
            let request = CaptureRequest {
                roi: Some(roi),
                scale,
                // The browser adapter exposes jpeg/png; jpeg is decoded to
                // RGBA8 before the bounded detector sees it. Without the
                // browser-host codec feature (unit/raw adapters) keep raw.
                format: if cfg!(feature = "browser-host") { "jpeg".to_owned() } else { "raw".to_owned() },
                quality: if cfg!(feature = "browser-host") { 100 } else { 90 },
                caret: Caret::Initial,
            };
            let ticket = self.bridge.request_capture(request, now);
            let watcher = &mut self.change_watch.watchers[index];
            watcher.pending = Some(PendingWatch {
                ticket, issued_us: now, epoch: self.scene.epoch, generation: self.scene.generation, expected, scale,
            });
            watcher.next_due_us = now.saturating_add(sample_us);
            self.change_watch.stats.requests += 1;
            self.bus.emit(now, EventKind::Other("change.requested".to_owned()), None, None, json!({
                "ticket": ticket.get(), "epoch": self.scene.epoch, "revision": self.scene.revision,
                "roi": {"x": ex, "y": ey, "width": ew, "height": eh},
            }));
        }
    }

    /// Consume a capture reply for a watcher ticket. Returns false when the
    /// ticket is not ours (so vision/preroll can handle it).
    pub(super) fn ingest_change_capture(&mut self, ticket: Ticket, reply: Result<&CaptureReply, &str>, now: u64) -> bool {
        let Some(index) = self.change_watch.watchers.iter().position(|watcher| watcher.pending.as_ref().is_some_and(|p| p.ticket == ticket)) else {
            if self.change_watch.forgotten.iter().any(|forgotten| *forgotten == ticket) {
                self.change_watch.stats.stale += 1;
                return true;
            }
            return false;
        };
        let pending = self.change_watch.watchers[index].pending.take().expect("position matched pending");
        // The bridge has seen the whole batch. Host::estop clears watchers
        // after the fold, too late to prevent a sample or an anchor fallback.
        if self.bridge.is_estopped() {
            self.change_watch.stats.stale += 1;
            self.change_watch.stats.last_reject = Some("estopped");
            self.bus.emit(now, EventKind::Other("change.frame_rejected".to_owned()), None, None,
                json!({"reason": "estopped", "ticket": ticket.get()}));
            return true;
        }
        let sample_us = self.config.capture.change.sample_ms.max(1).saturating_mul(1_000);
        self.change_watch.watchers[index].next_due_us = now.saturating_add(sample_us);
        // poll_device can run before the next timer and subscription pass.
        // Apply the same deadline to successful captures and failed anchors.
        let timeout_us = self.config.capture.change.timeout_ms.max(1).saturating_mul(1_000);
        if now >= pending.issued_us.saturating_add(timeout_us) {
            self.change_watch.stats.stale += 1;
            self.change_timeout(ticket, now);
            return true;
        }
        if pending.epoch != self.scene.epoch || pending.generation != self.scene.generation {
            self.change_watch.stats.stale += 1;
            self.change_watch.stats.last_reject = Some("stale_epoch");
            if self.change_watch.forgotten.len() >= RECENT_FORGOTTEN { self.change_watch.forgotten.pop_front(); }
            self.change_watch.forgotten.push_back(ticket);
            self.bus.emit(now, EventKind::Other("change.frame_rejected".to_owned()), None, None, json!({"reason": "stale_epoch", "ticket": ticket.get()}));
            return true;
        }
        // Revoke access before decoding pixels, touching a detector or using
        // a previous frame for fallback. Other subscribers can still proceed.
        let kernel = self.harness.kernel();
        let subscribers = &mut self.change_watch.watchers[index].subscribers;
        subscribers.retain(|sub| Self::live_watch_version(kernel, sub.trigger, now) == Some(sub.version));
        if subscribers.is_empty() || !self.change_enabled() {
            self.change_watch.stats.stale += 1;
            self.change_watch.stats.last_reject = Some("no_live_subscriber");
            return true;
        }
        let reply = match reply {
            Ok(reply) => reply,
            Err(reason) => return self.ingest_change_failure(index, ticket, reason, now),
        };
        self.change_watch.stats.replies += 1;
        let max_bytes = self.config.capture.change.max_frame_bytes;
        let bytes = (reply.frame.w as usize).checked_mul(reply.frame.h as usize).and_then(|v| v.checked_mul(4));
        if bytes.is_none_or(|bytes| bytes > max_bytes) {
            self.change_watch.stats.rejected += 1;
            self.change_watch.stats.last_reject = Some("frame_too_large");
            self.bus.emit(now, EventKind::Other("change.frame_rejected".to_owned()), None, None, json!({"reason": "frame_too_large", "bytes": bytes}));
            return true;
        }
        // Bound the wire bytes before a compressed payload reaches the JPEG
        // decoder. Raw replies already have exactly w*h*4 bytes; a valid JPEG
        // of these bounded pixels must also fit this reply budget.
        if reply.frame.bytes.len() > max_bytes {
            self.change_watch.stats.rejected += 1;
            self.change_watch.stats.last_reject = Some("frame_too_large");
            self.bus.emit(now, EventKind::Other("change.frame_rejected".to_owned()), None, None, json!({"reason": "frame_too_large", "encoded_bytes": reply.frame.bytes.len()}));
            return true;
        }
        let stored = self.preroll.store_watcher_frame(reply, pending.expected, pending.scale, &self.scene, now);
        let (frame, report) = match stored {
            Ok(value) => value,
            Err(reason) => {
                self.change_watch.stats.rejected += 1;
                self.change_watch.stats.last_reject = Some(reason);
                self.bus.emit(now, EventKind::Other("change.frame_rejected".to_owned()), None, None, json!({"reason": reason, "ticket": ticket.get()}));
                return true;
            }
        };
        self.change_watch.stats.frames += 1;
        self.change_watch.watchers[index].last_frame = Some(frame.clone());
        self.change_watch.watchers[index].frame_report = Some(report);
        let change_frame = change_frame_of(&frame, self.scene.epoch);
        let feed_id = self.change_watch.watchers[index].key.feed;
        for sub in &self.change_watch.watchers[index].subscribers {
            self.preroll.note_live_region(sub.trigger, sub.version, feed_id, report.region);
        }
        let mut emitted = Vec::new();
        for sub in &mut self.change_watch.watchers[index].subscribers {
            let decision = if sub.anchor_pending {
                sub.anchor_pending = false;
                sub.detector.anchor(Some(&change_frame), now)
            } else {
                sub.detector.observe(&change_frame, now, None)
            };
            match decision {
                ChangeDecision::Emit { reason, bboxes, settled, forced } => {
                    if reason == ChangeReason::Anchor { self.change_watch.stats.anchors += 1; }
                    self.change_watch.stats.emits += 1;
                    emitted.push((sub.trigger, sub.version, reason, bboxes, settled, forced));
                }
                ChangeDecision::Noise => self.change_watch.stats.noise += 1,
                ChangeDecision::Pending => self.change_watch.stats.pending += 1,
                ChangeDecision::None => {}
            }
        }
        for (trigger, version, reason, bboxes, settled, forced) in emitted {
            let bboxes_json: Vec<serde_json::Value> = bboxes
                .iter()
                .map(|b| json!({"x": b.x, "y": b.y, "width": b.width, "height": b.height}))
                .collect();
            let event = Event::FrameChange {
                feed: feed_id, frame_seq: frame.sequence, captured_us: frame.captured_us,
                reason, bboxes, settled, forced,
            };
            self.bus.emit(now, EventKind::Other("frame.change".to_owned()), Some(trigger), None, json!({
                "feed": feed_id, "frame_seq": frame.sequence, "captured_us": frame.captured_us,
                "epoch": self.scene.epoch, "config_version": version, "reason": reason.as_str(), "settled": settled, "forced": forced,
                "bboxes": bboxes_json,
                "algorithm": crate::change::ALGORITHM_NAME, "algorithm_version": crate::change::ALGORITHM_VERSION,
            }));
            self.change_watch.pending_events.push_back(PendingChange {
                trigger, version, event, wait: None,
                sample: ChangeSample { frame: Arc::downgrade(&frame), generation: self.scene.generation },
            });
        }
        true
    }

    /// A timely failure on a watcher with at least one live subscriber.
    fn ingest_change_failure(&mut self, index: usize, ticket: Ticket, reason: &str, now: u64) -> bool {
        self.change_watch.stats.rejected += 1;
        self.change_watch.stats.last_reject = Some("capture_failed");
        self.bus.emit(now, EventKind::Other("change.frame_rejected".to_owned()), None, None, json!({"reason": "capture_failed", "detail": reason, "ticket": ticket.get()}));
        let feed_id = self.change_watch.watchers[index].key.feed;
        // An anchor that has a current-epoch baseline still gets its one round:
        // the anchor is allowed to be pixel-silent; no synthetic frame is made.
        let fallback = self.change_watch.watchers[index].last_frame.clone().filter(|frame| frame.scene == self.scene.epoch);
        if let Some(frame) = fallback {
            let mut emitted = Vec::new();
            for sub in &mut self.change_watch.watchers[index].subscribers {
                if sub.anchor_pending {
                    sub.anchor_pending = false;
                    if let ChangeDecision::Emit { reason, bboxes, settled, forced } = sub.detector.anchor(None, now) {
                        self.change_watch.stats.anchors += 1; self.change_watch.stats.emits += 1;
                        emitted.push((sub.trigger, sub.version, reason, bboxes, settled, forced));
                    }
                }
            }
            for (trigger, version, reason, bboxes, settled, forced) in emitted {
                let event = Event::FrameChange { feed: feed_id, frame_seq: frame.sequence, captured_us: frame.captured_us, reason, bboxes, settled, forced };
                self.bus.emit(now, EventKind::Other("frame.change".to_owned()), Some(trigger), None, json!({
                    "feed": feed_id, "frame_seq": frame.sequence, "captured_us": frame.captured_us,
                    "config_version": version, "reason": reason.as_str(), "settled": settled,
                    "forced": forced, "anchor_fallback": true,
                }));
                self.change_watch.pending_events.push_back(PendingChange {
                    trigger, version, event, wait: None,
                    sample: ChangeSample { frame: Arc::downgrade(&frame), generation: self.scene.generation },
                });
            }
        }
        true
    }

    /// Force anchor-driven candidates on all live watcher subscribers.
    /// Trusted user input and opted-in voice Query starts call this.
    /// If no current-epoch frame exists the next capture supplies it or fails closed.
    pub fn note_change_anchor(&mut self, now: u64) {
        if !self.change_enabled() { return; }
        self.sync_change_watch(now);
        self.change_watch.stats.anchors += 1;
        for watcher in &mut self.change_watch.watchers {
            for sub in &mut watcher.subscribers { sub.anchor_pending = true; }
            watcher.next_due_us = now;
        }
    }

    /// On scene identity change: cancel pending local captures, discard all
    /// private baseline/candidate buffers and force a fresh-epoch anchor.
    pub(super) fn reset_change_watch_scene(&mut self, now: u64, arm_anchor: bool) {
        let mut tickets = Vec::new();
        for watcher in &mut self.change_watch.watchers {
            if let Some(pending) = watcher.pending.take() {
                if self.change_watch.forgotten.len() >= RECENT_FORGOTTEN { self.change_watch.forgotten.pop_front(); }
                self.change_watch.forgotten.push_back(pending.ticket);
                tickets.push(pending.ticket);
            }
            watcher.last_frame = None; watcher.frame_report = None; watcher.next_due_us = now;
            // First observation alone establishes a baseline. Keep any explicit
            // request that arrived before it. Later epoch changes arm a fresh anchor.
            for sub in &mut watcher.subscribers { sub.detector.reset(); sub.anchor_pending |= arm_anchor; }
            self.change_watch.stats.scene_resets += 1;
        }
        self.change_watch.pending_events.clear();
        self.change_watch.deferred_events.clear();
        for ticket in tickets { self.bridge.forget_capture_request(ticket); }
    }

    /// Drop every watcher, pending local capture, private frame and queued
    /// event. Used by estop and when capture.change.enabled turns off.
    pub(super) fn clear_change_watch(&mut self, _now: u64) {
        if self.change_watch.watchers.is_empty()
            && self.change_watch.pending_events.is_empty()
            && self.change_watch.deferred_events.is_empty()
            && self.change_watch.capped_waiters.is_empty()
        {
            return;
        }
        let mut tickets = Vec::new();
        for watcher in &mut self.change_watch.watchers {
            if let Some(pending) = watcher.pending.take() {
                if self.change_watch.forgotten.len() >= RECENT_FORGOTTEN { self.change_watch.forgotten.pop_front(); }
                self.change_watch.forgotten.push_back(pending.ticket);
                tickets.push(pending.ticket);
            }
            watcher.last_frame = None; watcher.frame_report = None;
        }
        self.change_watch.stats.watchers_dropped += self.change_watch.watchers.len() as u64;
        self.change_watch.watchers.clear();
        self.change_watch.pending_events.clear();
        self.change_watch.deferred_events.clear();
        self.change_watch.capped_waiters.clear();
        for ticket in tickets { self.bridge.forget_capture_request(ticket); }
    }

    /// Deliver queued FrameChange events to the kernel before the normal
    /// scheduler pass. Events go through Kernel::deliver/admission exactly like
    /// external events; turns are dispatched by dispatch_turn. An event refused
    /// only because the Trigger is at its in-flight ceiling/voice/admission is
    /// kept as one coalesced deferred item per Trigger (newer replaces older),
    /// never an unbounded queue. Ineligible/revoked/paused triggers are dropped.
    pub(super) fn flush_change_events(&mut self, now: u64) {
        if self.change_watch.pending_events.is_empty() && self.change_watch.deferred_events.is_empty() {
            return;
        }
        let mut fresh = std::mem::take(&mut self.change_watch.pending_events);
        // Rank only new arrivals. A continuously changing high-priority
        // subscriber must not reclaim each release ahead of a parked peer.
        if fresh.len() > 1 {
            fresh.make_contiguous().sort_by_key(|change| {
                std::cmp::Reverse(self.kernel().config(change.trigger).map_or(0, |c| c.schedule.priority))
            });
        }
        for mut change in fresh {
            if let Some(existing) = self.change_watch.deferred_events.iter_mut()
                .find(|item| item.trigger == change.trigger && item.version == change.version)
            {
                // Replace the sample in place without resetting its queue age.
                change.wait = existing.wait.take();
                *existing = change;
            } else {
                self.change_watch.deferred_events.push_back(change);
            }
        }
        let queued = std::mem::take(&mut self.change_watch.deferred_events);
        let model = self.model_configured();
        let mut deferred = VecDeque::new();
        for mut change in queued {
            let can_fire = {
                let kernel = self.harness.kernel();
                let Some(version) = kernel.config_version(change.trigger) else { continue; };
                let Event::FrameChange { feed, frame_seq, .. } = &change.event else { continue; };
                // A feed id is local to a configuration. Even on the same
                // handle it can now refer to a different ROI or detector.
                if version != change.version {
                    self.bus.emit(now, EventKind::Other("change.event_discarded".to_owned()),
                        Some(change.trigger), None, json!({
                            "reason": "config_changed", "feed": feed, "frame_seq": frame_seq,
                            "config_version": change.version, "current_version": version,
                        }));
                    continue;
                }
                let Some(config) = kernel.config(change.trigger) else { continue; };
                let feed_ok = config.source.frame_change.as_ref().is_some_and(|spec| spec.feed == *feed);
                config.source.kind == SourceKind::FrameChange
                    && feed_ok
                    && Self::live_watch_version(kernel, change.trigger, now) == Some(change.version)
            };
            if !can_fire { continue; }
            if change.retry_at(self.kernel(), now).is_none_or(|at| at > now) {
                deferred.push_back(change);
                continue;
            }
            let refused_before = self.kernel().admission_charges().1;
            let turn = self.harness.kernel_mut().deliver_frame_change_to(
                change.trigger, change.event.clone(), now, || model);
            let mut refusals = self.harness.kernel_mut().take_admission_notices();
            // Only the current directed attempt is parked here. Preserve
            // unrelated records for the host's ordinary admission reporter.
            if turn.is_none() && self.kernel().admission_charges().1 != refused_before
                && refusals.last().is_some_and(|r| r.record.handle == change.trigger && r.record.at_us == now)
            {
                let refusal = refusals.pop().expect("matched above").record;
                let fallback_at = self.admission_retry_fallback_at(now);
                let kernel = self.kernel();
                let since_us = change.wait.as_ref().map_or(now, |wait| wait.since_us);
                change.wait = Some(ChangeWait {
                    since_us,
                    reason: refusal.reason,
                    releases: kernel.admission_release_epoch(),
                    refund: kernel.admission.as_ref().and_then(|a| a.model_pool_refund(change.trigger, now)),
                    fallback_at,
                    burst: change.burst(kernel, now),
                });
                self.bus.emit(now, EventKind::AdmissionWait, Some(change.trigger), None, json!({
                    "reason": refusal.reason.reason(), "wait": true, "waited_us": now.saturating_sub(since_us),
                }));
            }
            if !refusals.is_empty() { self.report_admission(now, refusals); }
            if let Some(turn) = turn {
                // Directed delivery returned exactly the emitter's turn; never
                // dispatch another Trigger's turn from a shared feed id.
                debug_assert_eq!(turn.source(), change.trigger);
                let id = self.dispatch_turn(turn, None, now);
                // Program dispatch enqueues the invocation. Bind the exact
                // sample before the runner can service its first request.
                if let Some(round) = self.rounds.get_mut(id)
                    && round.kind == super::RoundKind::Program
                {
                    round.change_sample = Some(change.sample);
                }
            } else {
                // Capped/admission-refused: keep one bounded latest candidate
                // for this trigger only. Revoked/paused/expired/spent drops.
                self.change_watch.stats.retried_events += 1;
                deferred.push_back(change);
            }
        }
        self.change_watch.deferred_events = deferred;
    }

    pub(super) fn change_sample_moved(&self, id: super::RoundId) -> bool {
        let Some(round) = self.rounds.get(id) else { return false; };
        round.evidence_generation.is_some_and(|generation| generation != self.scene.generation)
            || round
                .change_sample
                .as_ref()
                .is_some_and(|sample| sample.generation != self.scene.generation)
    }

    /// A worker supplies neither a frame id nor a feed id. Only directed
    /// watcher delivery can bind this reference to a program round.
    pub(super) fn program_change_frame(
        &mut self,
        id: super::RoundId,
        turn: &mut crate::Turn,
        now: u64,
    ) -> Option<Arc<StoredFrame>> {
        let round = self.rounds.get(id)?;
        let sample = round.change_sample.as_ref()?;
        let sample_generation = sample.generation;
        let kernel = self.kernel();
        if sample.generation != self.scene.generation
            || round.source != turn.source()
            || !kernel.can_execute(turn)
            || !kernel.permits(round.source, Rights::RUN | Rights::VIEW | Rights::CAPTURE)
            || kernel.config_version(round.source) != Some(round.version.get())
            || kernel.is_stopped(round.source)
            || kernel.expired_at(round.source, now)
        {
            return None;
        }
        let config = turn.config()?;
        let feed_id = config.source.frame_change.as_ref()?.feed;
        let feed = config.capture.feeds.iter().find(|feed| feed.id == feed_id)?;
        let expected = match feed.roi {
            Some(_) => preroll::feed_geometry(feed)?,
            None => self.scene.viewport_roi()?,
        };
        let frame = sample.frame.upgrade()?;
        let latest = feed.window.latest?;
        let max_age_ms = latest.max_age_ms.min(config.validity.max_age_ms.unwrap_or(u64::MAX));
        let max_bytes = feed.max_bytes.min(config.capture.budget.max_bytes.unwrap_or(u64::MAX));
        // Reject snapped/expanded regions and resampled images. The raw
        // buffer must represent precisely the authorized physical pixels.
        if feed.scale != Scale::Device
            || !feed.formats.iter().any(|format| format == "raw")
            || frame.scene != self.scene.epoch
            || frame.geometry != expected
            || (frame.width, frame.height) != expected.dimensions()
            || frame.encoded
            || frame.pixels.len() as u64 > max_bytes
            // Half-open freshness interval, matching program latest reads and
            // the kernel action/evidence gate: age == limit is already stale.
            || now.checked_sub(frame.captured_us)? >= max_age_ms.saturating_mul(1_000)
        {
            return None;
        }
        // Only a successful read makes these pixels evidence. Later program
        // effects inherit the turn's hard gate at enqueue. The host uses the
        // same bounds to wake on expiry and limit the adapter's remaining TTL.
        let at = frame.captured_us;
        let until = at.saturating_add(max_age_ms.saturating_mul(1_000));
        let oldest = turn.evidence_us().map_or(at, |old| old.min(at));
        let deadline = turn.evidence_deadline_us().map_or(until, |old| old.min(until));
        let generation = turn
            .evidence_generation()
            .map_or(sample_generation, |old| old.min(sample_generation));
        let round = self.rounds.get_mut(id)?;
        turn.set_evidence(Some(oldest), Some(deadline));
        turn.set_evidence_generation(Some(generation));
        round.evidence_us = Some(oldest);
        round.evidence_deadline_us = Some(deadline);
        round.evidence_generation = Some(generation);
        Some(frame)
    }

    /// True when an eligible live frame_change subscriber is not represented
    /// by a watcher yet (Host::register or a dynamic tg new/copy/reincarnate
    /// can land after the drive-pass sync). next_wake_us uses this to offer a
    /// bounded immediate wake so Host::run cannot sleep until an unrelated
    /// event just because a new local watcher has not been reconciled yet.
    /// Cap-aware would_admit: a bounded immediate reconciliation wake is only
    /// offered when an active subscriber is uncovered AND either (a) an
    /// existing same-key watcher will survive pruning and can append/update it
    /// without a new slot, or (b) after pruning there is room for a new watcher
    /// slot. A permanently capped subscriber (distinct new key while all
    /// max_watchers slots are occupied by active keys) never forces now+1ms;
    /// existing watcher sample/timeout timers remain the only wakes. This uses
    /// the same active-subscriber and key/version/policy criteria as sync.
    fn change_reconcile_wake_needed(&self, now: u64) -> bool {
        let mut desired = Vec::new();
        self.collect_active_change_subscribers(now, &mut desired);
        if desired.is_empty() { return false; }
        let max_watchers = self.config.capture.change.max_watchers.max(1);
        // Watchers that survive the next sync's stale-subscriber pruning.
        let mut surviving_keys: Vec<WatchKey> = Vec::new();
        for watcher in &self.change_watch.watchers {
            let survives = watcher.subscribers.iter().any(|sub| desired.iter().any(|(key, handle, version, policy)| {
                *key == watcher.key && *handle == sub.trigger && *version == sub.version && *policy == sub.policy
            }));
            if survives { surviving_keys.push(watcher.key); }
        }
        let surviving_count = surviving_keys.len();
        for (key, handle, version, policy) in &desired {
            let covered = self.change_watch.watchers.iter().any(|watcher| {
                watcher.key == *key && watcher.subscribers.iter().any(|sub| {
                    sub.trigger == *handle && sub.version == *version && sub.policy == *policy
                })
            });
            if covered { continue; }
            // Append/update into an existing surviving same-key watcher: no slot.
            if surviving_keys.iter().any(|existing| existing == key) { return true; }
            // A new watcher can be created after pruning within the configured cap.
            if surviving_count < max_watchers { return true; }
            // Otherwise this subscriber is capped: do not override existing timers.
        }
        false
    }

    pub(super) fn change_watch_next_wake(&self, now: u64) -> Option<u64> {
        if !self.change_enabled() { return None; }
        let timeout_us = self.config.capture.change.timeout_ms.max(1).saturating_mul(1_000);
        let sample_us = self.config.capture.change.sample_ms.max(1).saturating_mul(1_000);
        let mut at: Option<u64> = None;
        if self.change_reconcile_wake_needed(now) {
            // Reconcile/receive the new watcher on the next bounded pass.
            at = Some(now.saturating_add(1_000));
        }
        for watcher in &self.change_watch.watchers {
            let due = match &watcher.pending {
                Some(pending) => pending.issued_us.saturating_add(timeout_us),
                None => watcher.next_due_us.max(now.saturating_add(sample_us.min(1_000))),
            };
            at = Some(at.map_or(due, |current| current.min(due)));
        }
        let soon = now.saturating_add(1_000);
        if !self.change_watch.pending_events.is_empty() {
            at = Some(at.map_or(soon, |current| current.min(soon)));
        }
        for change in &self.change_watch.deferred_events {
            let Some(due) = change.retry_at(self.kernel(), now) else { continue; };
            let retry = if due <= now { soon } else { due };
            at = Some(at.map_or(retry, |current| current.min(retry)));
        }
        at.map(|due| due.max(now.saturating_add(1)))
    }
}
