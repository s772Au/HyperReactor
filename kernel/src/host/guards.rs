//! Formal host wiring for declarative `validity.guards`.
//!
//! `prompt::guard_bindings` expands the configured entries (including `*`)
//! into the complete ordered list a source must satisfy for each action method.
//! This module turns that list into one serialized, side-effect-free check per
//! method and installs it into the kernel's guarded dispatch path. The kernel
//! still knows the declarations themselves, so a missing, stale or
//! under-authorized installation is a veto rather than an unguarded submit.
//!
//! Builtin guards read the host's last observed scene/candidate snapshot and a
//! baseline captured when the declaration became effective. Program guards are
//! synchronous in-process Rust entries (`Body::Guard`) looked up by the
//! declared `P<id>.<function>` revision. They see only the already reserved
//! final action and return a verdict; they cannot submit or replace it.

use super::{
    Host,
    program::{Body, ProgramRegistry, tools::CandidateSnapshot},
};
use crate::{
    Handle, Rights,
    contract::config::{GuardKind, GuardSpec},
    entries::Builtin,
    host::scene::SceneState,
    tools::{Action, GuardCallback, GuardFn, GuardVerdict, Permit},
};
use serde_json::Value;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Clone, Copy, Debug)]
struct WindowBaseline {
    generation: u64,
    epoch: u64,
    foreground: bool,
    visible: bool,
}

/// Age limit for the published candidate snapshot an object-target guard may
/// rely on when the deployment did not configure a stricter
/// `device.scene_max_age_us`. It matches the any-tool's default resolution age.
const CANDIDATE_SNAPSHOT_MAX_AGE_US: u64 = 2_000_000;

struct GuardLive {
    scene: SceneState,
    candidates: Option<CandidateSnapshot>,
    /// Host time of the last guard snapshot refresh.
    now: u64,
    /// Effective age limit for candidate evidence in `target_visible`.
    candidate_max_age_us: u64,
    windows: HashMap<Handle, WindowBaseline>,
    bindings: HashMap<Handle, Vec<(Builtin, GuardSpec)>>,
}

/// Shared last-observation snapshot for guard callbacks. The host updates it
/// on its own thread before dispatch; callbacks only take a short read lock.
pub(super) struct GuardRuntime {
    live: Mutex<GuardLive>,
}

impl GuardRuntime {
    pub(super) fn new() -> Self {
        Self {
            live: Mutex::new(GuardLive {
                scene: SceneState::new(),
                candidates: None,
                now: 0,
                candidate_max_age_us: CANDIDATE_SNAPSHOT_MAX_AGE_US,
                windows: HashMap::new(),
                bindings: HashMap::new(),
            }),
        }
    }
    fn lock(&self) -> MutexGuard<'_, GuardLive> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct PlannedGuard {
    label: String,
    kind: GuardKindPlan,
}
enum GuardKindPlan {
    Builtin(GuardSpec),
    Program(GuardFn),
    Refused(String),
}

impl Host {
    /// Refresh the shared guard snapshot and install every effective
    /// declaration set that is not already installed in the kernel. Called at
    /// registration and immediately before every device dispatch, after the
    /// step's config events and policy changes have been applied.
    pub(crate) fn sync_guards(&mut self, now: u64) {
        let kernel = self.harness.kernel();
        let has_guards = kernel.scheduler_slots().iter().any(|&slot_idx| {
            let Some(slot) = kernel.slots.get(slot_idx) else {
                return false;
            };
            if slot.state == crate::State::Vacant || slot.config.is_none() {
                return false;
            }
            let h = Handle {
                kernel: kernel.id,
                slot: slot_idx,
                generation: slot.generation,
            };
            !kernel.guard_bindings(h).is_empty() || !kernel.declared_guards_current(h)
        });
        if !has_guards {
            let mut live = self.guard_runtime.lock();
            if !live.bindings.is_empty() || !live.windows.is_empty() || live.candidates.is_some() {
                live.bindings.clear();
                live.windows.clear();
                live.candidates = None;
                live.now = now;
            }
            return;
        }
        let handles = self.live_handles();
        let scene = self.scene.clone();
        let candidates = self.tools.candidates();
        // A configured scene freshness bound may tighten candidate evidence;
        // with the default 0 the conservative two-second guard bound applies.
        let candidate_max_age_us = match self.config.device.scene_max_age_us {
            0 => CANDIDATE_SNAPSHOT_MAX_AGE_US,
            limit => limit.min(CANDIDATE_SNAPSHOT_MAX_AGE_US),
        };
        {
            let kernel = self.harness.kernel();
            let mut live = self.guard_runtime.lock();
            live.scene = scene;
            live.candidates = candidates;
            live.now = now;
            live.candidate_max_age_us = candidate_max_age_us;
            live.windows.retain(|h, _| handles.contains(h));
            live.bindings.retain(|h, _| handles.contains(h));
            for h in &handles {
                let specs = kernel.guard_bindings(*h);
                match live.bindings.get_mut(h) {
                    Some(existing) if existing.as_slice() == specs => {}
                    Some(existing) => {
                        existing.clear();
                        existing.extend_from_slice(specs);
                        // A different declaration list starts a new unchanged-
                        // window baseline. Pause/resume and unrelated edits keep
                        // the original baseline because their guard list is equal.
                        live.windows.remove(h);
                    }
                    None => {
                        live.bindings.insert(*h, specs.to_vec());
                        live.windows.remove(h);
                    }
                }
                let wants_window = specs.iter().any(|(_, spec)| {
                    spec.kind == GuardKind::Builtin
                        && spec.params.get("foreground_window").and_then(Value::as_str)
                            == Some("unchanged")
                });
                if wants_window {
                    if !live.windows.contains_key(h) && live.scene.observed {
                        let baseline = WindowBaseline {
                            generation: live.scene.generation,
                            epoch: live.scene.epoch,
                            foreground: live.scene.foreground,
                            visible: live.scene.visible,
                        };
                        live.windows.insert(*h, baseline);
                    }
                } else {
                    live.windows.remove(h);
                }
            }
        }
        for h in handles {
            if self.harness.kernel().declared_guards_current(h) {
                continue;
            }
            let Some(rights) = self.harness.kernel().rights(h) else {
                continue;
            };
            let groups = build_groups(
                self.harness.kernel().guard_bindings(h),
                &self.programs,
                rights,
                self.guard_runtime.clone(),
                h,
            );
            // A false answer (e.g. a declaration list changed while a round
            // was in flight) leaves the kernel's current-binding check false,
            // so dispatch fails closed until the slot drains and retries.
            let _ = self.harness.kernel_mut().install_declared_guards(h, groups);
        }
    }
}

fn build_groups(
    bindings: &[(Builtin, GuardSpec)],
    programs: &ProgramRegistry,
    rights: Rights,
    runtime: Arc<GuardRuntime>,
    handle: Handle,
) -> Vec<(Builtin, Vec<GuardSpec>, GuardCallback)> {
    let mut out = Vec::new();
    for method in Builtin::ALL {
        let specs: Vec<GuardSpec> = bindings
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, spec)| spec.clone())
            .collect();
        if specs.is_empty() {
            continue;
        }
        let plans: Vec<PlannedGuard> = specs
            .iter()
            .map(|spec| plan_guard(spec, programs, rights))
            .collect();
        let runtime = runtime.clone();
        let callback: GuardCallback = Arc::new(move |action: &Action, permit: Permit<'_>| {
            let live = runtime.lock();
            for plan in &plans {
                let verdict = match &plan.kind {
                    GuardKindPlan::Builtin(spec) => builtin_verdict(spec, action, &live, handle),
                    GuardKindPlan::Program(function) => {
                        match catch_unwind(AssertUnwindSafe(|| function(action))) {
                            Ok(GuardVerdict::Allow) => GuardVerdict::Allow,
                            Ok(GuardVerdict::Deny(reason)) => GuardVerdict::Deny(reason),
                            Ok(GuardVerdict::TimedOut(reason)) => GuardVerdict::TimedOut(reason),
                            Err(_) => GuardVerdict::Deny(
                                "the guard program panicked while evaluating the action".to_owned(),
                            ),
                        }
                    }
                    GuardKindPlan::Refused(reason) => GuardVerdict::Deny(reason.clone()),
                };
                match verdict {
                    GuardVerdict::Allow => {}
                    GuardVerdict::Deny(reason) => {
                        let detail = if reason.trim().is_empty() {
                            "denied by the guard".to_owned()
                        } else {
                            reason
                        };
                        permit.reject(format!("{}: {detail}", plan.label));
                        return;
                    }
                    GuardVerdict::TimedOut(reason) => {
                        let detail = if reason.trim().is_empty() {
                            "the guard did not answer in time".to_owned()
                        } else {
                            format!("timed out: {reason}")
                        };
                        permit.reject(format!("{}: {detail}", plan.label));
                        return;
                    }
                }
            }
            // Every matching declaration held. Only now may the reserved
            // action enter the adapter in the same serialized kernel step.
            permit.submit();
        });
        out.push((*method, specs, callback));
    }
    out
}

fn plan_guard(spec: &GuardSpec, programs: &ProgramRegistry, rights: Rights) -> PlannedGuard {
    match spec.kind {
        GuardKind::Builtin => {
            let label = match (
                spec.params.contains_key("foreground_window"),
                spec.params.contains_key("target_visible"),
            ) {
                (true, true) => "builtin guard foreground_window=unchanged+target_visible=true",
                (true, false) => "builtin guard foreground_window=unchanged",
                (false, true) => "builtin guard target_visible=true",
                (false, false) => "builtin guard (invalid parameters)",
            }
            .to_owned();
            PlannedGuard {
                label,
                kind: GuardKindPlan::Builtin(spec.clone()),
            }
        }
        GuardKind::Program => {
            let reference = spec
                .params
                .get("program")
                .and_then(Value::as_str)
                .unwrap_or("<missing>");
            let label = format!("program guard `{reference}`");
            let refused = |reason: String| PlannedGuard {
                label: label.clone(),
                kind: GuardKindPlan::Refused(reason),
            };
            if spec.params.len() != 1 {
                return refused(
                    "invalid guard parameters: program guards take exactly `program`".to_owned(),
                );
            }
            let Some(reference) = spec.params.get("program").and_then(Value::as_str) else {
                return refused("invalid guard parameters: `program` must be a string".to_owned());
            };
            let Some((id, function)) = parse_reference(reference) else {
                return refused(format!(
                    "invalid guard program reference `{reference}`: expected `P<revision>.<function>`"
                ));
            };
            let Some(program) = programs.get(id) else {
                return refused(format!(
                    "guard program P{id} (revision {id}) is not installed in this host"
                ));
            };
            let Some(entry) = program.entries.iter().find(|entry| entry.name == function) else {
                return refused(format!(
                    "guard program P{id} has no action entry `{function}`"
                ));
            };
            if !program.limits.rights.contains(rights) || !entry.rights.contains(rights) {
                return refused(format!(
                    "the source is not authorized to run guard entry P{id}.{function}: its held rights are not covered by the program and entry permissions"
                ));
            }
            match &entry.body {
                Body::Guard(function) => PlannedGuard {
                    label,
                    kind: GuardKindPlan::Program(Arc::clone(function)),
                },
                Body::Thread(_) | Body::Host(_) => refused(format!(
                    "entry P{id}.{function} is not a synchronous local Rust guard program"
                )),
            }
        }
    }
}

fn parse_reference(reference: &str) -> Option<(u64, &str)> {
    let (program, function) = reference.split_once('.')?;
    if function.is_empty()
        || !function
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return None;
    }
    // Canonical form only: an uppercase `P`, a non-empty decimal revision
    // number, one dot, then the function name. Bare `17.allow` and `P.allow`
    // are not aliases; they are refused by the final guard as invalid refs.
    let digits = program.strip_prefix('P')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, function))
}

fn builtin_verdict(
    spec: &GuardSpec,
    action: &Action,
    live: &GuardLive,
    handle: Handle,
) -> GuardVerdict {
    if spec.params.is_empty() {
        return GuardVerdict::Deny(
            "invalid guard parameters: a builtin guard names a condition".to_owned(),
        );
    }
    let mut checked = false;
    for (key, value) in &spec.params {
        let result = match (key.as_str(), value) {
            ("foreground_window", Value::String(text)) if text == "unchanged" => {
                checked = true;
                foreground_unchanged(live, handle)
            }
            ("foreground_window", _) => {
                return GuardVerdict::Deny(format!(
                    "invalid guard parameters: foreground_window expects `unchanged`, got {value}"
                ));
            }
            ("target_visible", Value::Bool(true)) => {
                checked = true;
                target_visible(action, live)
            }
            ("target_visible", _) => {
                return GuardVerdict::Deny(format!(
                    "invalid guard parameters: target_visible expects `true`, got {value}"
                ));
            }
            (unknown, _) => {
                return GuardVerdict::Deny(format!(
                    "invalid guard parameters: unknown builtin condition `{unknown}`"
                ));
            }
        };
        if let Err(reason) = result {
            return GuardVerdict::Deny(reason);
        }
    }
    if !checked {
        return GuardVerdict::Deny("invalid guard parameters: no builtin condition".to_owned());
    }
    GuardVerdict::Allow
}

fn foreground_unchanged(live: &GuardLive, handle: Handle) -> Result<(), String> {
    let scene = &live.scene;
    if !scene.observed {
        return Err("the foreground window has not been observed".to_owned());
    }
    if !scene.foreground || !scene.visible {
        return Err("there is no visible foreground window".to_owned());
    }
    let Some(base) = live.windows.get(&handle) else {
        return Err("no baseline exists for the foreground window".to_owned());
    };
    if !base.foreground || !base.visible {
        return Err("the guard was established without a visible foreground window".to_owned());
    }
    if base.generation != scene.generation || base.epoch != scene.epoch {
        return Err(format!(
            "the foreground window changed (baseline generation {}, epoch {}; current generation {}, epoch {})",
            base.generation, base.epoch, scene.generation, scene.epoch
        ));
    }
    Ok(())
}

fn visible_window(live: &GuardLive) -> Result<(i64, i64, i64, i64), String> {
    let scene = &live.scene;
    if !scene.observed {
        return Err("the target scene has not been observed".to_owned());
    }
    if !scene.foreground || !scene.visible {
        return Err("the target window is not visible in the foreground".to_owned());
    }
    let Some(viewport) = scene.viewport_roi() else {
        return Err("the visible viewport is unknown".to_owned());
    };
    let (x, y) = viewport
        .desktop(0, 0)
        .ok_or_else(|| "the viewport origin is invalid".to_owned())?;
    let (w, h) = viewport.dimensions();
    Ok((i64::from(x), i64::from(y), i64::from(w), i64::from(h)))
}

fn inside(viewport: (i64, i64, i64, i64), x: i32, y: i32) -> bool {
    let (vx, vy, vw, vh) = viewport;
    let x = i64::from(x);
    let y = i64::from(y);
    x >= vx && y >= vy && x < vx.saturating_add(vw) && y < vy.saturating_add(vh)
}

fn target_visible(action: &Action, live: &GuardLive) -> Result<(), String> {
    let viewport = visible_window(live)?;
    let point = |x: i32, y: i32| -> Result<(), String> {
        if inside(viewport, x, y) {
            Ok(())
        } else {
            Err(format!(
                "the action target ({x}, {y}) is outside the visible viewport"
            ))
        }
    };
    match action {
        Action::Click { x, y }
        | Action::DblClick { x, y }
        | Action::Move { x, y, .. }
        | Action::Hover { x, y }
        | Action::FillAt { x, y, .. }
        | Action::ScrollAt { x, y, .. } => point(*x, *y),
        Action::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
        } => {
            point(*from_x, *from_y)?;
            point(*to_x, *to_y)
        }
        Action::ClickObject { object }
        | Action::DblClickObject { object }
        | Action::FillObject { object, .. }
        | Action::HoverObject { object }
        | Action::ScrollObject { object, .. }
        | Action::DragObject { object, .. } => {
            let live_epoch = live.scene.epoch;
            let Some(snapshot) = &live.candidates else {
                return Err(format!(
                    "no current candidate snapshot proves object {object} visible"
                ));
            };
            // Scene generation and object generation are independent axes:
            // the snapshot must belong to this scene epoch, while
            // `member.id.generation` is the object's own generation and is
            // deliberately not compared with the epoch number. The published
            // snapshot is the current candidate list for that scene.
            if snapshot.scene.epoch != live_epoch {
                return Err(format!(
                    "the candidate snapshot belongs to scene epoch {}, not the visible epoch {live_epoch}",
                    snapshot.scene.epoch
                ));
            }
            let Some(age) = live.now.checked_sub(snapshot.captured_us) else {
                return Err(format!(
                    "the candidate snapshot timestamp {} is in the future of host time {}; visibility is not evidence",
                    snapshot.captured_us, live.now
                ));
            };
            if age > live.candidate_max_age_us {
                return Err(format!(
                    "the candidate snapshot is too old to prove object {object} visible: age {age}us exceeds the {}us limit",
                    live.candidate_max_age_us
                ));
            }
            let visible = snapshot.members.iter().any(|member| {
                member.id.object == *object && member.visible && {
                    let (w, h) = member.bounds.dimensions();
                    member
                        .bounds
                        .desktop(w / 2, h / 2)
                        .is_some_and(|(x, y)| inside(viewport, x, y))
                }
            });
            if visible {
                if let Action::DragObject { to_x, to_y, .. } = action {
                    point(*to_x, *to_y)?;
                }
                Ok(())
            } else {
                Err(format!(
                    "object {object} is not a visible target in the current candidate snapshot"
                ))
            }
        }
        Action::Focus { window, .. } => Err(format!(
            "target visibility for window {window} cannot be established from the viewport observation"
        )),
        Action::VirtualClick { window, .. } => Err(format!(
            "target visibility for virtual window {window} cannot be established from the viewport observation"
        )),
        // Outputs, keyboard and relative actions have no point/object target.
        // The visible foreground window is still required above, so a hidden
        // or unobserved scene vetoes them too rather than silently skipping.
        Action::HoldKey { .. }
        | Action::HoldButton { .. }
        | Action::Type { .. }
        | Action::Speak { .. }
        | Action::Display { .. }
        | Action::Announce { .. }
        | Action::Capture
        | Action::Press { .. }
        | Action::KeyUp { .. }
        | Action::ButtonUp { .. }
        | Action::Scroll { .. } => Ok(()),
    }
}
