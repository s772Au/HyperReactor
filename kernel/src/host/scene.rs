//! Scene state the host keeps from adapter `scene` replies and `event` messages.
//!
//! The host never reads a page. Everything it knows about "where we are" comes
//! from the device adapter (`docs/ADAPTER-PROTOCOL.md` section 3) and is turned
//! into the two shapes the rest of the host needs: the security engine's
//! [`security::SceneState`] at the commit point and the physical-pixel
//! geometry the frame timeline matches feeds against.
//!
//! Every observation carries the scene generation it was taken in. An
//! observation taken under an older generation is invalid: the host drops
//! prepared inputs and candidate lists when [`SceneState::generation`] moves.
use crate::{adapter, roi::Roi, security};

/// Viewport as the adapter reports it: CSS pixels plus the device pixel ratio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub w: u32,
    pub h: u32,
    pub dpr: f64,
}

/// What the host currently believes about the scene.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SceneState {
    pub url: Option<String>,
    pub title: Option<String>,
    pub foreground: bool,
    pub visible: bool,
    pub viewport: Option<Viewport>,
    /// Scene generation the adapter reported. `act.epoch` must equal it.
    pub epoch: u64,
    /// Changes on every observable change, DOM mutations included.
    pub revision: u64,
    /// How the current scene came to be, relative to the previous observation.
    pub navigation: security::Navigation,
    /// A modal dialog, permission prompt or popup covering the scene.
    pub dialog: Option<security::Dialog>,
    /// Host monotonic microseconds of the last observation.
    pub observed_us: u64,
    /// Whether any observation was ever made. An unobserved scene is not
    /// usable: it is neither foreground nor visible and has no URL.
    pub observed: bool,
    /// Bumped whenever the scene identity changes. Everything the host
    /// prepared under an older generation is invalid.
    pub generation: u64,
}

impl SceneState {
    /// An unobserved scene. Nothing is known, so nothing is trusted.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold in a `scene` reply. Returns true when the identity (epoch) moved,
    /// which invalidates everything the host prepared against the old scene.
    pub fn observe(&mut self, info: &adapter::SceneInfo, now_us: u64) -> bool {
        let identity = !self.observed
            || self.epoch != info.epoch
            || self.url.as_deref() != Some(info.url.as_str())
            || self.foreground != info.foreground
            || self.visible != info.visible
            || self.viewport != Some(viewport_of(info));
        self.url = Some(info.url.clone());
        self.title = Some(info.title.clone());
        self.foreground = info.foreground;
        self.visible = info.visible;
        self.viewport = Some(viewport_of(info));
        self.epoch = info.epoch;
        self.revision = info.revision;
        self.observed = true;
        self.observed_us = now_us;
        // A fresh `scene` reply is the adapter's own statement of how the
        // scene came to be; an earlier navigation record does not survive it.
        self.navigation = security::Navigation::None;
        if identity {
            self.generation = self.generation.saturating_add(1);
        }
        identity
    }

    /// Fold in an unsolicited `event`. Returns true when the identity moved.
    /// The adapter reports the new epoch and revision with every event, so the
    /// host does not need a round trip to learn that the scene changed.
    pub fn observe_event(&mut self, event: &adapter::Event, now_us: u64) -> bool {
        let mut identity = false;
        if let Some(epoch) = event.epoch
            && epoch != self.epoch
        {
            self.epoch = epoch;
            identity = true;
        }
        if let Some(revision) = event.revision {
            self.revision = revision;
        }
        match event.kind {
            adapter::EventKind::Scene => {
                if let Some(url) = event.data.get("url").and_then(|v| v.as_str())
                    && self.url.as_deref() != Some(url)
                {
                    self.url = Some(url.to_owned());
                    identity = true;
                }
                if let Some(title) = event.data.get("title").and_then(|v| v.as_str()) {
                    self.title = Some(title.to_owned());
                }
                if let Some(foreground) = event.data.get("foreground").and_then(|v| v.as_bool())
                    && self.foreground != foreground
                {
                    self.foreground = foreground;
                    identity = true;
                }
                if let Some(visible) = event.data.get("visible").and_then(|v| v.as_bool())
                    && self.visible != visible
                {
                    self.visible = visible;
                    identity = true;
                }
                // The scene event carries the full viewport including the
                // device pixel ratio. A DPR change starts a new epoch; the host
                // must adopt the new ratio so candidate boxes published after
                // it are scaled by the ratio they were actually listed at.
                if let Some(viewport) = event.data.get("viewport").and_then(|v| v.as_object())
                    && let (Some(w), Some(h), Some(dpr)) = (
                        viewport.get("w").and_then(|v| v.as_u64()).and_then(|v| u32::try_from(v).ok()),
                        viewport.get("h").and_then(|v| v.as_u64()).and_then(|v| u32::try_from(v).ok()),
                        viewport.get("dpr").and_then(|v| v.as_f64()),
                    )
                {
                    let viewport = Viewport { w, h, dpr };
                    if self.viewport != Some(viewport) {
                        self.viewport = Some(viewport);
                        identity = true;
                    }
                }
            }
            adapter::EventKind::Navigation => {
                self.navigation = navigation_of(&event.data);
                identity = true;
            }
            adapter::EventKind::Dialog => {
                self.dialog = Some(dialog_of(&event.data));
            }
            adapter::EventKind::UserInput
            | adapter::EventKind::Console
            | adapter::EventKind::Other(_) => {}
        }
        self.observed_us = now_us;
        if identity {
            self.generation = self.generation.saturating_add(1);
        }
        identity
    }

    /// The scene as the security engine reads it. An unobserved scene is
    /// reported as such: no URL, not foreground, not visible.
    pub fn security(&self) -> security::SceneState {
        security::SceneState {
            url: self.url.clone(),
            title: self.title.clone(),
            foreground: self.foreground,
            visible: self.visible,
            viewport: self.viewport.map(|v| security::Viewport {
                width: v.w,
                height: v.h,
            }),
            epoch: self.epoch,
            revision: self.revision,
            navigation: self.navigation,
            dialog: self.dialog.clone(),
        }
    }

    /// Device pixel ratio, or 1.0 when the adapter reported nothing usable.
    pub fn dpr(&self) -> f64 {
        self.viewport
            .map(|v| v.dpr)
            .filter(|dpr| dpr.is_finite() && *dpr >= 1.0)
            .unwrap_or(1.0)
    }

    /// The viewport as a physical-pixel rectangle, for `Timeline::set_viewport`.
    pub fn viewport_roi(&self) -> Option<Roi> {
        let viewport = self.viewport?;
        let dpr = self.dpr();
        let w = scale(viewport.w, dpr)?;
        let h = scale(viewport.h, dpr)?;
        Roi::new(0, 0, w, h)
    }

    /// A physical-pixel rectangle as the adapter's CSS-pixel `Rect`.
    pub fn css_rect(&self, roi: Roi) -> Option<adapter::Rect> {
        css_rect_of(roi, self.dpr())
    }

    /// Whether an observation is recent enough to plan an effect against.
    pub fn fresh(&self, now_us: u64, max_age_us: u64) -> bool {
        self.observed && now_us.saturating_sub(self.observed_us) <= max_age_us
    }
}

/// A physical-pixel rectangle as the adapter's CSS-pixel `Rect` at a device
/// pixel ratio. The rectangle is rounded to whole CSS pixels, which is all the
/// adapter takes (`docs/ADAPTER-PROTOCOL.md` section 4).
pub(crate) fn css_rect_of(roi: Roi, dpr: f64) -> Option<adapter::Rect> {
    if !dpr.is_finite() || dpr <= 0.0 {
        return None;
    }
    let (w, h) = roi.dimensions();
    let (x, y) = roi.desktop(0, 0)?;
    Some(adapter::Rect {
        x: signed(unscale_i32(x, dpr)?),
        y: signed(unscale_i32(y, dpr)?),
        width: unscale(w, dpr)?,
        height: unscale(h, dpr)?,
    })
}

fn viewport_of(info: &adapter::SceneInfo) -> Viewport {
    Viewport {
        w: info.viewport.w,
        h: info.viewport.h,
        dpr: info.viewport.dpr,
    }
}

fn navigation_of(data: &serde_json::Value) -> security::Navigation {
    match data.get("cause").and_then(|v| v.as_str()) {
        Some("user") | Some("user_initiated") => security::Navigation::UserInitiated,
        Some("script") | Some("script_initiated") => security::Navigation::ScriptInitiated,
        Some("redirect") => security::Navigation::Redirect {
            hops: data
                .get("hops")
                .and_then(|v| v.as_u64())
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(1),
        },
        Some("popup") => security::Navigation::Popup,
        _ => security::Navigation::Unknown,
    }
}

fn dialog_of(data: &serde_json::Value) -> security::Dialog {
    let kind = match data.get("dialog").and_then(|v| v.as_str()) {
        Some("alert") => security::DialogKind::Alert,
        Some("confirm") => security::DialogKind::Confirm,
        Some("prompt") => security::DialogKind::Prompt,
        Some("beforeunload") => security::DialogKind::BeforeUnload,
        Some("filechooser") => security::DialogKind::FileChooser,
        Some("permission") => security::DialogKind::Permission,
        Some("popup") => security::DialogKind::Popup,
        _ => security::DialogKind::Other,
    };
    security::Dialog {
        kind,
        message: data
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
    }
}

fn scale(value: u32, dpr: f64) -> Option<u32> {
    let scaled = (f64::from(value) * dpr).round();
    (scaled.is_finite() && scaled >= 1.0 && scaled <= f64::from(u32::MAX)).then_some(scaled as u32)
}

/// A physical-pixel length as whole CSS pixels.
fn unscale(value: u32, dpr: f64) -> Option<u32> {
    let scaled = (f64::from(value) / dpr).round();
    (scaled.is_finite() && scaled >= 1.0 && scaled <= f64::from(u32::MAX)).then_some(scaled as u32)
}

/// A physical-pixel offset as whole CSS pixels.
fn unscale_i32(value: i32, dpr: f64) -> Option<i64> {
    let scaled = (f64::from(value) / dpr).round();
    (scaled.is_finite() && scaled >= f64::from(i32::MIN) && scaled <= f64::from(i32::MAX))
        .then_some(scaled as i64)
}

fn signed(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(if value < 0 { i32::MIN } else { i32::MAX })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(epoch: u64, revision: u64) -> adapter::SceneInfo {
        adapter::SceneInfo {
            url: "https://example.com/a".to_owned(),
            title: "Example".to_owned(),
            foreground: true,
            visible: true,
            viewport: adapter::Viewport {
                w: 800,
                h: 600,
                dpr: 2.0,
            },
            epoch,
            revision,
        }
    }

    #[test]
    fn a_new_epoch_moves_the_generation_and_keeps_the_geometry() {
        let mut scene = SceneState::new();
        assert!(!scene.observed);
        assert!(scene.observe(&info(1, 1), 10));
        assert_eq!(scene.generation, 1);
        assert!(!scene.observe(&info(1, 2), 20), "a revision is not an identity");
        assert_eq!(scene.generation, 1);
        assert_eq!(scene.viewport_roi(), Roi::new(0, 0, 1600, 1200));
        assert!(scene.observe(&info(2, 3), 30));
        assert_eq!(scene.generation, 2);
    }

    #[test]
    fn events_move_the_epoch_without_a_round_trip() {
        let mut scene = SceneState::new();
        scene.observe(&info(4, 9), 10);
        let event = adapter::Event {
            kind: adapter::EventKind::Navigation,
            epoch: Some(5),
            revision: Some(10),
            data: serde_json::json!({"type": "event", "kind": "navigation", "cause": "script"}),
        };
        assert!(scene.observe_event(&event, 11));
        assert_eq!(scene.epoch, 5);
        assert_eq!(scene.navigation, security::Navigation::ScriptInitiated);
        let dialog = adapter::Event {
            kind: adapter::EventKind::Dialog,
            epoch: Some(5),
            revision: Some(11),
            data: serde_json::json!({"type": "event", "kind": "dialog", "dialog": "confirm", "message": "sure?"}),
        };
        assert!(!scene.observe_event(&dialog, 12));
        assert_eq!(scene.security().dialog.unwrap().kind, security::DialogKind::Confirm);
    }

    #[test]
    fn an_unobserved_scene_is_neither_foreground_nor_visible() {
        let scene = SceneState::new();
        let security = scene.security();
        assert!(security.url.is_none() && !security.foreground && !security.visible);
    }

    #[test]
    fn a_physical_rectangle_becomes_the_css_rectangle_the_adapter_takes() {
        // The viewport is 800x600 CSS pixels at every ratio; the physical
        // rectangle is the viewport itself and a region inside it.
        for (dpr, viewport, region, expected) in [
            (
                1.0,
                Roi::new(0, 0, 800, 600).expect("a viewport"),
                Roi::new(100, 50, 200, 100).expect("a region"),
                adapter::Rect { x: 100, y: 50, width: 200, height: 100 },
            ),
            (
                1.5,
                Roi::new(0, 0, 1200, 900).expect("a viewport"),
                Roi::new(150, 75, 300, 150).expect("a region"),
                adapter::Rect { x: 100, y: 50, width: 200, height: 100 },
            ),
            (
                2.0,
                Roi::new(0, 0, 1600, 1200).expect("a viewport"),
                Roi::new(200, 100, 400, 200).expect("a region"),
                adapter::Rect { x: 100, y: 50, width: 200, height: 100 },
            ),
        ] {
            let mut info = info(1, 1);
            info.viewport.dpr = dpr;
            let mut scene = SceneState::new();
            assert!(scene.observe(&info, 10));
            assert_eq!(scene.viewport_roi(), Some(viewport), "dpr {dpr}");
            assert_eq!(scene.css_rect(viewport), Some(adapter::Rect { x: 0, y: 0, width: 800, height: 600 }), "dpr {dpr}");
            assert_eq!(scene.css_rect(region), Some(expected), "dpr {dpr}");
        }
    }

    #[test]
    fn a_physical_rectangle_that_is_not_whole_css_pixels_is_rounded() {
        // 15 physical pixels at dpr 2 are 7.5 CSS pixels: eight, never
        // sixteen.
        assert_eq!(
            css_rect_of(Roi::new(1, 1, 15, 15).expect("a region"), 2.0),
            Some(adapter::Rect { x: 1, y: 1, width: 8, height: 8 })
        );
        // An unusable ratio has no CSS rectangle.
        assert_eq!(css_rect_of(Roi::new(0, 0, 10, 10).expect("a region"), 0.0), None);
        assert_eq!(css_rect_of(Roi::new(0, 0, 10, 10).expect("a region"), f64::NAN), None);
    }
}
