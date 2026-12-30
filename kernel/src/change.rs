//! Pure local change detection for frame-change Triggers (P07/G-18).
//!
//! This module owns only the policy state machine over RGBA8 frames. It has
//! no clocks, devices, host state or I/O. Contract fields carry the user-visible
//! timings (`settle_ms`, `max_wait_ms`, `cooldown_ms`, `noise_filter`); the
//! pixel thresholds below are implementation policy, versioned by
//! [`ALGORITHM_NAME`]/[`ALGORITHM_VERSION`] and documented in docs/CHANGE.md.
//! They are not claimed to be user-specified contract constants.

/// Algorithm identity attached to observations / events for diagnosis.
pub const ALGORITHM_NAME: &str = "hr-change-tile-v1";
pub const ALGORITHM_VERSION: u32 = 1;
/// Side of the square comparison tile in image pixels.
pub const TILE_PX: u32 = 16;
/// Most component boxes returned in one merged summary.
pub const MAX_BBOXES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoiseFilter {
    Off,
    Standard,
    Strict,
}
impl Default for NoiseFilter { fn default() -> Self { Self::Standard } }
impl NoiseFilter {
    pub const VALUES: &'static [&'static str] = &["off", "standard", "strict"];
    pub fn parse(text: &str) -> Option<Self> {
        match text { "off" => Some(Self::Off), "standard" => Some(Self::Standard), "strict" => Some(Self::Strict), _ => None }
    }
    pub fn as_str(self) -> &'static str { match self { Self::Off => "off", Self::Standard => "standard", Self::Strict => "strict" } }
}
impl std::fmt::Display for NoiseFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
}

/// Implementation thresholds selected by a NoiseFilter (not contract values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseThresholds {
    /// Maximum RGB-channel absolute difference ignored as sub-threshold noise.
    pub pixel_threshold: u8,
    /// Changed pixels required inside one 16x16 tile for that tile to be dirty.
    pub tile_min_pixels: u32,
    /// Changed pixels required in the whole frame for a significant change.
    pub min_changed_pixels: u32,
}

pub fn thresholds(filter: NoiseFilter) -> NoiseThresholds {
    match filter {
        NoiseFilter::Off => NoiseThresholds { pixel_threshold: 1, tile_min_pixels: 1, min_changed_pixels: 1 },
        NoiseFilter::Standard => NoiseThresholds { pixel_threshold: 24, tile_min_pixels: 4, min_changed_pixels: 24 },
        NoiseFilter::Strict => NoiseThresholds { pixel_threshold: 48, tile_min_pixels: 8, min_changed_pixels: 96 },
    }
}

/// Contract-facing timing/filter policy. All times are microseconds in the
/// detector; the contract stores milliseconds and converts with `ms * 1000`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangePolicy {
    pub settle_ms: u64,
    pub max_wait_ms: u64,
    pub cooldown_ms: u64,
    pub noise_filter: NoiseFilter,
}
impl Default for ChangePolicy {
    fn default() -> Self {
        Self { settle_ms: 150, max_wait_ms: 600, cooldown_ms: 100, noise_filter: NoiseFilter::Standard }
    }
}

/// RGBA8 frame observed by a change detector. `epoch` is the adapter scene epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub captured_us: u64,
    pub frame_seq: u64,
    pub epoch: u64,
}
impl ChangeFrame {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>, captured_us: u64, frame_seq: u64, epoch: u64) -> Self {
        Self { width, height, pixels, captured_us, frame_seq, epoch }
    }
    pub fn valid(&self) -> bool {
        let len = (self.width as usize).checked_mul(self.height as usize).and_then(|v| v.checked_mul(4));
        self.width > 0 && self.height > 0 && len == Some(self.pixels.len())
    }
}

/// Pixel-space rectangle (image coordinates, half-open).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChangeBox { pub x: u32, pub y: u32, pub width: u32, pub height: u32 }
impl ChangeBox {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self { Self { x, y, width, height } }
    pub fn right(&self) -> u32 { self.x.saturating_add(self.width) }
    pub fn bottom(&self) -> u32 { self.y.saturating_add(self.height) }
    pub fn contains(&self, x: u32, y: u32) -> bool { x >= self.x && x < self.right() && y >= self.y && y < self.bottom() }
    fn union(&self, other: &Self) -> Self {
        let x = self.x.min(other.x); let y = self.y.min(other.y);
        Self { x, y, width: self.right().max(other.right()).saturating_sub(x), height: self.bottom().max(other.bottom()).saturating_sub(y) }
    }
}

/// Why a decision emitted. Stable spellings are also used in event data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeReason { Settled, MaxWait, Anchor }
impl ChangeReason {
    pub fn as_str(self) -> &'static str { match self { Self::Settled => "settled", Self::MaxWait => "max_wait", Self::Anchor => "anchor" } }
}
impl std::fmt::Display for ChangeReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
}

/// Result of one observation or anchor. `Emit` is the only value that starts a
/// model/program round. `bboxes` is one merged summary of all hot components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeDecision {
    None,
    Pending,
    Emit { reason: ChangeReason, bboxes: Vec<ChangeBox>, settled: bool, forced: bool },
    Noise,
}

#[derive(Debug, Clone)]
struct Pending {
    since_us: u64,
    last_change_us: u64,
    last_observed: ChangeFrame,
    bboxes: Vec<ChangeBox>,
}

#[derive(Debug, Clone)]
pub struct ChangeDetector {
    policy: ChangePolicy,
    epoch: Option<u64>,
    baseline: Option<ChangeFrame>,
    pending: Option<Pending>,
    cooldown_until_us: u64,
}

impl ChangeDetector {
    pub fn new(policy: ChangePolicy) -> Self {
        Self { policy, epoch: None, baseline: None, pending: None, cooldown_until_us: 0 }
    }
    pub fn policy(&self) -> &ChangePolicy { &self.policy }
    pub fn epoch(&self) -> Option<u64> { self.epoch }
    pub fn baseline(&self) -> Option<&ChangeFrame> { self.baseline.as_ref() }
    pub fn has_pending(&self) -> bool { self.pending.is_some() }
    pub fn cooldown_until_us(&self) -> u64 { self.cooldown_until_us }
    /// Forget baseline, pending and cooldown. Used on revoke/stop/pause/estop/scene.
    pub fn reset(&mut self) {
        self.epoch = None; self.baseline = None; self.pending = None; self.cooldown_until_us = 0;
    }
    /// Make `frame` the new baseline (scene rebase / first frame of a new epoch).
    pub fn rebase(&mut self, frame: &ChangeFrame) {
        self.epoch = Some(frame.epoch);
        self.baseline = Some(frame.clone());
        self.pending = None;
        self.cooldown_until_us = 0;
    }

    /// Observe one frame at host time `now_us`. `cursor` (optional) is ignored
    /// pixel-space mask: changes entirely inside it do not trigger (or settle)
    /// unless they extend beyond it.
    pub fn observe(&mut self, frame: &ChangeFrame, now_us: u64, cursor: Option<ChangeBox>) -> ChangeDecision {
        if !frame.valid() { return ChangeDecision::None; }
        if self.epoch != Some(frame.epoch) {
            self.rebase(frame);
            return ChangeDecision::None;
        }
        let Some(baseline) = self.baseline.as_ref() else {
            self.rebase(frame);
            return ChangeDecision::None;
        };
        if baseline.width != frame.width || baseline.height != frame.height {
            self.rebase(frame);
            return ChangeDecision::None;
        }
        let th = thresholds(self.policy.noise_filter);
        let diff = diff_summary(baseline, frame, th, cursor);
        if !diff.significant {
            // Returning to the baseline (A -> B -> A) cancels a pending change.
            self.pending = None;
            return if diff.raw_changed > 0 { ChangeDecision::Noise } else { ChangeDecision::None };
        }
        let refreshed = match self.pending.as_ref() {
            None => true,
            Some(p) => {
                if p.last_observed.pixels == frame.pixels {
                    false
                } else {
                    diff_summary(&p.last_observed, frame, th, cursor).significant
                }
            }
        };
        match self.pending.as_mut() {
            None => {
                self.pending = Some(Pending { since_us: now_us, last_change_us: now_us, last_observed: frame.clone(), bboxes: diff.boxes });
            }
            Some(p) => {
                let moved_boxes = if refreshed { diff.boxes } else { p.bboxes.clone() };
                if refreshed { p.last_change_us = now_us; }
                // Always keep the newest observed frame for the eventual delivery;
                // a sub-threshold noise frame does not reset the settle timer.
                p.last_observed = frame.clone();
                p.bboxes = moved_boxes;
            }
        }
        let pending = self.pending.as_ref().expect("pending exists");
        if now_us < self.cooldown_until_us { return ChangeDecision::Pending; }
        let since_ms = now_us.saturating_sub(pending.since_us) / 1_000;
        let stable_ms = now_us.saturating_sub(pending.last_change_us) / 1_000;
        let forced = since_ms >= self.policy.max_wait_ms;
        let settled = stable_ms >= self.policy.settle_ms;
        if !forced && !settled { return ChangeDecision::Pending; }
        let reason = if forced { ChangeReason::MaxWait } else { ChangeReason::Settled };
        let pending = self.pending.take().expect("pending exists");
        self.baseline = Some(pending.last_observed);
        self.cooldown_until_us = now_us.saturating_add(self.policy.cooldown_ms.saturating_mul(1_000));
        ChangeDecision::Emit { reason, bboxes: pending.bboxes, settled: !forced, forced }
    }

    /// Anchor-driven emission (successful device click/key, voice Query, scene
    /// epoch change). An anchor is forced even when pixels are static. When
    /// `frame` is supplied it replaces the baseline (new epoch/current frame);
    /// without `frame` the existing baseline of the current epoch is used and
    /// `None` is returned if there is no such baseline.
    pub fn anchor(&mut self, frame: Option<&ChangeFrame>, now_us: u64) -> ChangeDecision {
        if let Some(frame) = frame {
            if !frame.valid() { return ChangeDecision::None; }
            self.epoch = Some(frame.epoch);
            self.baseline = Some(frame.clone());
        }
        if self.baseline.is_none() { return ChangeDecision::None; }
        self.pending = None;
        self.cooldown_until_us = now_us.saturating_add(self.policy.cooldown_ms.saturating_mul(1_000));
        ChangeDecision::Emit { reason: ChangeReason::Anchor, bboxes: Vec::new(), settled: false, forced: true }
    }
}

struct DiffSummary { raw_changed: u32, significant: bool, boxes: Vec<ChangeBox> }

fn diff_summary(a: &ChangeFrame, b: &ChangeFrame, th: NoiseThresholds, ignore: Option<ChangeBox>) -> DiffSummary {
    if a.pixels == b.pixels {
        return DiffSummary { raw_changed: 0, significant: false, boxes: Vec::new() };
    }
    let width = a.width as usize;
    let height = a.height as usize;
    let across = a.width.div_ceil(TILE_PX);
    let down = a.height.div_ceil(TILE_PX);
    let tiles = across as usize * down as usize;
    let mut counts: Vec<u32> = Vec::new();
    let mut minmax: Vec<Option<(u32, u32, u32, u32)>> = Vec::new();
    let mut changed = 0u32;
    let mut raw = 0u32;
    let row_bytes = width * 4;
    let (rows_a, _) = a.pixels.as_chunks::<4>();
    let (rows_b, _) = b.pixels.as_chunks::<4>();
    let _ = row_bytes;

    for y in 0..height {
        let row_start = y * width;
        let row_a = &rows_a[row_start..row_start + width];
        let row_b = &rows_b[row_start..row_start + width];
        if row_a == row_b {
            continue;
        }
        let uy = y as u32;
        let row_tile_base = ((uy / TILE_PX) * across) as usize;
        let mut scan_span = |x_start: usize, x_end: usize| {
            for (rel_x, (pa, pb)) in row_a[x_start..x_end].iter().zip(&row_b[x_start..x_end]).enumerate() {
                if pa[0] == pb[0] && pa[1] == pb[1] && pa[2] == pb[2] {
                    continue;
                }
                let dr = pa[0].abs_diff(pb[0]);
                let dg = pa[1].abs_diff(pb[1]);
                let db = pa[2].abs_diff(pb[2]);
                let d = dr.max(dg).max(db);
                if d == 0 {
                    continue;
                }
                raw += 1;
                if d <= th.pixel_threshold {
                    continue;
                }
                if counts.is_empty() {
                    counts.resize(tiles, 0);
                    minmax.resize(tiles, None);
                }
                changed += 1;
                let ux = (x_start + rel_x) as u32;
                let slot = row_tile_base + (ux / TILE_PX) as usize;
                counts[slot] = counts[slot].saturating_add(1);
                minmax[slot] = Some(match minmax[slot] {
                    None => (ux, uy, ux, uy),
                    Some((x0, y0, x1, y1)) => (x0.min(ux), y0.min(uy), x1.max(ux), y1.max(uy)),
                });
            }
        };
        if let Some(ig) = ignore.filter(|m| uy >= m.y && uy < m.bottom()) {
            let x0 = ig.x.min(a.width) as usize;
            let x1 = ig.right().min(a.width) as usize;
            if x0 > 0 {
                scan_span(0, x0);
            }
            if x1 < width {
                scan_span(x1, width);
            }
        } else {
            scan_span(0, width);
        }
    }

    if counts.is_empty()
        || changed < th.min_changed_pixels
        || !counts.iter().any(|&c| c >= th.tile_min_pixels)
    {
        return DiffSummary { raw_changed: raw, significant: false, boxes: Vec::new() };
    }
    // Connected dirty tiles (8-neighbour) -> one bounding box per hot component.
    let mut seen = vec![false; tiles];
    let mut boxes = Vec::new();
    for start in 0..tiles {
        if counts[start] < th.tile_min_pixels || seen[start] { continue; }
        let mut stack = vec![start]; seen[start] = true; let mut merged: Option<ChangeBox> = None;
        while let Some(index) = stack.pop() {
            if let Some((x0, y0, x1, y1)) = minmax[index] {
                let bx = ChangeBox::new(x0, y0, x1.saturating_sub(x0).saturating_add(1), y1.saturating_sub(y0).saturating_add(1));
                merged = Some(match merged { None => bx, Some(m) => m.union(&bx) });
            }
            let tx = (index as u32) % across; let ty = (index as u32) / across;
            for dy in -1i32..=1 { for dx in -1i32..=1 {
                if dx == 0 && dy == 0 { continue; }
                let nx = tx as i32 + dx; let ny = ty as i32 + dy;
                if nx < 0 || ny < 0 || nx >= across as i32 || ny >= down as i32 { continue; }
                let next = (ny as u32 * across + nx as u32) as usize;
                if counts[next] >= th.tile_min_pixels && !seen[next] { seen[next] = true; stack.push(next); }
            }}
        }
        if let Some(merged) = merged { boxes.push(merged); }
    }
    boxes.sort_by_key(|b| (b.y, b.x, b.width, b.height));
    while boxes.len() > MAX_BBOXES {
        let overflow = boxes.pop().expect("more than MAX_BBOXES");
        let last = boxes.pop().expect("at least MAX_BBOXES");
        boxes.push(last.union(&overflow));
    }
    DiffSummary { raw_changed: raw, significant: true, boxes }
}

/// Free-function form of [`ChangeDetector::observe`] for callers that keep
/// policy and state together in their own watcher object.
pub fn observe(detector: &mut ChangeDetector, frame: &ChangeFrame, now_us: u64, cursor: Option<ChangeBox>) -> ChangeDecision {
    detector.observe(frame, now_us, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, color: [u8; 4], seq: u64, t: u64, epoch: u64) -> ChangeFrame {
        let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..w * h { pixels.extend_from_slice(&color); }
        ChangeFrame::new(w, h, pixels, t, seq, epoch)
    }
    fn paint(mut frame: ChangeFrame, x0: u32, y0: u32, w: u32, h: u32, color: [u8; 4]) -> ChangeFrame {
        for y in y0..y0 + h { for x in x0..x0 + w {
            let i = ((y * frame.width + x) * 4) as usize;
            frame.pixels[i..i + 4].copy_from_slice(&color);
        }}
        frame
    }
    fn policy(noise: NoiseFilter) -> ChangePolicy { ChangePolicy { settle_ms: 150, max_wait_ms: 600, cooldown_ms: 100, noise_filter: noise } }
    fn emitted(d: &ChangeDecision) -> bool { matches!(d, ChangeDecision::Emit { .. }) }

    #[test]
    fn static_sequence_produces_none_and_no_emit() {
        let mut d = ChangeDetector::new(policy(NoiseFilter::Standard));
        let f = solid(64, 48, [30, 40, 50, 255], 1, 1_000, 7);
        assert_eq!(d.observe(&f, 1_000, None), ChangeDecision::None);
        let mut t = 1_000;
        for seq in 2..20 { t += 50_000; let q = ChangeFrame::new(64,48,f.pixels.clone(),t,seq,7); assert_eq!(d.observe(&q,t,None),ChangeDecision::None); }
        assert!(!d.has_pending());
    }

    #[test]
    fn point_and_small_area_are_noise_in_standard_and_strict_but_off_accepts_off() {
        let base = solid(64, 48, [30, 40, 50, 255], 1, 0, 7);
        for filter in [NoiseFilter::Off, NoiseFilter::Standard, NoiseFilter::Strict] {
            let mut d = ChangeDetector::new(ChangePolicy { settle_ms: 0, ..policy(filter) });
            d.rebase(&base);
            let point = paint(base.clone(), 10, 10, 1, 1, [240, 10, 10, 255]);
            let got = d.observe(&point, 1_000, None);
            if filter == NoiseFilter::Off { assert!(emitted(&got), "off accepts a one-pixel change: {got:?}"); }
            else { assert_eq!(got, ChangeDecision::Noise, "{filter}: point is noise"); }
        }
        // 8x8 block = 64 pixels: standard accepts, strict (96px) rejects.
        let block = paint(base.clone(), 10, 10, 8, 8, [240, 10, 10, 255]);
        let mut st = ChangeDetector::new(ChangePolicy { settle_ms: 0, ..policy(NoiseFilter::Standard) }); st.rebase(&base);
        assert!(emitted(&st.observe(&block, 1_000, None)));
        let mut strict = ChangeDetector::new(ChangePolicy { settle_ms: 0, ..policy(NoiseFilter::Strict) }); strict.rebase(&base);
        assert_eq!(strict.observe(&block, 1_000, None), ChangeDecision::Noise);
        let mut off = ChangeDetector::new(ChangePolicy { settle_ms: 0, ..policy(NoiseFilter::Off) }); off.rebase(&base);
        assert!(emitted(&off.observe(&block, 1_000, None)));
    }

    #[test]
    fn cursor_mask_suppresses_changes_inside_it_even_when_off() {
        let base = solid(64, 48, [30, 40, 50, 255], 1, 0, 7);
        let cursor = ChangeBox::new(20, 20, 8, 8);
        let moved = paint(base.clone(), 20, 20, 8, 8, [255, 255, 255, 255]);
        for filter in [NoiseFilter::Off, NoiseFilter::Standard, NoiseFilter::Strict] {
            let mut d = ChangeDetector::new(ChangePolicy { settle_ms: 0, ..policy(filter) }); d.rebase(&base);
            let got = d.observe(&moved, 1_000, Some(cursor));
            assert_eq!(got, ChangeDecision::None, "{filter}: cursor-only movement is ignored");
        }
        // A hover/menu swap outside the cursor box is a real change.
        let menu = paint(base.clone(), 40, 10, 12, 12, [240, 10, 10, 255]);
        let mut d = ChangeDetector::new(ChangePolicy { settle_ms: 0, ..policy(NoiseFilter::Standard) }); d.rebase(&base);
        assert!(emitted(&d.observe(&menu, 1_000, Some(cursor))));
    }

    #[test]
    fn settled_change_emits_once_and_following_static_frames_stay_quiet() {
        let mut d = ChangeDetector::new(policy(NoiseFilter::Standard));
        let base = solid(64, 48, [30, 40, 50, 255], 1, 0, 7); d.rebase(&base);
        let button = paint(base.clone(), 8, 8, 12, 12, [240, 10, 10, 255]);
        assert_eq!(d.observe(&button, 100_000, None), ChangeDecision::Pending);
        assert_eq!(d.observe(&button, 249_999, None), ChangeDecision::Pending);
        let dec = d.observe(&button, 250_000, None);
        match dec { ChangeDecision::Emit { reason, bboxes, settled, forced } => {
            assert_eq!(reason, ChangeReason::Settled); assert!(settled); assert!(!forced);
            assert_eq!(bboxes.len(), 1); assert_eq!(bboxes[0], ChangeBox::new(8,8,12,12));
        }, other => panic!("expected emit: {other:?}"), }
        let mut t = 160_000;
        for seq in 2..30 { t += 50_000; let q = ChangeFrame::new(64,48,button.pixels.clone(),t,seq,7); assert_eq!(d.observe(&q,t,None),ChangeDecision::None); }
    }

    #[test]
    fn continuous_animation_forces_at_max_wait_then_stable_is_quiet() {
        let p = ChangePolicy { settle_ms: 150, max_wait_ms: 600, cooldown_ms: 200, noise_filter: NoiseFilter::Off };
        let mut d = ChangeDetector::new(p); let base = solid(64,48,[10,10,10,255],1,0,7); d.rebase(&base);
        let mut got = ChangeDecision::None; let mut forced_count = 0;
        for step in 0..=12u64 {
            let t = step * 50_000;
            let frame = paint(base.clone(), 8 + (step as u32) % 12, 8, 10, 10, [(40 + step * 10) as u8, 20, 30, 255]);
            let dec = d.observe(&frame, t, None);
            if let ChangeDecision::Emit { reason, forced, .. } = &dec {
                assert_eq!(*reason, ChangeReason::MaxWait); assert!(*forced); forced_count += 1; got = dec.clone();
                assert!(t >= 600_000, "forced no earlier than max_wait: {t}");
                // After first forced emit, keep checking a bit; cooldown + next max_wait
                // cannot emit again inside the 600ms horizon.
                break;
            }
        }
        assert_eq!(forced_count, 1); assert!(emitted(&got));
        let stable = d.baseline().expect("baseline updated").clone();
        let dec = d.observe(&stable, 1_000_000, None); assert_eq!(dec, ChangeDecision::None);
    }

    #[test]
    fn a_b_a_oscillation_and_short_flicker_do_not_emit() {
        let p = ChangePolicy { settle_ms: 150, max_wait_ms: 600, cooldown_ms: 0, noise_filter: NoiseFilter::Off };
        let mut d = ChangeDetector::new(p); let a = solid(64,48,[20,20,20,255],1,0,7); d.rebase(&a);
        let b = paint(a.clone(), 10, 10, 12, 12, [240, 10, 10, 255]);
        assert_eq!(d.observe(&b, 100_000, None), ChangeDecision::Pending);
        assert_eq!(d.observe(&a, 150_000, None), ChangeDecision::None, "back to A cancels pending");
        let mut t = 200_000;
        for _ in 0..20 { // periodic short flicker below settle, returning to A between peaks
            t += 50_000; assert_eq!(d.observe(&b, t, None), ChangeDecision::Pending);
            t += 50_000; assert_eq!(d.observe(&a, t, None), ChangeDecision::None);
        }
        assert!(!d.has_pending());
    }

    #[test]
    fn scroll_changes_until_stop_then_settles_exactly_once() {
        let p = ChangePolicy { settle_ms: 150, max_wait_ms: 600, cooldown_ms: 100, noise_filter: NoiseFilter::Off };
        let mut d = ChangeDetector::new(p); let a = solid(64,48,[20,20,20,255],1,0,7); d.rebase(&a);
        for frame_no in 1..=5u64 {
            let t = frame_no * 50_000;
            let f = paint(a.clone(), (frame_no as u32) * 3, 4, 20, 20, [100 + frame_no as u8 * 20, 50, 50, 255]);
            let dec = d.observe(&f, t, None);
            assert!(matches!(dec, ChangeDecision::Pending), "scroll frame {frame_no}: {dec:?}");
        }
        let final_frame = paint(a.clone(), 17, 4, 22, 22, [230, 50, 50, 255]);
        assert_eq!(d.observe(&final_frame, 300_000, None), ChangeDecision::Pending);
        assert_eq!(d.observe(&final_frame, 400_000, None), ChangeDecision::Pending);
        let dec = d.observe(&final_frame, 450_000, None);
        assert!(matches!(dec, ChangeDecision::Emit { reason: ChangeReason::Settled, settled: true, forced: false, .. }), "{dec:?}");
        let mut t = 500_000; for seq in 10..25 { t += 50_000; let q = ChangeFrame::new(64,48,final_frame.pixels.clone(),t,seq,7); assert_eq!(d.observe(&q,t,None),ChangeDecision::None); }
    }

    #[test]
    fn cooldown_defers_and_merges_changes_without_losing_them() {
        let p = ChangePolicy { settle_ms: 0, max_wait_ms: 600, cooldown_ms: 300, noise_filter: NoiseFilter::Off };
        let mut d = ChangeDetector::new(p); let a = solid(64,48,[20,20,20,255],1,0,7); d.rebase(&a);
        let b = paint(a.clone(), 4, 4, 12, 12, [100, 20, 20, 255]);
        let c = paint(a.clone(), 30, 10, 12, 12, [200, 40, 40, 255]);
        assert!(matches!(d.observe(&b, 1_000_000, None), ChangeDecision::Emit { reason: ChangeReason::Settled, .. }));
        // During cooldown the next two changes merge into one pending candidate.
        assert_eq!(d.observe(&c, 1_100_000, None), ChangeDecision::Pending);
        let d2 = paint(c.clone(), 34, 10, 8, 8, [250, 90, 90, 255]);
        assert_eq!(d.observe(&d2, 1_200_000, None), ChangeDecision::Pending);
        let late = d.observe(&d2, 1_350_000, None);
        match late { ChangeDecision::Emit { bboxes, settled, .. } => {
            assert!(settled); assert!(!bboxes.is_empty()); assert!(bboxes.iter().any(|b| b.x.saturating_add(b.width) >= 42), "latest changes survive cooldown merge: {bboxes:?}");
        }, other => panic!("cooldown-elapsed change must not be lost: {other:?}"), }
        assert_eq!(d.observe(&d2, 1_360_000, None), ChangeDecision::None);
    }

    #[test]
    fn multi_hotspot_batch_is_one_emit_with_merged_boxes() {
        let p = ChangePolicy { settle_ms: 0, max_wait_ms: 600, cooldown_ms: 100, noise_filter: NoiseFilter::Standard };
        let mut d = ChangeDetector::new(p); let a = solid(128,96,[20,20,20,255],1,0,7); d.rebase(&a);
        let mut f = paint(a.clone(), 4, 4, 20, 20, [240, 10, 10, 255]);
        f = paint(f, 90, 50, 24, 24, [10, 240, 10, 255]);
        f = paint(f, 40, 70, 16, 16, [10, 10, 240, 255]);
        let dec = d.observe(&f, 1_000_000, None);
        match dec { ChangeDecision::Emit { bboxes, .. } => {
            assert_eq!(bboxes.len(), 3, "three separated hot components merge into one Emit: {bboxes:?}");
            assert!(bboxes[0].x < 30 && bboxes[0].y < 30, "top-left hotspot: {bboxes:?}");
            assert!(bboxes[1].x > 80, "second sorted by y is the right hotspot: {bboxes:?}");
            assert!(bboxes[2].x < 60, "third sorted by y is the mid-left hotspot: {bboxes:?}");
        }, other => panic!("expected one emit: {other:?}"), }
        assert_eq!(d.observe(&f, 1_000_001, None), ChangeDecision::None);
    }

    #[test]
    fn scene_epoch_change_rebases_and_old_scene_is_not_emitted() {
        let mut d = ChangeDetector::new(policy(NoiseFilter::Off));
        let a = solid(64,48,[20,20,20,255],1,0,7); d.rebase(&a);
        let changed_old = paint(a.clone(), 4,4,12,12,[240,10,10,255]);
        assert_eq!(d.observe(&changed_old, 50_000, None), ChangeDecision::Pending);
        // New epoch: completely different frame is the first baseline of epoch 8.
        let new_scene = solid(64,48,[120,120,120,255],2,60_000,8);
        assert_eq!(d.observe(&new_scene, 60_000, None), ChangeDecision::None);
        assert_eq!(d.epoch(), Some(8)); assert!(!d.has_pending());
        let next_static = ChangeFrame::new(64,48,new_scene.pixels.clone(),110_000,3,8);
        assert_eq!(d.observe(&next_static,110_000,None),ChangeDecision::None);
        let changed_new = paint(new_scene.clone(), 30, 20, 12, 12, [250, 240, 10, 255]);
        assert_eq!(d.observe(&changed_new,200_000,None), ChangeDecision::Pending);
        assert!(matches!(d.observe(&changed_new,350_000,None), ChangeDecision::Emit { reason: ChangeReason::Settled, .. }));
    }

    #[test]
    fn anchor_emits_even_when_pixels_are_static() {
        let p = ChangePolicy { settle_ms: 150, max_wait_ms: 600, cooldown_ms: 100, noise_filter: NoiseFilter::Standard };
        let mut d = ChangeDetector::new(p.clone()); let a = solid(64,48,[20,20,20,255],1,0,7);
        assert_eq!(d.anchor(None, 1_000), ChangeDecision::None, "no baseline/current frame: fail closed");
        d.rebase(&a);
        let dec = d.anchor(Some(&a), 1_000_000);
        assert!(matches!(dec, ChangeDecision::Emit { reason: ChangeReason::Anchor, settled: false, forced: true, .. }), "{dec:?}");
        assert_eq!(d.observe(&a, 1_010_000, None), ChangeDecision::None,"anchor on static pixels is exactly one round");
        // Anchor without a new frame uses the existing current-epoch baseline.
        assert!(matches!(d.anchor(None, 1_500_000), ChangeDecision::Emit { reason: ChangeReason::Anchor, forced: true, .. }));
        // Same static frame after anchor is still quiet.
        assert_eq!(d.observe(&a, 1_510_000, None), ChangeDecision::None);
    }

    #[test]
    fn thresholds_are_versioned_policy_not_contract_values() {
        assert_eq!(NoiseFilter::parse("standard"), Some(NoiseFilter::Standard));
        assert_eq!(NoiseFilter::parse("bogus"), None);
        assert!(ALGORITHM_VERSION >= 1);
        let st = thresholds(NoiseFilter::Standard); let sx = thresholds(NoiseFilter::Strict); let off = thresholds(NoiseFilter::Off);
        assert!(off.pixel_threshold < st.pixel_threshold && st.pixel_threshold < sx.pixel_threshold);
        assert!(off.min_changed_pixels < st.min_changed_pixels && st.min_changed_pixels < sx.min_changed_pixels);
    }

    #[test]
    fn diff_summary_handles_identical_subthreshold_and_cursor_clipped_spans() {
        let base = solid(48, 40, [30, 40, 50, 255], 1, 0, 1);
        let th = thresholds(NoiseFilter::Standard);
        let identical = diff_summary(&base, &base, th, None);
        assert!(!identical.significant);
        assert_eq!(identical.raw_changed, 0);
        assert!(identical.boxes.is_empty());

        // Sub-threshold noise only increments raw_changed without significance.
        let noisy = paint(base.clone(), 4, 4, 8, 8, [35, 45, 55, 255]);
        let sub = diff_summary(&base, &noisy, th, None);
        assert!(!sub.significant);
        assert_eq!(sub.raw_changed, 64);
        assert!(sub.boxes.is_empty());

        // Paint across the right edge of a cursor mask: left half masked, right half triggers.
        let masked_area = ChangeBox::new(10, 10, 12, 12);
        let split = paint(base.clone(), 16, 12, 12, 8, [220, 40, 50, 255]);
        let got = diff_summary(&base, &split, th, Some(masked_area));
        assert!(got.significant);
        assert_eq!(got.boxes, vec![ChangeBox::new(22, 12, 6, 8)]);
    }
}
