//! Experimental Ring 2 selector. The host approves the published endpoint
//! handles and separately grants access to each named function.
use crate::{
    Handle, Kernel, Rights, State, Turn,
    prompt::{Block, CachePoint},
    triggers::{Source, Target, Trigger},
};
use serde::Deserialize;
use std::sync::Arc;

impl Turn {
    pub fn executor_only(&self) -> bool {
        self.recipe.as_ref().is_some_and(|r| !r.routes.is_empty())
    }
}

impl Kernel {
    /// Each route points at one immutable trigger generation, never an arbitrary
    /// URL, action, function name from the model, or user-supplied argument.
    pub fn register_executor(
        &mut self,
        index: usize,
        config: Trigger,
        point: Arc<CachePoint>,
        inputs: Vec<Block>,
        routes: Vec<(String, Handle)>,
    ) -> Option<Handle> {
        if config.target != Target::Llm
            || routes.is_empty()
            || routes.len() > 32
            || inputs.iter().any(|b| {
                matches!(
                    b,
                    Block::Tools(_)
                        | Block::Feed(crate::prompt::Feed {
                            kind: crate::prompt::Kind::Frames,
                            ..
                        })
                )
            })
        {
            return None;
        }
        for (i, (name, dest)) in routes.iter().enumerate() {
            let s = self.lookup(*dest)?;
            let endpoint = match (&s.config, &s.schedule) {
                (Some(c), _) => {
                    c.source.kind == crate::contract::config::SourceKind::Signal
                        && matches!(
                            c.target.kind,
                            crate::contract::config::TargetKind::Llm
                                | crate::contract::config::TargetKind::Program
                        )
                }
                (None, Some(p)) => {
                    p.config.source == Source::Signal
                        && p.region.is_none()
                        && matches!(p.config.target, Target::Llm | Target::Function(_))
                }
                (None, None) => false,
            };
            if name.is_empty()
                || name.len() > 48
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || routes[..i].iter().any(|(other, _)| other == name)
                || s.state != State::Running
                || !endpoint
            {
                return None;
            }
        }
        let h = self.register_trigger(
            index,
            Rights::FIRE | Rights::COMMIT | Rights::SIGNAL,
            config,
        )?;
        if !self.bind_prompt(h, point, inputs) {
            self.slots[index].retire();
            return None;
        }
        Arc::make_mut(self.slots[index].recipe.as_mut()?).routes = routes;
        Some(h)
    }

    /// Route a complete run call once per turn. An independent host check
    /// must still authorize this use. Device effects need their own guard.
    pub fn run_macro(
        &mut self,
        t: &mut Turn,
        args: &str,
        now: u64,
        authorize: impl FnOnce(Handle, Handle) -> bool,
        admit_llm: impl FnOnce() -> bool,
    ) -> Option<Turn> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Choice {
            op: String,
        }
        if t.macro_sent
            || args.len() > 256
            || now < t.fired_us
            || !self.permits(t.source, Rights::FIRE | Rights::SIGNAL)
            || self.expired_at(t.source, now)
        {
            return None;
        }
        let choice: Choice = serde_json::from_str(args).ok()?;
        let dest = t
            .recipe
            .as_ref()?
            .routes
            .iter()
            .find(|(name, _)| name == &choice.op)?
            .1;
        let child = self.deliver_signal(t, dest, now, authorize, admit_llm)?;
        t.macro_sent = true;
        Some(child)
    }
}
