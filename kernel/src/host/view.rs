//! Model active-view control (G-17 / G-20).
//!
//! A model holding `view` asks, through the `view` core tool, for one other
//! observation recipe to be served by its own Trigger's next actual model
//! round: a preset (wide, roi, flow, burst_rgb, burst_grid), an optional
//! physical-pixel ROI, and a bounded window (latest, at, range or preroll).
//! Nothing here changes the Trigger configuration. Frames are prepared by the
//! existing pre-roll / timeline / encoder pipeline under the reserved
//! `VIEW_FEED_ID`; the next round's per-round recipe swaps its configured
//! capture feeds for that one feed, and assembly fails closed when the view
//! cannot be delivered. A view observation is an ephemeral tail suffix: the
//! commit keeps the round's text/tool history but strips the view images (and
//! their notes) and records a short omission note instead.
//!
//! State is keyed by the exact kernel `Handle` (slot and generation) and the
//! configuration version it was armed under. A view expires on its TTL, on a
//! spent turn budget, on config/version change, on revoked VIEW, on a scene
//! generation change, or on host estop; each decay is audited as `view.decayed`.
use super::{Host, assembly, intents::Queued, llm::ModelRound, round::RoundId};
use crate::{
    Handle, Rights,
    contract::config::{
        FeedSpec, FeedWindow, LatestWindow, Roi as ConfigRoi, VIEW_MODES, View,
    },
    obs::EventKind,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// Hard cap on accepted/refused `view` calls in one model round.
pub const MAX_VIEW_CALLS_PER_ROUND: u32 = 4;
/// Largest single ROI side; also the encoder input dimension limit.
pub const MAX_VIEW_ROI_SIDE: u32 = 8192;
/// The existing media draft's maximum encoded frames per block.
pub const MAX_VIEW_FRAMES: usize = 64;

/// One built-in view / frame-structure preset. A preset fixes the encoding;
/// the model chooses the viewing geometry and timing through the tool args.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Wide,
    Roi,
    Flow,
    BurstRgb,
    BurstGrid,
}

impl ViewMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "wide" => Some(Self::Wide),
            "roi" => Some(Self::Roi),
            "flow" => Some(Self::Flow),
            "burst_rgb" => Some(Self::BurstRgb),
            "burst_grid" => Some(Self::BurstGrid),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Wide => "wide",
            Self::Roi => "roi",
            Self::Flow => "flow",
            Self::BurstRgb => "burst_rgb",
            Self::BurstGrid => "burst_grid",
        }
    }
    pub fn format(self) -> &'static str {
        match self {
            Self::Wide | Self::Roi => "raw",
            Self::Flow => "flow",
            Self::BurstRgb => "rgb",
            Self::BurstGrid => "grid",
        }
    }
    pub fn min_frames(self) -> usize {
        match self {
            Self::Wide | Self::Roi => 1,
            Self::Flow => 2,
            Self::BurstRgb => 3,
            Self::BurstGrid => 4,
        }
    }
    pub fn needs_roi(self) -> bool {
        self == Self::Roi
    }
    pub fn needs_sampled_window(self) -> bool {
        matches!(self, Self::Flow | Self::BurstRgb | Self::BurstGrid)
    }
}

/// A validated view recipe. The feed is built once here and reused verbatim by
/// pre-roll planning, round delivery and the provenance annotation.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewSpec {
    pub mode: ViewMode,
    pub feed: FeedSpec,
    pub ttl_ms: u64,
    pub ttl_turns: u32,
}

impl ViewSpec {
    pub fn format(&self) -> &str {
        self.feed.formats.first().map(String::as_str).unwrap_or("")
    }
    pub fn fps(&self) -> Option<f64> {
        self.feed.window.fps
    }
    pub fn window_label(&self) -> String {
        window_label(&self.feed.window)
    }
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode.name(),
            "format": self.format(),
            "roi": self.feed.roi,
            "window": self.window_label(),
            "fps": self.fps(),
            "ttl_ms": self.ttl_ms,
            "ttl_turns": self.ttl_turns,
            "feed": crate::prompt::VIEW_FEED_ID,
        })
    }
}

pub fn window_label(window: &FeedWindow) -> String {
    if let Some(latest) = &window.latest {
        format!("latest(count={},max_age_ms={})", latest.count, latest.max_age_ms)
    } else if let Some(at) = window.at_ms {
        format!("at_ms={at}")
    } else if let Some([a, b]) = window.range_ms {
        format!("range_ms=[{a},{b}] fps={}", window.fps.unwrap_or(0.0))
    } else if let Some(preroll) = window.preroll_ms {
        format!("preroll_ms={preroll} fps={}", window.fps.unwrap_or(0.0))
    } else {
        "invalid".to_owned()
    }
}

/// A view accepted for this Trigger, waiting for its next model round.
#[derive(Debug, Clone, PartialEq)]
pub struct ArmedView {
    /// Monotonic identity of this reservation; a change tells pre-roll to drop
    /// everything prepared for the earlier one.
    pub token: u64,
    pub version: u64,
    pub scene_generation: u64,
    pub armed_at_us: u64,
    pub expires_at_us: u64,
    pub remaining_turns: u32,
    pub spec: ViewSpec,
}

/// The immutable snapshot a round was dispatched with. A view armed while this
/// round is running only reaches a later round.
#[derive(Debug, Clone, PartialEq)]
pub struct RoundView {
    pub token: u64,
    pub version: u64,
    pub armed_at_us: u64,
    pub expires_at_us: u64,
    pub spec: ViewSpec,
}

impl ArmedView {
    fn event_json(&self, remaining_turns: u32) -> Value {
        let mut v = self.spec.to_json();
        v["token"] = json!(self.token);
        v["version"] = json!(self.version);
        v["armed_at_us"] = json!(self.armed_at_us);
        v["expires_at_us"] = json!(self.expires_at_us);
        v["remaining_turns"] = json!(remaining_turns);
        v
    }
}

impl RoundView {
    pub fn event_json(&self) -> Value {
        let mut v = self.spec.to_json();
        v["token"] = json!(self.token);
        v["version"] = json!(self.version);
        v["armed_at_us"] = json!(self.armed_at_us);
        v["expires_at_us"] = json!(self.expires_at_us);
        v
    }
}

#[derive(Debug, Default)]
pub struct ViewStore {
    next_token: u64,
    pending: HashMap<Handle, ArmedView>,
    /// Consecutive completed pure observation rounds per Handle.
    pure: HashMap<Handle, u32>,
}

impl ViewStore {
    fn token(&mut self) -> u64 {
        self.next_token = self.next_token.saturating_add(1).max(1);
        self.next_token
    }
}


fn integer(map: &Map<String, Value>, key: &str, label: &str) -> Result<u64, String> {
    map.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{label}.{key} is required and must be a non-negative integer"))
}

fn signed(map: &Map<String, Value>, key: &str, label: &str) -> Result<i64, String> {
    map.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{label}.{key} is required and must be an integer"))
}

fn fps_of(map: &Map<String, Value>, view: &View) -> Result<f64, String> {
    let fps = map
        .get("fps")
        .and_then(Value::as_f64)
        .ok_or_else(|| "window.fps is required for range and preroll windows".to_owned())?;
    if !fps.is_finite() || !(0.1..=view.max_fps).contains(&fps) {
        return Err(format!("window.fps must be between 0.1 and {} (view.max_fps)", view.max_fps));
    }
    Ok(fps)
}

fn planned_from_span(span_ms: i64, fps: f64) -> usize {
    let step = (1_000_000.0 / fps).round().max(1.0) as i128;
    let span_us = i128::from(span_ms) * 1000;
    usize::try_from(span_us / step + 1).unwrap_or(usize::MAX)
}

fn parse_roi(value: &Value, viewport: Option<crate::roi::Roi>) -> Result<ConfigRoi, String> {
    let m = value.as_object().ok_or_else(|| "roi must be an object with x, y, w, h".to_owned())?;
    if let Some(key) = m.keys().find(|k| !matches!(k.as_str(), "x" | "y" | "w" | "h")) {
        return Err(format!("unknown roi field `{key}`"));
    }
    let x = signed(m, "x", "roi")?;
    let y = signed(m, "y", "roi")?;
    let w = integer(m, "w", "roi")?;
    let h = integer(m, "h", "roi")?;
    if w == 0 || h == 0 || w > u64::from(MAX_VIEW_ROI_SIDE) || h > u64::from(MAX_VIEW_ROI_SIDE) {
        return Err(format!("roi.w and roi.h must be between 1 and {MAX_VIEW_ROI_SIDE}"));
    }
    if x < 0 || y < 0 {
        return Err("roi.x and roi.y must not be negative".to_owned());
    }
    let x = i32::try_from(x).map_err(|_| "roi.x leaves the 32 bit pixel space".to_owned())?;
    let y = i32::try_from(y).map_err(|_| "roi.y leaves the 32 bit pixel space".to_owned())?;
    if crate::roi::Roi::new(x, y, w as u32, h as u32).is_none() {
        return Err("roi leaves the 32 bit pixel space".to_owned());
    }
    let viewport = viewport.ok_or_else(|| "the scene viewport has not been observed yet; roi cannot be bounded".to_owned())?;
    let (vx, vy) = viewport.desktop(0, 0).unwrap_or((0, 0));
    let (vw, vh) = viewport.dimensions();
    let right = i64::from(x) + i64::from(w as u32);
    let bottom = i64::from(y) + i64::from(h as u32);
    if x < vx || y < vy || right > i64::from(vx) + i64::from(vw) || bottom > i64::from(vy) + i64::from(vh) {
        return Err(format!("roi x={x} y={y} w={w} h={h} is outside the observed physical viewport {vw}x{vh}"));
    }
    Ok(ConfigRoi { x, y, w: w as u32, h: h as u32 })
}

fn parse_window(value: &Value, mode: ViewMode, view: &View) -> Result<(FeedWindow, String), String> {
    let m = value.as_object().ok_or_else(|| "window must be an object with kind".to_owned())?;
    let kind = m
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "window.kind is required (latest | at | range | preroll)".to_owned())?;
    let allowed: &[&str] = match kind {
        "latest" => &["kind", "count", "max_age_ms"],
        "at" => &["kind", "at_ms"],
        "range" => &["kind", "range_ms", "fps"],
        "preroll" => &["kind", "preroll_ms", "fps"],
        other => return Err(format!("unsupported window.kind `{other}` (latest | at | range | preroll)")),
    };
    if let Some(key) = m.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(format!("window.{key} is not valid for a `{kind}` window"));
    }
    if mode.needs_sampled_window() && !matches!(kind, "range" | "preroll") {
        return Err(format!("view mode `{}` needs window.kind=range or preroll with fps", mode.name()));
    }
    let max_ms = view.max_window_ms;
    match kind {
        "latest" => {
            let count = integer(m, "count", "window")?;
            let max_age_ms = integer(m, "max_age_ms", "window")?;
            if !(1..=8).contains(&count) {
                return Err("window.count must be between 1 and 8".to_owned());
            }
            if max_age_ms == 0 || max_age_ms > max_ms {
                return Err(format!("window.max_age_ms must be between 1 and {max_ms} (view.max_window_ms)"));
            }
            let window = FeedWindow {
                latest: Some(LatestWindow { count: count as u32, max_age_ms }),
                ..FeedWindow::default()
            };
            let label = window_label(&window);
            Ok((window, label))
        }
        "at" => {
            let at_ms = signed(m, "at_ms", "window")?;
            if at_ms > 0 || -i128::from(at_ms) > i128::from(max_ms) {
                return Err(format!("window.at_ms must be an offset in [-{max_ms}, 0] ms from the next round anchor"));
            }
            let window = FeedWindow { at_ms: Some(at_ms), ..FeedWindow::default() };
            let label = window_label(&window);
            Ok((window, label))
        }
        "range" => {
            let range = m
                .get("range_ms")
                .and_then(Value::as_array)
                .filter(|items| items.len() == 2)
                .ok_or_else(|| "window.range_ms must be a two-integer array [a, b]".to_owned())?;
            let a = range[0].as_i64().ok_or_else(|| "window.range_ms values must be integers".to_owned())?;
            let b = range[1].as_i64().ok_or_else(|| "window.range_ms values must be integers".to_owned())?;
            if a >= b {
                return Err("window.range_ms needs a < b".to_owned());
            }
            if b > 0 || -i128::from(a) > i128::from(max_ms) || i128::from(b) - i128::from(a) > i128::from(max_ms) {
                return Err(format!("window.range_ms must end at or before the next round anchor and span at most {max_ms} ms"));
            }
            let fps = fps_of(m, view)?;
            let planned = planned_from_span(b - a, fps);
            check_planned(mode, planned)?;
            let window = FeedWindow { range_ms: Some([a, b]), fps: Some(fps), ..FeedWindow::default() };
            let label = window_label(&window);
            Ok((window, label))
        }
        "preroll" => {
            let preroll_ms = integer(m, "preroll_ms", "window")?;
            if preroll_ms == 0 || preroll_ms > max_ms {
                return Err(format!("window.preroll_ms must be between 1 and {max_ms} (view.max_window_ms)"));
            }
            let fps = fps_of(m, view)?;
            let planned = planned_from_span(preroll_ms as i64, fps);
            check_planned(mode, planned)?;
            let window = FeedWindow {
                preroll_ms: Some(preroll_ms),
                fps: Some(fps),
                ..FeedWindow::default()
            };
            let label = window_label(&window);
            Ok((window, label))
        }
        _ => unreachable!("kinds are matched above"),
    }
}

fn check_planned(mode: ViewMode, planned: usize) -> Result<(), String> {
    if planned > MAX_VIEW_FRAMES {
        return Err(format!("the window asks for {planned} frames; at most {MAX_VIEW_FRAMES} are allowed for one view"));
    }
    if mode.needs_sampled_window() && planned < mode.min_frames() {
        return Err(format!(
            "mode `{}` ({}) needs at least {} frames in its window; the window yields {planned}",
            mode.name(),
            mode.format(),
            mode.min_frames()
        ));
    }
    Ok(())
}

/// Parse and bound one `view` tool argument object against this Trigger's
/// policy. Every unsupported or missing field is an explicit reason; nothing
/// is defaulted silently except `ttl_ms` (bounded by `view.max_ttl_ms`) and
/// `ttl_turns` (1, i.e. one-shot by default).
pub fn parse_view_request(
    raw: &Value,
    config: &crate::contract::TriggerConfig,
    viewport: Option<crate::roi::Roi>,
    quality: u8,
) -> Result<ViewSpec, String> {
    let m = raw.as_object().ok_or_else(|| "the view arguments must be an object".to_owned())?;
    for key in m.keys() {
        if !matches!(key.as_str(), "mode" | "roi" | "window" | "ttl_ms" | "ttl_turns") {
            return Err(format!("unknown view field `{key}`"));
        }
    }
    let mode_name = m
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| "mode is required (wide | roi | flow | burst_rgb | burst_grid)".to_owned())?;
    let mode = ViewMode::parse(mode_name).ok_or_else(|| {
        format!("unsupported view mode `{mode_name}` (supported: {})", VIEW_MODES.join(" | "))
    })?;
    let policy = &config.view;
    if !policy.modes.is_empty() && !policy.modes.iter().any(|m| m == mode.name()) {
        return Err(format!("view mode `{}` is not allowed by view.modes", mode.name()));
    }
    let roi = match (mode.needs_roi(), m.get("roi")) {
        (true, Some(value)) => Some(parse_roi(value, viewport)?),
        (true, None) => return Err("roi is required for mode=roi".to_owned()),
        (false, Some(_)) => return Err(format!("roi is only valid for mode=roi, not `{}`", mode.name())),
        (false, None) => None,
    };
    let window_value = m.get("window").ok_or_else(|| "window is required".to_owned())?;
    let (window, _label) = parse_window(window_value, mode, policy)?;
    let ttl_ms = match m.get("ttl_ms") {
        Some(value) => {
            let ttl = value.as_u64().ok_or_else(|| "ttl_ms must be a positive integer".to_owned())?;
            if ttl == 0 || ttl > policy.max_ttl_ms {
                return Err(format!("ttl_ms must be between 1 and {} (view.max_ttl_ms)", policy.max_ttl_ms));
            }
            ttl
        }
        None => policy.max_ttl_ms,
    };
    let ttl_turns = match m.get("ttl_turns") {
        Some(value) => {
            let turns = value.as_u64().ok_or_else(|| "ttl_turns must be a positive integer".to_owned())?;
            if turns == 0 || turns > u64::from(policy.max_ttl_turns) {
                return Err(format!("ttl_turns must be between 1 and {} (view.max_ttl_turns)", policy.max_ttl_turns));
            }
            turns as u32
        }
        None => 1,
    };
    let feed = FeedSpec {
        id: crate::prompt::VIEW_FEED_ID,
        roi,
        scale: crate::contract::config::Scale::Device,
        window,
        formats: vec![mode.format().to_owned()],
        quality,
        detail: crate::contract::config::Detail::High,
        max_frames: MAX_VIEW_FRAMES as u32,
        max_bytes: 192 * 1024 * 1024,
    };
    Ok(ViewSpec { mode, feed, ttl_ms, ttl_turns })
}

impl Host {
    /// The pending view of a live Trigger, for pre-roll planning.
    pub(crate) fn pending_view(&self, handle: Handle) -> Option<&ArmedView> {
        self.views.pending.get(&handle)
    }

    /// Why a previous reservation can no longer serve a round, if it cannot.
    fn view_invalid_reason(&self, source: Handle, armed: &ArmedView, version: u64, now: u64) -> Option<&'static str> {
        if self.estopped.is_some() {
            return Some("host stopped");
        }
        if armed.version != version {
            return Some("configuration version changed");
        }
        let Some(config) = self.kernel().config(source) else {
            return Some("trigger retired or generation changed");
        };
        if self.kernel().state(source).map(|state| state.version().get()) != Some(version) {
            return Some("configuration version changed");
        }
        if self.kernel().is_stopped(source) {
            return Some("trigger stopped");
        }
        if !config.view.enabled {
            return Some("view disabled");
        }
        if !config.view.modes.is_empty() && !config.view.modes.iter().any(|m| m == armed.spec.mode.name()) {
            return Some("view mode no longer allowed");
        }
        if !self.kernel().permits(source, Rights::VIEW) {
            return Some("view permission revoked");
        }
        if self.scene.generation != armed.scene_generation {
            return Some("scene changed");
        }
        if armed.remaining_turns == 0 {
            return Some("turn budget spent");
        }
        if now >= armed.expires_at_us {
            return Some("ttl expired");
        }
        if now < armed.armed_at_us {
            return Some("clock went backwards");
        }
        None
    }

    fn decay_view(&mut self, source: Handle, armed: Option<ArmedView>, mode: &str, reason: &str, now: u64) {
        let mut data = json!({"reason": reason, "mode": mode});
        if let Some(armed) = &armed {
            data = armed.event_json(armed.remaining_turns);
            data["reason"] = json!(reason);
        }
        self.bus.emit(now, EventKind::Other("view.decayed".to_owned()), Some(source), None, data);
    }

    /// Drop every armed view that expired, was revoked, or crossed a version /
    /// scene generation boundary. Called before scheduling and capture planning.
    pub(crate) fn expire_views(&mut self, now: u64) {
        if self.views.pending.is_empty() {
            return;
        }
        let handles: Vec<Handle> = self.views.pending.keys().copied().collect();
        for handle in handles {
            let reason = {
                let Some(armed) = self.views.pending.get(&handle) else { continue };
                match self.view_invalid_reason(handle, armed, armed.version, now) {
                    Some(reason) => Some(reason),
                    None if armed.spec.feed.window.preroll_ms.is_some()
                        && self.kernel().next_due_us(handle).is_none() =>
                    {
                        Some("no scheduled next round for the preroll window")
                    }
                    None => None,
                }
            };
            if let Some(reason) = reason
                && let Some(armed) = self.views.pending.remove(&handle)
            {
                let mode = armed.spec.mode.name();
                self.decay_view(handle, Some(armed), mode, reason, now);
            }
        }
    }

    /// Take the Trigger's pending view for one round it is dispatching now.
    pub(crate) fn take_view_for_round(&mut self, source: Handle, version: u64, round: RoundId, now: u64) -> Option<RoundView> {
        let invalid = self
            .views
            .pending
            .get(&source)
            .and_then(|armed| self.view_invalid_reason(source, armed, version, now));
        if let Some(reason) = invalid {
            let armed = self.views.pending.remove(&source)?;
            let mode = armed.spec.mode.name();
            self.decay_view(source, Some(armed), mode, reason, now);
            return None;
        }
        let remaining = self.views.pending.get(&source)?.remaining_turns.saturating_sub(1);
        let mut armed = if remaining == 0 {
            self.views.pending.remove(&source)?
        } else {
            let pending = self.views.pending.get_mut(&source)?;
            pending.remaining_turns = remaining;
            pending.clone()
        };
        let mut served_event = armed.event_json(remaining);
        served_event["round"] = json!(round.get());
        self.bus.emit(now, EventKind::Other("view.served".to_owned()), Some(source), Some(round.get()), served_event);
        let mode = armed.spec.mode.name();
        let out = RoundView {
            token: armed.token,
            version: armed.version,
            armed_at_us: armed.armed_at_us,
            expires_at_us: armed.expires_at_us,
            spec: armed.spec.clone(),
        };
        if remaining == 0 {
            // The reservation is spent after serving this one round; say so
            // in the audit stream exactly as for any other decay. The decay
            // snapshot is the spent reservation: remaining_turns is 0 exactly
            // like the served event that preceded it.
            armed.remaining_turns = 0;
            self.decay_view(source, Some(armed), mode, "turn budget spent", now);
        }
        Some(out)
    }

    /// Record a committed round against the pure-observation streak.
    pub(crate) fn note_view_outcome(&mut self, source: Handle, view_attempts: u32, pure_view: bool) {
        if !pure_view {
            // Only a round with a genuinely accepted non-view action/control
            // clears the pure-observation fuse.
            self.views.pure.remove(&source);
        } else if view_attempts > 0 {
            // A round with view attempts and no accepted action extends it.
            let count = self.views.pure.entry(source).or_insert(0);
            *count = count.saturating_add(1);
        }
        // Text-only, lifecycle/reply-only and all-refused rounds have
        // view_attempts == 0 and pure_view == true: they leave the fuse alone.
    }

    /// Emergency stop: no armed view survives.
    pub(crate) fn clear_views(&mut self, now: u64, reason: &str) {
        if self.views.pending.is_empty() {
            return;
        }
        let pending: Vec<(Handle, ArmedView)> = self.views.pending.drain().collect();
        for (handle, armed) in pending {
            let mode = armed.spec.mode.name();
            self.decay_view(handle, Some(armed), mode, reason, now);
        }
    }

    /// The `view` tool's handler. It only ever touches `round.source`: there is
    /// no target parameter and no cross-Trigger read or write.
    pub(crate) fn view_intent(&mut self, round: &mut ModelRound, queued: &Queued, raw: &Value, now: u64) {
        let Some(config) = round.config.clone() else {
            round.refuse(queued, "view is unavailable: this round has no configuration snapshot");
            return;
        };
        if !config.view.enabled {
            round.refuse(queued, "view is not enabled for this Trigger (view.enabled=false)");
            return;
        }
        if self.estopped.is_some() {
            round.refuse(queued, "view is unavailable: the host is stopped");
            return;
        }
        if !self.kernel().permits(round.source, Rights::VIEW) {
            round.refuse(queued, "view permission is not held by this Trigger");
            return;
        }
        // The same offer rule as the menu of this actual round: a function
        // call named `view` is executable only when this round's Functions
        // core menu really carries it (core tools on, live core allow-list
        // including view.enabled and VIEW, prefix schema present). A model
        // that constructs the call by name while core tools are off is refused
        // before any attempt counter or armed state changes.
        let offered = round
            .caller_twin
            .recipe
            .as_ref()
            .is_some_and(|recipe| recipe.offers_view());
        if !offered {
            round.refuse(
                queued,
                "view rejected: the tool is not offered to this round (Functions with input.tools.core=true is required; view is a core tool)",
            );
            return;
        }
        round.view_attempts = round.view_attempts.saturating_add(1);
        if round.view_attempts > MAX_VIEW_CALLS_PER_ROUND {
            round.refuse(queued, &format!("view call limit reached: at most {MAX_VIEW_CALLS_PER_ROUND} view calls per round"));
            return;
        }
        let prior = self.views.pure.get(&round.source).copied().unwrap_or(0);
        let effective = if round.pure_view { prior } else { 0 };
        if effective >= config.view.max_pure_rounds {
            round.refuse(
                queued,
                &format!(
                    "pure view round limit reached: {effective} consecutive pure observation round(s), view.max_pure_rounds={}; act on the current view or speak before requesting another",
                    config.view.max_pure_rounds
                ),
            );
            return;
        }
        // Target-model capability is checked before accepting: a text-only route
        // must hear an explicit refusal, not an accepted view that then fails.
        let (host_model, host_provider, _) = assembly::host_model_defaults(&self.config);
        let model = config.inference.model.clone().or(host_model).unwrap_or_else(|| "deepseek-flash".to_owned());
        let provider = config.inference.provider.clone().or(host_provider).unwrap_or_default();
        if let Some(transport) = self.model.as_ref() {
            let capabilities = transport
                .capabilities(&provider, &model)
                .unwrap_or_else(crate::transport::ModelCapabilities::legacy);
            if !capabilities.image {
                round.refuse(
                    queued,
                    &format!("view rejected: route {provider}/{model} declares no image input capability"),
                );
                return;
            }
        }
        let viewport = self.scene.viewport_roi();
        let spec = match parse_view_request(raw, &config, viewport, self.config.device.capture_quality) {
            Ok(spec) => spec,
            Err(reason) => {
                round.refuse(queued, &format!("view rejected: {reason}"));
                return;
            }
        };
        if spec.feed.window.preroll_ms.is_some() && self.kernel().next_due_us(round.source).is_none() {
            round.refuse(
                queued,
                "view rejected: window.kind=preroll needs a scheduled next round; this Trigger has no next timer (use a range or latest window)",
            );
            return;
        }
        let token = self.views.token();
        let armed = ArmedView {
            token,
            version: round.version,
            scene_generation: self.scene.generation,
            armed_at_us: now,
            expires_at_us: now.saturating_add(spec.ttl_ms.saturating_mul(1_000)),
            remaining_turns: spec.ttl_turns,
            spec,
        };
        let mut receipt = armed.event_json(armed.remaining_turns);
        receipt["armed"] = json!(true);
        // A new reservation makes every older view plan for this Trigger
        // obsolete now, including blocks planned since the last plan pass.
        // Purge them before the next dispatch can take an old token's block.
        self.preroll.purge_view(round.source);
        self.views.pending.insert(round.source, armed.clone());
        round.view_accepted = round.view_accepted.saturating_add(1);
        let mut event = armed.event_json(armed.remaining_turns);
        event["round"] = json!(round.id.get());
        self.bus.emit(now, EventKind::Other("view.armed".to_owned()), Some(round.source), Some(round.id.get()), event);
        round.tool_result(queued, receipt);
    }
}
