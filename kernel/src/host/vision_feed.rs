//! Adapter-view producer for `track`: periodic captures become decoded frames in
//! the ToolState view pool, and configured tracks are bound
//! from candidate identities (`bind_track`) using an icon patch from the first
//! captured frame. This is host code on the production path, not a test hook.
use super::Host;
use crate::{
    adapter::{self, Caret, CaptureRequest, Rect, Scale},
    frames::Frame,
    host::{program::tools, tracking::TrackAlgorithmId},
    roi::Roi,
    tracking::{Identity, IdentitySource, Policy as TrackPolicy, Tracker},
    vision::Icon,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

/// Observable accounting of the adapter-view producer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VisionFeedStats {
    pub requests: u64,
    pub answers: u64,
    pub published: u64,
    pub rejected: u64,
    pub track_bound: u64,
    pub track_lost: u64,
    pub abandoned: u64,
    pub last_request_us: Option<u64>,
    pub last_fetch_us: Option<u64>,
    pub last_frame_us: Option<u64>,
    pub last_frame_age_us: Option<u64>,
    pub last_lock_wait_us: Option<u64>,
    pub tracks_visible: usize,
    pub last_reject_code: Option<&'static str>,
    pub last_reject: Option<String>,
}

#[derive(Debug)]
struct PendingCapture {
    ticket: adapter::Ticket,
    issuer: super::ToolFeedIssuer,
    issued_us: u64,
    generation: u64,
    epoch: u64,
    revision: u64,
    dpr: f64,
    /// Viewport CSS rectangle captured; frame (0,0,w,h) maps 1:1 to it at scale css.
    view_roi: Rect,
}

struct ActiveTrack {
    name: String,
    chosen: TrackAlgorithmId,
    identity: Identity,
    tracker: Tracker,
}

impl std::fmt::Debug for ActiveTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveTrack").field("name", &self.name).field("algorithm", &self.chosen.label()).field("identity", &self.identity).finish()
    }
}

/// Host-private template for lazily creating a NEW binding of an already
/// observed configured track under another host-published algorithm. It holds
/// only host-granted production data (icon patch, granted view bounds, latest
/// frame, selected candidate center, identity source, immutable host policy);
/// a Predictor receives only the History/Track view through Tracker.
#[derive(Clone)]
struct TrackTemplate {
    name: String,
    label: String,
    icon: Arc<Icon>,
    bounds: Roi,
    frame: Frame,
    center: (i32, i32),
    policy: TrackPolicy,
    source: Option<IdentitySource>,
    handle: crate::Handle,
    identity: Identity,
}

impl std::fmt::Debug for TrackTemplate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackTemplate").field("name", &self.name).field("center", &self.center).finish()
    }
}

#[derive(Debug, Default)]
pub(crate) struct VisionFeed {
    pending: Option<PendingCapture>,
    next_due_us: u64,
    active: Vec<ActiveTrack>,
    /// Latest host-private template per configured binding that has been
    /// bound at least once. Explicit algorithm selection for a new binding
    /// instantiates its own tracker from this template; old bindings stay.
    templates: BTreeMap<String, TrackTemplate>,
    scene_key: Option<(u64, u64, u64, Option<String>, u32, u32, u64)>,
    last_frame_captured_us: u64,
    /// Recently abandoned capture tickets (bounded), so a late success or
    /// failure for one is observable as late_observation instead of leaking
    /// into the pre-roll capture path or disappearing silently.
    forgotten_tickets: Vec<adapter::Ticket>,
    stats: VisionFeedStats,
}

impl VisionFeed {
    pub(crate) fn pending_ticket(&self) -> Option<adapter::Ticket> {
        self.pending.as_ref().map(|p| p.ticket)
    }
    pub(crate) fn stats(&self) -> &VisionFeedStats {
        &self.stats
    }
    /// The next instant the vision feed needs the host thread: the bounded
    /// wait deadline of an outstanding capture, or the next capture due time.
    /// Overdue work is offered at now+1 so it cannot spin at the same instant.
    pub(crate) fn next_wake_us(&self, timeout_us: u64, now: u64) -> Option<u64> {
        let at = match &self.pending {
            Some(pending) => pending.issued_us.saturating_add(timeout_us),
            None => self.next_due_us,
        };
        Some(at.max(now.saturating_add(1)))
    }
}

impl Host {
    /// Accounting of the adapter-view producer.
    pub fn vision_stats(&self) -> &VisionFeedStats {
        self.vision.stats()
    }

    /// Drop one outstanding capture without its reply: forget its bridge ticket
    /// so it no longer keeps the device pump active, and count it as abandoned.
    fn abandon_vision_pending(&mut self) -> Option<PendingCapture> {
        let pending = self.vision.pending.take()?;
        self.bridge.forget_capture_request(pending.ticket);
        const RECENT_ABANDONED: usize = 64;
        if self.vision.forgotten_tickets.len() >= RECENT_ABANDONED {
            self.vision.forgotten_tickets.remove(0);
        }
        self.vision.forgotten_tickets.push(pending.ticket);
        self.vision.stats.abandoned += 1;
        Some(pending)
    }

    fn unbind_configured_tracks(&mut self) {
        for track in &self.config.tools.vision.tracks {
            // Clears the primary binding and every on-demand algorithm variant
            // for this configured name.
            self.tools.unbind_track(&track.name);
        }
        self.vision.active.clear();
    }

    /// Drop every view-derived track because its scene, authority or device is
    /// gone. Already-held TrackRefs become invisible when their last frame ages
    /// out; new track calls fail closed until a new binding is produced.
    pub(crate) fn reset_vision(&mut self, now: u64, reason: &str) {
        self.abandon_vision_pending();
        self.unbind_configured_tracks();
        // Old frames/templates belong to the previous scene or view geometry;
        // a new binding must be built from a fresh frame, never an old one.
        self.vision.templates.clear();
        if self.config.tools.vision.enabled {
            self.bus.emit(
                now,
                crate::obs::EventKind::Other("vision.reset".to_owned()),
                None,
                None,
                json!({"reason": reason, "active": self.vision.active.len()}),
            );
        }
    }

    /// Record a vision rejection without touching the current pending capture
    /// or the next due time (used for late replies belonging to an already
    /// abandoned request, while a newer capture may be in flight).
    fn record_vision_reject(
        &mut self, now: u64, code: &'static str, detail: String, request: Option<&PendingCapture>,
    ) {
        self.vision.stats.rejected += 1;
        self.vision.stats.last_reject_code = Some(code);
        self.vision.stats.last_reject = Some(detail.clone());
        let mut data = json!({"code": code, "reason": detail});
        if let Some(request) = request {
            data["ticket"] = json!(request.ticket.get());
            data["issuer_version"] = json!(request.issuer.version);
        }
        self.bus.emit(
            now,
            crate::obs::EventKind::Other("vision.rejected".to_owned()),
            request.map(|p| p.issuer.handle),
            None,
            data,
        );
    }

    fn reject_vision(&mut self, now: u64, code: &'static str, detail: String, interval_us: u64) {
        self.vision.pending = None;
        self.record_vision_reject(now, code, detail, None);
        self.vision.next_due_us = now.saturating_add(interval_us);
    }

    /// A late capture reply for an abandoned ticket is observed as
    /// late_observation: no frame is published, answers is not incremented,
    /// the current pending capture and schedule stay untouched, and a failed
    /// late reply is never misrouted to the pre-roll path. Returns false when
    /// the ticket was not an abandoned vision capture.
    pub(crate) fn note_late_vision_ticket(&mut self, now: u64, ticket: adapter::Ticket, failure: Option<&adapter::Failure>) -> bool {
        let Some(position) = self.vision.forgotten_tickets.iter().position(|known| *known == ticket) else {
            return false;
        };
        self.vision.forgotten_tickets.remove(position);
        let detail = match failure {
            Some(failure) => format!("vision capture failed after it was abandoned: {} ({})", failure.message, failure.code),
            None => "vision capture succeeded after it was abandoned; discarded without publishing".to_owned(),
        };
        self.record_vision_reject(now, "late_observation", detail, None);
        true
    }

    /// Producer turn for the adapter view. Runs on the host thread every drive
    /// pass; it only issues non-blocking captures, decodes a completed reply
    /// into the view pool and feeds the trackers. Never waits for the device.
    pub(crate) fn pump_vision(&mut self, now: u64) {
        let cfg = self.config.tools.vision.clone();
        if !(cfg.enabled && self.config.tools.enabled) {
            return;
        }
        let interval_us = cfg.refresh_ms.saturating_mul(1_000);
        let timeout_us = cfg.timeout_ms.saturating_mul(1_000);
        let connected = !self.is_estopped() && !self.bridge.is_closed();
        let Some(issuer) = self.tool_feed_issuer(tools::TRACK_SIGNAL, now).filter(|_| connected) else {
            if !self.vision.active.is_empty() || self.vision.pending.is_some() {
                self.reset_vision(now, if connected { "track issuer lost view or hid" } else { "device disconnected" });
            }
            return;
        };
        let Some(viewport) = self.scene.viewport else {
            return;
        };
        if !self.scene.observed {
            return;
        }
        let key = (
            self.scene.generation,
            self.scene.epoch,
            self.scene.revision,
            self.scene.url.clone(),
            viewport.w,
            viewport.h,
            viewport.dpr.to_bits(),
        );
        if self.vision.scene_key.as_ref() != Some(&key) {
            if self.vision.scene_key.is_some() {
                self.reset_vision(now, "scene or revision changed");
            }
            self.vision.scene_key = Some(key);
            self.vision.next_due_us = now;
        }
        if let Some(pending) = &self.vision.pending {
            if now.saturating_sub(pending.issued_us) >= timeout_us {
                let ticket = pending.ticket;
                self.abandon_vision_pending();
                self.reject_vision(now, "timeout", format!("vision capture {:?} exceeded the bounded wait", ticket), interval_us);
                self.vision.next_due_us = now;
            }
        }
        if self.vision.pending.is_some() || now < self.vision.next_due_us {
            return;
        }
        let view_roi = match cfg.roi {
            None => Rect { x: 0, y: 0, width: viewport.w, height: viewport.h },
            Some(roi) => {
                let rect = roi.to_adapter();
                let inside = rect.x >= 0 && rect.y >= 0 && rect.width > 0 && rect.height > 0
                    && i64::from(rect.x) + i64::from(rect.width) <= i64::from(viewport.w)
                    && i64::from(rect.y) + i64::from(rect.height) <= i64::from(viewport.h);
                if !inside {
                    self.reject_vision(now, "roi_outside_viewport", "tools.vision.roi lies outside the current viewport".to_owned(), interval_us);
                    return;
                }
                rect
            }
        };
        let request = CaptureRequest {
            roi: Some(view_roi),
            scale: Scale::Css,
            format: "jpeg".to_owned(),
            quality: 85,
            // Never Hide: Chrome's caret-hiding screenshot path mutates the page
            // and would make this very capture produce a mutation signal,
            // invalidating candidates and unbinding tracks in a self-churn.
            // The initial caret state is read-only; mutation events stay live.
            caret: Caret::Initial,
        };
        let ticket = self.bridge.request_capture(request, now);
        self.vision.pending = Some(PendingCapture {
            ticket,
            issuer,
            issued_us: now,
            generation: self.scene.generation,
            epoch: self.scene.epoch,
            revision: self.scene.revision,
            dpr: viewport.dpr,
            view_roi,
        });
        self.vision.next_due_us = now.saturating_add(interval_us);
        self.vision.stats.requests += 1;
        self.vision.stats.last_request_us = Some(now);
        self.bus.emit(
            now,
            crate::obs::EventKind::Other("vision.requested".to_owned()),
            None,
            None,
            json!({"ticket": ticket.get(), "roi": {"x": view_roi.x, "y": view_roi.y, "width": view_roi.width, "height": view_roi.height}, "epoch": self.scene.epoch, "revision": self.scene.revision}),
        );
    }

    /// Fold one completed vision capture: decode JPEG into BGRA, publish it
    /// into the ToolState view pool, then bind/observe
    /// the configured trackers on that exact frame.
    pub(crate) fn ingest_vision_capture(&mut self, ticket: adapter::Ticket, reply: &adapter::CaptureReply, now: u64) {
        let cfg = self.config.tools.vision.clone();
        let interval_us = cfg.refresh_ms.saturating_mul(1_000);
        let max_age_us = cfg.max_age_ms.saturating_mul(1_000);
        self.vision.stats.answers += 1;
        let Some(pending) = self.vision.pending.take_if(|p| p.ticket == ticket) else {
            if !self.note_late_vision_ticket(now, ticket, None) {
                // Unknown ticket: record it as late without clearing or
                // rescheduling a different (newer) pending capture.
                self.record_vision_reject(now, "late_observation", "capture reply does not answer the outstanding vision request".to_owned(), None);
            }
            return;
        };
        self.vision.stats.last_fetch_us = Some(now.saturating_sub(pending.issued_us));
        if !self.accepts_tool_observation(tools::TRACK_SIGNAL, pending.issuer, now) {
            self.vision.next_due_us = now.saturating_add(interval_us);
            self.record_vision_reject(now, "issuer_changed",
                "the original vision issuer is no longer active at this version".to_owned(), Some(&pending));
            return;
        }
        let timeout_us = cfg.timeout_ms.saturating_mul(1_000);
        if now.saturating_sub(pending.issued_us) >= timeout_us {
            self.reject_vision(now, "timeout", "vision capture reply arrived after the bounded wait".to_owned(), interval_us);
            return;
        }
        if pending.generation != self.scene.generation || pending.epoch != self.scene.epoch || pending.revision != self.scene.revision || pending.dpr.to_bits() != self.scene.dpr().to_bits() {
            self.reject_vision(now, "scene_changed", "the scene moved while the vision capture was outstanding".to_owned(), interval_us);
            return;
        }
        let expected = pending.view_roi;
        if reply.frame.w != expected.width || reply.frame.h != expected.height || reply.frame.format != "jpeg" {
            self.reject_vision(now, "bad_frame", format!("capture {}x{} {} is not the requested {}x{} jpeg view", reply.frame.w, reply.frame.h, reply.frame.format, expected.width, expected.height), interval_us);
            return;
        }
        // Bound the synchronous host-thread decode budget before zune-jpeg
        // runs: the compressed bytes and decoded pixels are both capped. The
        // decode happens before the view-pool lock is taken (never under it).
        const MAX_VISION_JPEG_BYTES: usize = 4 * 1024 * 1024;
        const MAX_VISION_PIXELS: u64 = 4_000_000;
        let pixels_count = u64::from(reply.frame.w).saturating_mul(u64::from(reply.frame.h));
        if reply.frame.bytes.len() > MAX_VISION_JPEG_BYTES || pixels_count == 0 || pixels_count > MAX_VISION_PIXELS {
            self.reject_vision(now, "frame_too_large", format!("capture {} bytes / {pixels_count} pixels exceeds the bounded vision decode budget", reply.frame.bytes.len()), interval_us);
            return;
        }
        // Queue time is part of the age. A missing or future sampling time
        // cannot refresh a delayed observation to the time of receipt.
        let captured_us = match reply.started_us {
            t if t > 0 && t <= now => t,
            _ => pending.issued_us,
        };
        if captured_us < self.vision.last_frame_captured_us {
            self.reject_vision(now, "stale_frame", "capture time went backwards".to_owned(), interval_us);
            return;
        }
        let age = now.saturating_sub(captured_us);
        if age > max_age_us {
            // Even view(bounds) may evict another pool and its track refs.
            self.vision.next_due_us = now.saturating_add(interval_us);
            self.record_vision_reject(now, "frame_expired",
                format!("view frame is {age} us old"), Some(&pending));
            return;
        }
        let Some(pixels) = decode_jpeg_bgra(&reply.frame.bytes, reply.frame.w, reply.frame.h) else {
            self.reject_vision(now, "decode_failed", "the captured frame is not a decodable JPEG of the view size".to_owned(), interval_us);
            return;
        };
        // The JPEG decode is synchronous on the host thread. `now` is the
        // step-entry instant read before it ran, so it cannot by itself prove
        // the frame is still fresh at publication. Re-read the same injected
        // host clock (never earlier than `now`) before any bounds or
        // view-pool work; stop and issuer loss still take priority over age.
        let publish_now = self.clock.now_us().max(now);
        if !self.accepts_tool_observation(tools::TRACK_SIGNAL, pending.issuer, publish_now) {
            self.vision.next_due_us = now.saturating_add(interval_us);
            self.record_vision_reject(now, "issuer_changed",
                "the original vision issuer is no longer active at this version".to_owned(), Some(&pending));
            return;
        }
        let age = publish_now.saturating_sub(captured_us);
        if age > max_age_us {
            // Even view(bounds) may evict another pool and its track refs.
            self.vision.next_due_us = now.saturating_add(interval_us);
            self.record_vision_reject(now, "frame_expired",
                format!("view frame is {age} us old"), Some(&pending));
            return;
        }
        // The frame carries viewport CSS coordinates directly: its pool bounds
        // are the captured viewport rectangle, so measured track centres are
        // already in the coordinate space an adapter act expects.
        let Some(bounds) = Roi::new(expected.x, expected.y, reply.frame.w, reply.frame.h) else {
            self.reject_vision(now, "bad_frame", "the view has no valid bounds".to_owned(), interval_us);
            return;
        };
        // A bounds change (resize/DPR/ROI) replaces the pool inside ToolState,
        // which also clears its track refs. Drop and unbind every VisionFeed
        // active tracker at the same instant so an old tracker is never
        // observed against a differently shaped pool or left to re-bind.
        let view_bounds_changed = self
            .tools
            .view_pool_bounds()
            .is_some_and(|current| current != bounds);
        if self.tools.view(bounds).is_none() {
            self.reject_vision(now, "view_unavailable", "the ToolState view pool could not be created".to_owned(), interval_us);
            return;
        }
        if view_bounds_changed {
            self.reset_vision(now, "view bounds changed");
        }
        // A single non-blocking lock covers the copy and reference acquisition.
        let publish_started = Instant::now();
        let Some(frame) = self.tools.publish_view_frame(captured_us, &pixels) else {
            self.reject_vision(now, "view_refused", "publish_view refused the decoded frame".to_owned(), interval_us);
            return;
        };
        let publish_wait = publish_started.elapsed();
        self.vision.last_frame_captured_us = captured_us;
        self.vision.next_due_us = now.saturating_add(interval_us);
        self.vision.stats.published += 1;
        self.vision.stats.last_frame_us = Some(captured_us);
        self.vision.stats.last_frame_age_us = Some(age);
        self.vision.stats.last_lock_wait_us = Some(u64::try_from(publish_wait.as_micros()).unwrap_or(u64::MAX));
        self.bus.emit(
            now,
            crate::obs::EventKind::Other("vision.frame".to_owned()),
            None,
            None,
            json!({"ticket": ticket.get(), "captured_us": captured_us, "age_us": age, "width": frame.bounds().dimensions().0, "height": frame.bounds().dimensions().1, "sequence": frame.sequence()}),
        );

        // Templates always point at the newest granted frame so a later
        // explicit algorithm selection starts a fresh tracker on fresh pixels.
        for template in self.vision.templates.values_mut() {
            template.frame = frame.clone();
        }

        // Update existing trackers on this exact frame; publish their state.
        let mut index = 0;
        while index < self.vision.active.len() {
            let name = self.vision.active[index].name.clone();
            let chosen = self.vision.active[index].chosen.clone();
            // A disabled/removed algorithm invalidates its own tracker's live
            // token. Drop only that variant (other algorithms for the same
            // configured name keep tracking); never rebind it under last_position.
            if !self.vision.active[index].tracker.reference().algorithm_is_live() {
                self.vision.active.remove(index);
                self.tools.unbind_track_revoked(&name, &chosen);
                self.vision.stats.track_lost += 1;
                self.bus.emit(now, crate::obs::EventKind::Other("vision.track_lost".to_owned()), None, None, json!({"name": name, "state": "AlgorithmRevoked", "algorithm": {"name": chosen.name, "version": chosen.version}}));
                continue;
            }
            let state = self.vision.active[index].tracker.observe(&frame);
            if matches!(state, crate::tracking::State::Lost | crate::tracking::State::Ambiguous) {
                self.vision.active.remove(index);
                self.tools.unbind_track_exact(&name, Some(&chosen));
                self.vision.stats.track_lost += 1;
                self.bus.emit(now, crate::obs::EventKind::Other("vision.track_lost".to_owned()), None, None, json!({"name": name, "state": format!("{state:?}"), "algorithm": {"name": chosen.name, "version": chosen.version}}));
            } else {
                index += 1;
            }
        }
        self.vision.stats.tracks_visible = self.vision.active.len();

        // Bind configured tracks that are not bound yet on this frame.
        {
            let track_handle = pending.issuer.handle;
            let cell = self.tools.candidate_cell();
            let snapshot = {
                let guard = cell.lock().unwrap_or_else(PoisonError::into_inner);
                guard.clone()
            };
            let Some(snapshot) = snapshot else { return; };
            if snapshot.scene.epoch != self.scene.epoch || snapshot.items.is_empty() {
                return;
            }
            let default_chosen = self.tracking.default_resolved().ok().map(|resolved| resolved.id);
            for binding in &cfg.tracks {
                let Some(chosen) = default_chosen.clone() else {
                    self.bus.emit(now, crate::obs::EventKind::Other("vision.bind_failed".to_owned()), None, None, json!({"name": binding.name, "label": binding.label, "reason": "the default tracking algorithm is not enabled/available"}));
                    continue;
                };
                // Only the default algorithm is bound proactively. Additional
                // algorithms are instantiated lazily from this template by a
                // model's explicit selection; they never disturb this binding.
                let already = self.vision.active.iter().any(|active| {
                    active.name == binding.name && active.chosen == chosen && active.tracker.reference().algorithm_is_live()
                }) || self.tools.track_for_algorithm(&binding.name, &chosen).is_some()
                    || self.tools.legacy_track(&binding.name).is_some();
                if already {
                    continue;
                }
                let Some(item) = snapshot.items.iter().find(|item| item.label == binding.label && item.generation == snapshot.scene.epoch) else {
                    continue;
                };
                // The candidate must lie inside the captured view rectangle.
                if item.x < expected.x || item.y < expected.y
                    || i64::from(item.x) + i64::from(item.w) > i64::from(expected.x) + i64::from(expected.width)
                    || i64::from(item.y) + i64::from(item.h) > i64::from(expected.y) + i64::from(expected.height)
                {
                    continue;
                }
                let half = (binding.icon_px / 2) as i32;
                let cx = item.x + (item.w / 2) as i32;
                let cy = item.y + (item.h / 2) as i32;
                let Some(patch) = Roi::new(cx - half, cy - half, binding.icon_px, binding.icon_px) else { continue; };
                let frame_bounds = frame.bounds();
                let Some((fx, fy)) = frame_bounds.desktop(0, 0) else { continue; };
                if cx - half < fx || cy - half < fy || cx - half + binding.icon_px as i32 > fx + frame_bounds.dimensions().0 as i32 || cy - half + binding.icon_px as i32 > fy + frame_bounds.dimensions().1 as i32 {
                    continue;
                }
                let Some(rows) = frame.rows(patch) else { continue; };
                let patch_pixels: Vec<u8> = rows.flatten().copied().collect();
                let Some(icon) = Icon::bgra(binding.icon_px, binding.icon_px, patch_pixels, 18).map(Arc::new) else { continue; };
                let identity = Identity { namespace: snapshot.scene.namespace, object: item.object_id, generation: item.generation };
                let source_cell = cell.clone();
                let source_identity = identity;
                let source = Arc::new(move |_frame: &Frame, hit: Roi| -> Option<Identity> {
                    let guard = source_cell.try_lock().ok()?;
                    let snapshot = guard.as_ref()?;
                    let item = snapshot.items.iter().find(|item| item.object_id == source_identity.object && item.generation == source_identity.generation && snapshot.scene.namespace == source_identity.namespace)?;
                    let expected_center = (item.x + (item.w / 2) as i32, item.y + (item.h / 2) as i32);
                    let center = hit.desktop(hit.dimensions().0 / 2, hit.dimensions().1 / 2)?;
                    (center == expected_center).then_some(source_identity)
                });
                let policy = TrackPolicy {
                    speed_px_s: binding.speed_px_s,
                    max_gap_us: binding.max_gap_us,
                    max_age_us,
                    max_error_px: binding.max_error_px,
                };
                let Ok((predictor, live)) = self.tracking.instantiate(&chosen) else {
                    self.bus.emit(now, crate::obs::EventKind::Other("vision.bind_failed".to_owned()), None, None, json!({"name": binding.name, "label": binding.label, "reason": "the default tracking algorithm could not be instantiated"}));
                    continue;
                };
                let Some(mut tracker) = Tracker::start_with_prediction_check(track_handle, icon.clone(), bounds, &frame, (cx, cy), policy, predictor, Some(source.clone())) else {
                    self.bus.emit(now, crate::obs::EventKind::Other("vision.bind_failed".to_owned()), None, None, json!({"name": binding.name, "label": binding.label, "reason": "the icon patch is not a unique match in this frame"}));
                    continue;
                };
                let state = tracker.observe(&frame);
                if state != crate::tracking::State::Visible {
                    self.bus.emit(now, crate::obs::EventKind::Other("vision.bind_failed".to_owned()), None, None, json!({"name": binding.name, "label": binding.label, "reason": "the newly bound tracker is not visible on its frame"}));
                    continue;
                }
                // Write chosen + live token into the tracker's OWN reference
                // (not a clone), then publish a clone. active observes the
                // internal token to detect disable/remove on the next frame.
                tracker.assign_algorithm(chosen.clone(), live);
                let reference = tracker.reference();
                self.tools.bind_track(binding.name.clone(), reference);
                self.bus.emit(
                    now,
                    crate::obs::EventKind::Other("vision.track_bound".to_owned()),
                    track_handle.into(),
                    None,
                    json!({"name": binding.name, "label": binding.label, "namespace": identity.namespace, "object": identity.object, "generation": identity.generation, "center": [cx, cy], "frame_us": captured_us, "algorithm": {"name": chosen.name, "version": chosen.version}, "materialized": false}),
                );
                self.vision.stats.track_bound += 1;
                self.vision.templates.insert(binding.name.clone(), TrackTemplate {
                    name: binding.name.clone(),
                    label: binding.label.clone(),
                    icon,
                    bounds,
                    frame: frame.clone(),
                    center: (cx, cy),
                    policy,
                    source: Some(source),
                    handle: track_handle,
                    identity,
                });
                self.vision.active.push(ActiveTrack { name: binding.name.clone(), chosen, identity, tracker });
            }
            self.vision.stats.tracks_visible = self.vision.active.len();
        }
    }

    /// Lazily create a NEW binding for an explicitly selected algorithm of a
    /// configured track name. The template is host-private production data
    /// recorded when the default binding was built (latest granted frame, icon,
    /// identity source, immutable policy). The registry factory supplies only
    /// a Predictor; the new TrackRef stores the chosen (name,version) and the
    /// entry's live token. Existing bindings (default or other algorithms) are
    /// never mutated. Errors are zero-action refusal codes for track_body.
    pub(crate) fn materialize_track_binding(&mut self, name: &str, algorithm: &TrackAlgorithmId, now: u64) -> Result<(crate::tracking::TrackRef, bool), &'static str> {
        let template = self.vision.templates.get(name).cloned().ok_or("no_track_template")?;
        let captured = template.frame.captured_us();
        if now < captured || now.saturating_sub(captured) > template.policy.max_age_us {
            return Err("stale_view_frame");
        }
        let (predictor, live) = self.tracking.instantiate(algorithm).map_err(|error| match error {
            super::tracking::TrackAlgorithmError::Unknown => "unknown_algorithm",
            super::tracking::TrackAlgorithmError::Disabled => "algorithm_disabled",
            super::tracking::TrackAlgorithmError::Unavailable => "algorithm_unavailable",
        })?;
        let Some(mut tracker) = Tracker::start_with_prediction_check(template.handle, template.icon.clone(), template.bounds, &template.frame, template.center, template.policy, predictor, template.source.clone()) else {
            return Err("target_not_visible");
        };
        let state = tracker.observe(&template.frame);
        if state != crate::tracking::State::Visible {
            return Err("target_not_visible");
        }
        // Same rule as proactive bindings: store chosen/live inside the
        // ActiveTrack's tracker so its next-frame live check can revoke only
        // this algorithm variant, never another binding for the name.
        tracker.assign_algorithm(algorithm.clone(), live);
        let reference = tracker.reference();
        let use_primary = *algorithm == self.tracking.default_id
            && self.tools.track(name).is_none_or(|track| !track.algorithm_is_live());
        if use_primary {
            self.tools.bind_track(name.to_owned(), reference.clone());
        } else {
            self.tools.bind_track_algorithm(name, algorithm, reference.clone());
        }
        self.bus.emit(
            now,
            crate::obs::EventKind::Other("vision.track_bound".to_owned()),
            template.handle.into(),
            None,
            json!({"name": name, "label": template.label, "namespace": template.identity.namespace, "object": template.identity.object, "generation": template.identity.generation, "center": [template.center.0, template.center.1], "frame_us": captured, "algorithm": {"name": algorithm.name, "version": algorithm.version}, "materialized": true}),
        );
        self.vision.stats.track_bound += 1;
        self.vision.active.push(ActiveTrack { name: name.to_owned(), chosen: algorithm.clone(), identity: template.identity, tracker });
        self.vision.stats.tracks_visible = self.vision.active.len();
        Ok((reference, true))
    }

    pub(crate) fn fail_vision_capture(&mut self, ticket: adapter::Ticket, failure: &adapter::Failure, now: u64) {
        let interval_us = self.config.tools.vision.refresh_ms.saturating_mul(1_000);
        if self.vision.pending_ticket() == Some(ticket) {
            self.reject_vision(now, "device_error", format!("vision capture failed: {} ({})", failure.message, failure.code), interval_us);
        }
    }
}

#[cfg(feature = "browser-host")]
fn decode_jpeg_bgra(bytes: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    use zune_jpeg::{JpegDecoder, zune_core::bytestream::ZCursor};
    if bytes.len() > 16_777_216 {
        return None;
    }
    let mut decoder = JpegDecoder::new(ZCursor::new(bytes));
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    if (u32::from(info.width), u32::from(info.height)) != (width, height) {
        return None;
    }
    let rgb = decoder.decode().ok()?;
    let pixels = (width as usize).checked_mul(height as usize)?;
    if rgb.len() != pixels.checked_mul(3)? {
        return None;
    }
    let mut out = Vec::with_capacity(pixels.checked_mul(4)?);
    for rgb in rgb.chunks_exact(3) {
        out.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
    }
    Some(out)
}

#[cfg(not(feature = "browser-host"))]
fn decode_jpeg_bgra(_bytes: &[u8], _width: u32, _height: u32) -> Option<Vec<u8>> {
    None
}
