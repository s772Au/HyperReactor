//! Named program entries. Resolve names once when binding a trigger.
use crate::{
    Handle, Kernel, Rights,
    programs::{Cancellation, Policy},
    triggers::Target,
};
use std::num::NonZeroUsize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Function {
    pub(crate) kernel: u64,
    pub(crate) program: u64,
    pub(crate) index: usize,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Concurrent(NonZeroUsize),
    Exclusive,
}
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub access: Access,
    pub default: Policy,
    pub rights: Rights,
}

impl Target {
    pub fn program_id(self) -> Option<u64> {
        match self {
            Self::Program(id) => Some(id),
            Self::Function(f) => Some(f.program),
            Self::Kernel(_) => Some(KERNEL_ID),
            Self::Llm | Self::Macro { .. } => None,
        }
    }
    pub(crate) fn named(self) -> bool {
        matches!(self, Self::Function(_) | Self::Kernel(_))
    }
}

pub const KERNEL_ID: u64 = u64::MAX;

impl Kernel {
    /// Host-only declaration phase. Freeze the table before any trigger uses it.
    pub fn export(&mut self, id: u64, name: &str, entry: Entry) -> Option<Target> {
        if id == KERNEL_ID
            || name.is_empty()
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || self.slots.iter().any(|s| s.bound_to(id))
        {
            return None;
        }
        let p = self.programs.get_mut(&id)?;
        if p.dedicated
            || p.entries.iter().any(|(n, _)| n == name)
            || !p.limits.rights.contains(entry.rights)
            || !entry.rights.contains(Rights::FIRE | Rights::RUN)
            || matches!(entry.access,Access::Concurrent(n) if n>p.limits.concurrency)
        {
            return None;
        }
        let index = p.entries.len();
        p.entries.push((name.to_owned(), entry));
        Some(Target::Function(Function {
            kernel: self.id,
            program: id,
            index,
        }))
    }
    pub fn resolve(&self, id: u64, name: &str) -> Option<Target> {
        if id == KERNEL_ID {
            return Builtin::ALL
                .iter()
                .find(|b| b.name() == name)
                .copied()
                .map(Target::Kernel);
        }
        let index = self
            .programs
            .get(&id)?
            .entries
            .iter()
            .position(|(n, _)| n == name)?;
        Some(Target::Function(Function {
            kernel: self.id,
            program: id,
            index,
        }))
    }
    pub fn entry_name(&self, t: Target) -> Option<&str> {
        match t {
            Target::Function(f) if f.kernel == self.id => {
                Some(&self.programs.get(&f.program)?.entries.get(f.index)?.0)
            }
            Target::Kernel(b) => Some(b.name()),
            _ => None,
        }
    }
    /// Trusted host only. Removing a grant fences queued calls. Regranting creates
    /// a fresh token and cannot revive an invocation submitted with the old grant.
    /// Retiring or replacing the caller generation cancels every grant it issued.
    pub fn set_call_grant(&mut self, caller: Handle, target: Target, enabled: bool) -> bool {
        if self.lookup(caller).is_none() || self.entry_name(target).is_none() {
            return false;
        }
        let slot = &mut self.slots[caller.slot];
        if let Target::Kernel(b) = target {
            if enabled {
                slot.blocked &= !b.bit();
            } else {
                slot.blocked |= b.bit();
                self.tools.fence(caller, b);
            }
        }
        let grants = &mut slot.grants;
        if let Some(i) = grants.iter().position(|(t, _)| *t == target) {
            if !enabled {
                grants.swap_remove(i).1.cancel();
            }
        } else if enabled {
            grants.push((target, Cancellation::default()));
        }
        true
    }
}

use crate::tools::Action;
macro_rules! builtins {
    ($($variant:ident $pattern:pat => $name:literal, $rights:expr);+ $(;)?) => {
        #[derive(Debug,Clone,Copy,PartialEq,Eq)]
        pub enum Builtin { $($variant),+ }
        impl Builtin {
            pub const ALL:&'static [Self]=&[$(Self::$variant),+];
            pub fn name(self)->&'static str{match self{$(Self::$variant=>$name),+}}
            pub fn rights(self)->Rights{match self{$(Self::$variant=>$rights),+}}
        }
        impl Action{
            pub fn builtin(&self)->Builtin{match self{$($pattern=>Builtin::$variant),+}}
        }
    };
}
    builtins! {
        Click Action::Click{..} | Action::ClickObject{..}=>"click",Rights::HID;
        HoldKey Action::HoldKey{..}=>"hold_key",Rights::HID;
        HoldButton Action::HoldButton{..}=>"hold_button",Rights::HID;
    Move Action::Move{..}=>"move",Rights::HID;
    Focus Action::Focus{..}=>"focus",Rights::HID;
    VirtualClick Action::VirtualClick{..}=>"virtual_click",Rights::VIRTUAL;
        Type Action::Type{..} | Action::FillObject{..}=>"type",Rights::HID;
    Speak Action::Speak{..}=>"speak",Rights::TTS;
    Display Action::Display{..}=>"display",Rights::HUD;
        Announce Action::Announce{..}=>"announce",Rights::TTS|Rights::HUD;
        Capture Action::Capture=>"capture",Rights::VIEW;
        DblClick Action::DblClick{..} | Action::DblClickObject{..}=>"dbl_click",Rights::HID;
        Press Action::Press{..}=>"press",Rights::HID;
        KeyUp Action::KeyUp{..}=>"key_up",Rights::HID;
        ButtonUp Action::ButtonUp{..}=>"button_up",Rights::HID;
        Drag Action::Drag{..} | Action::DragObject{..}=>"drag",Rights::HID;
        Scroll Action::Scroll{..} | Action::ScrollObject{..}=>"scroll",Rights::HID;
        Hover Action::Hover{..} | Action::HoverObject{..}=>"hover",Rights::HID;
        FillAt Action::FillAt{..}=>"fill_at",Rights::HID;
        ScrollAt Action::ScrollAt{..}=>"scroll_at",Rights::HID;
    }

impl Builtin {
    pub(crate) fn bit(self) -> u32 {
        1u32 << (self as u8)
    }
}

impl Kernel {
    /// Consume only the arguments for the resolved builtin. Never accept a second
    /// method name from the payload. Dispatch stays in-process through the job queue.
    pub fn invoke_kernel(
        &mut self,
        t: crate::Turn,
        now: u64,
    ) -> Result<crate::tools::Stream, crate::Turn> {
        let Target::Kernel(method) = t.target() else {
            return Err(t);
        };

        if !self.can_execute(&t) {
            return Err(t);
        }
        let args = t.arguments().cloned().unwrap_or(serde_json::Value::Null);
        let value = if method == Builtin::Capture {
            if !args.is_null() && args != serde_json::json!({}) {
                return Err(t);
            }
            serde_json::Value::String(method.name().into())
        } else {
            serde_json::json!({(method.name()):args})
        };

        let Ok(action) = serde_json::from_value(value) else {
            return Err(t);
        };
        self.program_action(t, action, now)
    }
}
