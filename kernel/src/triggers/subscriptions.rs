//! Candidate lookup for broadcasts only. Generation, current effective
//! subscription and priority are checked on read. Admission and pending event
//! settlement remain with the Kernel, including drop receipts for paused slots.
use super::{matches_name, matches_unnamed, named_subscription};
use crate::{
    Handle, Kernel,
    contract::{TriggerConfig, config::SourceKind},
};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct Subscriptions {
    names: HashMap<SourceKind, HashMap<String, HashSet<Handle>>>,
}

impl Subscriptions {
    /// Vacating a slot invalidates its handle immediately. Its one old
    /// candidate is unlinked before reuse, even by a legacy registration.
    pub(crate) fn replace(
        &mut self,
        handle: Handle,
        before: Option<&TriggerConfig>,
        after: Option<&TriggerConfig>,
    ) {
        let old = before.and_then(named_subscription);
        let new = after.and_then(named_subscription);
        if old == new {
            return;
        }
        if let Some((kind, name)) = old
            && let Some(groups) = self.names.get_mut(&kind)
            && let Some(handles) = groups.get_mut(name)
        {
            handles.remove(&handle);
            if handles.is_empty() {
                groups.remove(name);
            }
        }
        if let Some((kind, name)) = new {
            self.names
                .entry(kind)
                .or_default()
                .entry(name.to_owned())
                .or_default()
                .insert(handle);
        }
    }
}

impl Kernel {
    pub(super) fn publish_config(
        &mut self,
        slot: usize,
        next: std::sync::Arc<TriggerConfig>,
        version: crate::contract::ConfigVersion,
    ) {
        let s = &mut self.slots[slot];
        let h = Handle {
            kernel: self.id,
            slot,
            generation: s.generation,
        };
        self.subscriptions
            .replace(h, s.config.as_deref(), Some(&next));
        s.activate_config(next, version);
        self.index_scheduler_slot(slot);
    }

    pub(crate) fn index_subscription(&mut self, slot: usize) {
        let s = &self.slots[slot];
        let h = Handle {
            kernel: self.id,
            slot,
            generation: s.generation,
        };
        self.subscriptions.replace(h, None, s.config.as_deref());
    }

    pub(super) fn subscribers(&self, kind: SourceKind, name: Option<&str>) -> Vec<Handle> {
        let Some(groups) = self.subscriptions.names.get(&kind) else {
            return Vec::new();
        };
        // The index owns one bucket per effective name. Reserve the candidate
        // count before validating generations and live configurations so large
        // broadcasts do not repeatedly grow the result buffer.
        let capacity = if name == Some("*") {
            groups.values().map(HashSet::len).sum()
        } else {
            [name.unwrap_or(""), "*"]
                .into_iter()
                .filter_map(|label| groups.get(label))
                .map(HashSet::len)
                .sum()
        };
        let mut rows = Vec::with_capacity(capacity);
        let mut collect = |handles: &HashSet<Handle>| {
            for &h in handles {
                let Some(slot) = self.lookup(h) else { continue };
                let Some(plan) = slot.dispatch else { continue };
                let Some((source, sub)) = slot.config.as_deref().and_then(named_subscription)
                else {
                    continue;
                };
                if source == kind
                    && name.map_or_else(|| matches_unnamed(sub), |n| matches_name(sub, n))
                {
                    rows.push((plan.priority, h));
                }
            }
        };
        if name == Some("*") {
            for handles in groups.values() {
                collect(handles);
            }
        } else {
            for label in [name.unwrap_or(""), "*"] {
                if let Some(handles) = groups.get(label) {
                    collect(handles);
                }
            }
        }
        // A slot has exactly one effective name. Even a wildcard broadcast
        // visits it only once, and hash iteration order is never observable.
        rows.sort_unstable_by_key(|(p, h)| (std::cmp::Reverse(*p), h.slot));
        rows.into_iter().map(|(_, h)| h).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::subscription_name;
    use super::*;
    use crate::{
        Rights, Ring, State,
        checkpoint::{export_kernel, restore_kernel, resume_restored_trigger},
        contract::{
            ConfigVersion,
            config::{ConditionSpec, ExternalSpec, SignalSpec},
        },
        triggers::Event,
    };
    use std::sync::Arc;

    fn config(kind: SourceKind, name: &str, priority: u8) -> TriggerConfig {
        let mut c = TriggerConfig::default();
        c.limits.expires_at_us = Some(3_600_000_000);
        c.schedule.priority = priority;
        c.source.kind = kind;
        match kind {
            SourceKind::External => {
                c.source.external = Some(ExternalSpec {
                    channel: name.into(),
                })
            }
            SourceKind::Signal => c.source.signal = Some(SignalSpec { name: name.into() }),
            SourceKind::Condition => {
                c.source.condition = Some(ConditionSpec {
                    r#ref: name.into(),
                    ..Default::default()
                })
            }
            _ => unreachable!(),
        }
        c
    }

    fn add(k: &mut Kernel, i: usize, c: TriggerConfig) -> Handle {
        k.register_config(i, Ring::Reactor, Rights::ALL, Arc::new(c), 0)
            .unwrap()
    }

    // Independent reference using the original linear algorithm. In
    // particular, it reads priority directly from the effective document.
    fn compare(k: &Kernel) {
        for kind in [
            SourceKind::Condition,
            SourceKind::External,
            SourceKind::Signal,
        ] {
            for event in [
                None,
                Some(""),
                Some("*"),
                Some("a"),
                Some("b"),
                Some("missing"),
            ] {
                let mut reference = Vec::new();
                for (slot, s) in k.slots.iter().enumerate() {
                    let Some(c) = &s.config else { continue };
                    if s.state == State::Vacant || c.source.kind != kind || c.source.is_call_only()
                    {
                        continue;
                    }
                    let sub = subscription_name(c).unwrap();
                    if event.map_or_else(|| matches_unnamed(sub), |name| matches_name(sub, name)) {
                        let h = Handle {
                            kernel: k.id,
                            slot,
                            generation: s.generation,
                        };
                        reference.push((c.schedule.priority, h));
                    }
                }
                reference.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.slot.cmp(&b.1.slot)));
                let ordered: Vec<_> = reference.into_iter().map(|(_, h)| h).collect();
                assert_eq!(k.subscribers(kind, event), ordered, "{kind:?} {event:?}");
            }
        }
    }

    #[test]
    fn ordered_names_cover_wildcards_call_only_hot_edits_reuse_and_restore() {
        let mut k = Kernel::new(128);
        let mut handles = Vec::new();
        for i in 0..128 {
            let kind = [
                SourceKind::Condition,
                SourceKind::External,
                SourceKind::Signal,
            ][i % 3];
            let name = ["a", "b", "*"][(i / 3) % 3];
            let mut c = config(kind, name, (i % 4) as u8);
            if kind == SourceKind::Signal && name == "*" && i % 2 == 0 {
                c.source.call_only = Some(true);
            }
            c.lifecycle.enabled = i % 7 != 0;
            handles.push(add(&mut k, i, c));
        }
        compare(&k);
        for (i, &h) in handles.iter().enumerate().step_by(4) {
            let mut next = (**k.config(h).unwrap()).clone();
            next.schedule.priority = 9;
            if let Some(ext) = next.source.external.as_mut() {
                ext.channel = "b".into();
            }
            k.replace_config(h, Arc::new(next), ConfigVersion::new(2).unwrap(), 1)
                .unwrap();
            assert_eq!(k.slots[i].dispatch.unwrap().priority, 9);
        }
        compare(&k);
        for i in (0..128).step_by(5) {
            k.slots[i].stop();
            if i % 2 == 0 {
                k.register(i, Rights::ALL).unwrap();
            } else {
                let h = add(&mut k, i, config(SourceKind::External, "a", 8));
                assert_ne!(h, handles[i]);
            }
            assert!(
                !k.subscriptions
                    .names
                    .values()
                    .flat_map(|g| g.values())
                    .any(|bucket| bucket.contains(&handles[i]))
            );
        }
        compare(&k);

        // Restore from a contract-only checkpoint over a different live index.
        let mut saved = Kernel::new(2);
        let mut paused = config(SourceKind::External, "b", 1);
        paused.lifecycle.enabled = false;
        let h = add(&mut saved, 0, paused);
        let mut restored = Kernel::new(2);
        add(&mut restored, 1, config(SourceKind::Signal, "a", 2));
        let cp = export_kernel(&saved).unwrap();
        let mut invalid = cp.clone();
        invalid.slots[0].version = 0;
        assert!(restore_kernel(&mut restored, &invalid).is_err());
        compare(&restored);
        restore_kernel(&mut restored, &cp).unwrap();
        compare(&restored);
        assert!(!restored.slots[0].dispatch.unwrap().lifetime.enabled);
        assert!(resume_restored_trigger(&mut restored, h));
        assert!(restored.slots[0].dispatch.unwrap().lifetime.enabled);
        compare(&restored);
        let turn = restored
            .trigger(
                h,
                Event::ExternalChannel {
                    channel: "b".into(),
                },
                3,
                || true,
            )
            .unwrap();
        restored.fail(turn);
    }

    #[test]
    fn parked_source_is_reserved_but_never_published_before_drain() {
        let mut k = Kernel::new(2);
        let h = add(&mut k, 0, config(SourceKind::External, "a", 2));
        let old = k.config(h).unwrap().clone();
        let edit = Arc::new(config(SourceKind::Signal, "b", 7));
        let turn = k
            .trigger(
                h,
                Event::ExternalChannel {
                    channel: "a".into(),
                },
                1,
                || true,
            )
            .unwrap();
        let version = |v| ConfigVersion::new(v).unwrap();
        k.replace_config(h, edit.clone(), version(2), 2).unwrap();
        assert!(k.has_named_subscription(h, SourceKind::Signal, "b"));
        assert!(k.signal_subscribers("b").is_empty());
        assert_eq!(k.slots[0].dispatch.unwrap().priority, 2);
        compare(&k);
        k.replace_config(h, old.clone(), version(3), 3).unwrap();
        assert!(!k.has_named_subscription(h, SourceKind::Signal, "b"));
        compare(&k);
        assert!(k.replace_config(h, edit.clone(), version(2), 4).is_err());
        k.replace_config(h, edit, version(4), 5).unwrap();
        assert!(Arc::ptr_eq(turn.config().unwrap(), &old));
        k.fail(turn);
        assert_eq!(k.slots[0].dispatch.unwrap().priority, 7);
        assert_eq!(k.signal_subscribers("b"), [h]);
        assert!(!k.has_named_subscription(h, SourceKind::External, "a"));
        compare(&k);
    }
}
