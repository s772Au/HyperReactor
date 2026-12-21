//! Pure state transitions for a trusted input adapter. No OS events are injected.
//! A separate stack is bound to each control. Higher priority has a smaller number.
use crate::{
    Kernel,
    tools::{Action, Job, Ticket},
};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Control {
    Key(u8),
    Button(Button),
    Pointer,
    Focus,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    Down(bool),
    Position(i32, i32),
    Window(u64),
}
impl Control {
    fn accepts(self, v: Value) -> bool {
        matches!(
            (self, v),
            (Self::Key(_) | Self::Button(_), Value::Down(_))
                | (Self::Pointer, Value::Position(..))
                | (Self::Focus, Value::Window(_))
        )
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change(pub Control, pub Value);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Invalid,
    Busy,
    ExternallyChanged,
}

struct Layer {
    ticket: Ticket,
    priority: u8,
    value: Value,
    restore: bool,
}
struct Stack {
    baseline: Value,
    layers: Vec<Layer>,
}
#[derive(Default)]
pub struct Inputs {
    controls: HashMap<Control, Stack>,
}

impl Inputs {
    /// For adapters that may start later than scheduler dispatch.
    pub fn begin_at(
        &mut self,
        k: &Kernel,
        job: &Job,
        observed: Value,
        now: u64,
    ) -> Result<Option<Change>, Refused> {
        if !k.valid_job_at(job.ticket, now) {
            return Err(Refused::Invalid);
        }
        self.begin(k, job, observed)
    }
    /// Apply in the same serialized section as device I/O. A device error or user
    /// event must invalidate the corresponding control via external_change.
    pub fn begin(
        &mut self,
        k: &Kernel,
        job: &Job,
        observed: Value,
    ) -> Result<Option<Change>, Refused> {
        // Pressing and releasing a key or a button occupy the same control.
        let (control, value, restore) = match job.action {
            Action::HoldKey { code } => (Control::Key(code), Value::Down(true), true),
            Action::KeyUp { code } => (Control::Key(code), Value::Down(false), false),
            Action::Press { code } => (Control::Key(code), Value::Down(false), false),
            Action::HoldButton { button } => (Control::Button(button), Value::Down(true), true),
            Action::ButtonUp { button } => (Control::Button(button), Value::Down(false), false),
            Action::Move { x, y, restore } => (Control::Pointer, Value::Position(x, y), restore),
            Action::Hover { x, y } => (Control::Pointer, Value::Position(x, y), false),
            // A wheel event leaves the pointer where it is.
            Action::Scroll { .. } | Action::ScrollAt { .. } => (Control::Pointer, observed, false),
            Action::Focus { window, restore } => (Control::Focus, Value::Window(window), restore),
            _ => return Err(Refused::Invalid),
        };
        self.push(k, job, control, value, restore, observed)
    }
    /// A drag holds two controls at once: the left button and the pointer. The
    /// pointer must still be at the drag origin when the job starts.
    pub fn begin_drag(
        &mut self,
        k: &Kernel,
        job: &Job,
        button: Value,
        pointer: Value,
    ) -> Result<[Option<Change>; 2], Refused> {
        let Action::Drag {
            from_x,
            from_y,
            to_x,
            to_y,
        } = job.action
        else {
            return Err(Refused::Invalid);
        };
        if pointer != Value::Position(from_x, from_y) {
            return Err(Refused::ExternallyChanged);
        }
        // A drag takes two controls. Check both before touching either, so a
        // refusal on the second can never leave the first one pressed in this
        // state machine (the device would be holding a button nobody owns).
        let target = Value::Position(to_x, to_y);
        let button_control = Control::Button(Button::Left);
        let pointer_control = Control::Pointer;
        self.check_push(k, job, button_control, button)?;
        self.check_push(k, job, pointer_control, pointer)?;
        let pressed = self.push(k, job, button_control, Value::Down(true), true, button)?;
        let moved = self.push(k, job, pointer_control, target, false, pointer)?;
        Ok([pressed, moved])
    }
    /// Whether `push` would accept this layer, without changing anything.
    fn check_push(
        &self,
        k: &Kernel,
        job: &Job,
        control: Control,
        observed: Value,
    ) -> Result<(), Refused> {
        if !k.valid_job(job.ticket) || !control.accepts(observed) {
            return Err(Refused::Invalid);
        }
        if let Some(stack) = self.controls.get(&control)
            && let Some(top) = stack.layers.last()
        {
            if top.value != observed {
                return Err(Refused::ExternallyChanged);
            }
            if top.priority <= job.priority || stack.layers.iter().any(|l| l.ticket == job.ticket) {
                return Err(Refused::Busy);
            }
        }
        Ok(())
    }
    fn push(
        &mut self,
        k: &Kernel,
        job: &Job,
        control: Control,
        value: Value,
        restore: bool,
        observed: Value,
    ) -> Result<Option<Change>, Refused> {
        if !k.valid_job(job.ticket) || !control.accepts(observed) {
            return Err(Refused::Invalid);
        }
        let stack = self.controls.entry(control).or_insert_with(|| Stack {
            baseline: observed,
            layers: Vec::new(),
        });
        if let Some(top) = stack.layers.last() {
            if top.value != observed {
                self.controls.remove(&control);
                return Err(Refused::ExternallyChanged);
            }
            if top.priority <= job.priority || stack.layers.iter().any(|l| l.ticket == job.ticket) {
                return Err(Refused::Busy);
            }
        }
        stack.layers.push(Layer {
            ticket: job.ticket,
            priority: job.priority,
            value,
            restore,
        });
        Ok((value != observed).then_some(Change(control, value)))
    }

    pub fn external_change(&mut self, control: Control) {
        self.controls.remove(&control);
    }

    /// Pass the successfully completing ticket before job_done. Pass None on revocation or abort.
    /// Never replay a revoked or externally superseded input.
    pub fn reconcile(
        &mut self,
        k: &Kernel,
        finished: Option<Ticket>,
        mut read: impl FnMut(Control) -> Value,
    ) -> Vec<Change> {
        let mut changes = Vec::new();
        self.controls.retain(|&control, s| {
            let top = s.layers.last().unwrap();
            let (ticket, value, restore) = (top.ticket, top.value, top.restore);
            s.layers.retain(|l| {
                Some(l.ticket) != finished
                    && k.live_job(l.ticket)
                    && !(finished == Some(ticket) && k.replaces_layer(ticket, l.ticket))
            });
            if s.layers.last().is_some_and(|l| l.ticket == ticket) {
                return true;
            }
            if !restore || read(control) != value {
                return false;
            }
            let target = s.layers.last().map_or(s.baseline, |l| l.value);
            if value != target {
                changes.push(Change(control, target));
            }
            !s.layers.is_empty()
        });
        changes
    }
}
