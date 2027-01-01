//! Local trusted browser bridge. Frames travel as immutable trial-scoped handles.
//! The host resolves those handles only at the provider boundary.
pub mod media;
#[cfg(test)]
mod tests;
mod visual;
#[cfg(windows)]
mod worker;
use crate::{
    Decision, Handle, Kernel, Rights, Ring, State, Turn,
    admission::Limits,
    entries::{Access, Entry},
    harness::Harness,
    harness::id as name,
    history::{Archive, Op, Principal, SqlProgram, Writer},
    inference::{Effort, Profile, Protocol},
    programs::{Invocation, Limits as ProgramLimits, Policy},
    prompt::{Block, CachePoint, Feed, Kind, Sample},
    roi::Roi,
    targets::{Candidate, TargetSet},
    timing::Window,
    tools::{Action, Status, Stream, Submission},
    tracking::Identity,
    triggers::*,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Write},
    time::Instant,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    kind: String,
    #[serde(default)]
    program: bool,
    #[serde(default)]
    macro_only: bool,
    actions: Option<Vec<String>>,
    ring: u8,
    query: Option<String>,
    source: Option<usize>,
    period_ms: Option<u64>,
    pre_ms: u64,
    frames: usize,
    ttl_ms: u64,
    rewind_after: Option<usize>,
    effort: Effort,
    follow: bool,
}
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    #[cfg(windows)]
    Program {
        data: Option<String>,
    },
    Burst {
        lane: usize,
        extra: usize,
        ms: u64,
    },
    Init {
        rpm: Option<usize>,
        hard: Option<usize>,
        voice: Option<usize>,
        concurrency: usize,
        budget: u32,
        routes: Vec<Route>,
        prefix: Vec<Value>,
    },
    Begin {
        lane: usize,
        grace: bool,
        context: String,
        frames: Vec<String>,
    },
    Define {
        target: String,
        code: String,
        steps: Vec<Value>,
    },
    Run {
        code: String,
    },
    Emit {
        target: String,
        message: String,
    },
    Tg {
        cmd: String,
    },
    Sql {
        sql: String,
    },
    Edit {
        edit: Vec<Op>,
    },
    End {
        output: String,
        ok: bool,
        first: Option<u64>,
        action: Option<u64>,
        elapsed: u64,
    },
    Effect {
        epoch: u64,
        width: u32,
        height: u32,
        items: Vec<(u64, i32, i32, u32, u32)>,
        text: Option<String>,
        track: Option<visual::Pair>,
    },
}
#[derive(Deserialize)]
struct Packet {
    seq: u64,
    id: u64,
    #[serde(flatten)]
    command: Command,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {
    seq: u64,
    effect: bool,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LanePatch {
    ttl_ms: Option<u64>,
    follow: Option<bool>,
    frames: Option<usize>,
    pre_ms: Option<u64>,
    rewind_after: Option<usize>,
}
impl LanePatch {
    fn valid(&self) -> bool {
        self.frames.is_none_or(|n| (1..=8).contains(&n))
            && self.pre_ms.is_none_or(|n| n <= 10000)
            && self.ttl_ms.is_none_or(|n| (1..=30000).contains(&n))
            && self.rewind_after.is_none_or(|n| n <= 100)
    }
    fn apply(self, r: &mut Route) {
        if let Some(n) = self.frames {
            r.frames = n
        }
        if let Some(n) = self.pre_ms {
            r.pre_ms = n
        }
        if let Some(n) = self.ttl_ms {
            r.ttl_ms = n
        }
        if let Some(v) = self.follow {
            r.follow = v
        }
        if let Some(n) = self.rewind_after {
            r.rewind_after = (n > 0).then_some(n)
        }
    }
}
struct Flight {
    turn: Turn,
    sent: u64,
    suffix: Value,
    lane: usize,
    edit: Option<std::sync::Arc<CachePoint>>,
}
struct Lane {
    source: Handle,
    spec: Route,
    head: u64,
    anchor: Option<std::sync::Arc<CachePoint>>,
    creator: Option<usize>,
    depth: usize,
    stats: Window,
}
struct Runtime {
    hr: Harness,
    #[cfg(windows)]
    service: Option<worker::Service>,
    lanes: Vec<Lane>,
    actions: [Handle; 3],
    active: HashMap<u64, Flight>,
    set: TargetSet,
    budget: u32,
    last_id: u64,
    archive: Archive,
    points: Vec<std::sync::Arc<CachePoint>>,
    reserve: Option<std::sync::Arc<crate::frames::RoiReserve>>,
    writer: Option<Writer>,
    queries: Vec<(usize, SqlProgram)>,
    methods: [Target; 3],
    macros: HashMap<(Handle, String), (Handle, Vec<Value>)>,
    pending: HashMap<Handle, std::collections::VecDeque<(Turn, String)>>,
}
impl Runtime {
    fn new(
        concurrency: usize,
        budget: u32,
        routes: Vec<Route>,
        prefix: Vec<Value>,
        rates: (Option<usize>, Option<usize>, Option<usize>),
    ) -> Option<Self> {
        if !(1..=20).contains(&concurrency)
            || !(1..=100).contains(&budget)
            || routes.is_empty()
            || routes.len() > 20
        {
            return None;
        }
        let voices = routes.iter().filter(|r| r.kind == "voice").count();
        if routes.iter().any(|r| r.macro_only && r.ring != 2)
            || voices > 1
            || voices >= concurrency
            || routes.iter().any(|r| r.kind == "bridge" && r.ring != 0)
        {
            return None;
        }
        let rpm = rates.0.unwrap_or(budget as usize * 32);
        let mut k = Kernel::with_limits(
            36,
            Limits {
                base_rpm: rpm,
                hard_rpm: rates.1.unwrap_or(rpm),
                voice_rpm: rates.2.unwrap_or(voices * budget as usize),
                concurrency,
                voice_slots: voices,
            },
        )?;
        let root = CachePoint::committed(prefix, vec![], Protocol::Functions)?;
        let mut lanes = vec![];
        for (i, spec) in routes.into_iter().enumerate() {
            if !(1..=8).contains(&spec.frames)
                || spec.pre_ms > 10000
                || !(1..=30000).contains(&spec.ttl_ms)
                || spec.rewind_after == Some(0)
            {
                return None;
            }
            let kind = match spec.kind.as_str() {
                "event" | "voice" | "bridge" => Source::External,
                "signal" => Source::Signal,
                "change" | "query" => Source::Condition { cooldown_us: 0 },
                "periodic" => Source::Periodic {
                    first_us: 0,
                    period_us: spec.period_ms?.checked_mul(1000)?.try_into().ok()?,
                },
                _ => return None,
            };
            let rights = Rights::FIRE
                | Rights::RENEW
                | Rights::VIEW
                | Rights::DELEGATE_FRAME
                | Rights::SIGNAL
                | Rights::COMMIT;
            let supervisor = spec.ring < 2;
            let source = k.register_in_ring(
                match spec.ring {
                    0 => Ring::System,
                    1 => Ring::Supervisor,
                    2 => Ring::Reactor,
                    _ => return None,
                },
                i,
                if supervisor {
                    rights
                        | Rights::INFERENCE
                        | Rights::REVOKE
                        | Rights::FREQUENCY
                        | Rights::MESSAGE
                } else {
                    rights
                },
                Trigger {
                    target: Target::Llm,
                    source: kind,
                    expires_us: u64::MAX,
                    max_fires: budget.try_into().ok()?,
                    policy: None,
                },
            )?;
            if spec.kind == "voice" {
                k.bind_voice(source)?;
            }
            if !k.configure_inference(
                None,
                source,
                Profile {
                    effort: spec.effort,
                    ..Default::default()
                },
                |_, _, _| true,
            ) {
                return None;
            }
            if !k.bind_prompt(
                source,
                root.clone(),
                vec![
                    Block::Text(String::new()),
                    Block::Feed(Feed {
                        id: 1,
                        kind: Kind::Text,
                        pre_roll_us: 0,
                    }),
                    Block::Timing,
                    Block::Feed(Feed {
                        id: 2,
                        kind: Kind::Frames,
                        pre_roll_us: spec.pre_ms.checked_mul(1000)?,
                    }),
                ],
            ) {
                return None;
            }
            if supervisor {
                k.enable_management(source, true);
            }
            lanes.push(Lane {
                source,
                spec,
                head: 0,
                anchor: None,
                creator: None,
                depth: 0,
                stats: Window::new(64),
            });
        }
        let rights = Rights::FIRE | Rights::VIEW | Rights::RUN | Rights::HID | Rights::RENEW;
        if !k.install_program(
            100,
            ProgramLimits {
                rights,
                default: Policy::Ordered,
                concurrency: 1.try_into().ok()?,
                pending_per_trigger: 32.try_into().ok()?,
            },
        ) {
            return None;
        }
        let entry = Entry {
            access: Access::Exclusive,
            default: Policy::Ordered,
            rights,
        };
        let methods = [
            k.export(100, "select", entry)?,
            k.export(100, "fill", entry)?,
            k.export(100, "track", entry)?,
        ];
        for lane in &lanes {
            for (method, key) in methods.into_iter().zip(["select", "fill", "track"]) {
                if lane
                    .spec
                    .actions
                    .as_ref()
                    .is_some_and(|v| !v.iter().any(|s| s == key))
                {
                    continue;
                }
                if !k.set_call_grant(lane.source, method, true) {
                    return None;
                }
            }
        }
        let mut program = |i: usize| {
            k.register_trigger(
                32 + i,
                rights,
                Trigger {
                    target: methods[i],
                    source: Source::Signal,
                    expires_us: u64::MAX,
                    max_fires: 5000.try_into().unwrap(),
                    policy: None,
                },
            )
        };
        let actions = [program(0)?, program(1)?, program(2)?];
        #[cfg(windows)]
        let service = if lanes.iter().any(|l| l.spec.program) {
            Some(worker::Service::launch(
                &mut k,
                std::env::var_os("HR_MANAGED_SOURCE")?.into(),
                &lanes,
            )?)
        } else {
            None
        };
        #[cfg(not(windows))]
        if lanes.iter().any(|l| l.spec.program) {
            return None;
        }
        let mut hr = Harness::new(k);
        hr.browser_children = true;
        let mut queries = vec![];
        for (idx, l) in lanes.iter().enumerate() {
            if l.spec.ring < 2 {
                for t in &lanes {
                    if !hr
                        .kernel()
                        .ring(l.source)?
                        .may_manage(hr.kernel().ring(t.source)?)
                    {
                        continue;
                    }
                    for op in [
                        "get", "new", "copy", "text", "ms", "pause", "delete", "effort", "macro",
                        "policy",
                    ] {
                        if idx == 0 || l.source == t.source {
                            hr.allow(l.source, t.source, op).ok()?;
                            if idx == 0 {
                                for depth in ["@", "@@"] {
                                    hr.allow(l.source, t.source, &format!("{depth}{op}")).ok()?;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(sql) = &l.spec.query {
                let source = lanes.get(l.spec.source?)?.source;
                if source == l.source && l.spec.kind == "query" {
                    return None;
                }
                let q = SqlProgram::new(source, l.source, 3, 16, sql, vec![]).ok()?;
                let slot = &mut hr.kernel_mut().slots[l.source.slot];
                std::sync::Arc::make_mut(slot.recipe.as_mut()?)
                    .blocks
                    .push(Block::Feed(Feed {
                        id: 3,
                        kind: Kind::Text,
                        pre_roll_us: 0,
                    }));
                queries.push((idx, q));
            } else if l.spec.kind == "query" {
                return None;
            }
        }
        let writer = match std::env::var_os("HR_HISTORY_DB") {
            Some(path) => Some(Writer::start(Archive::open(path).ok()?, 128)),
            None => None,
        };
        Some(Self {
            methods,
            macros: HashMap::new(),
            pending: HashMap::new(),
            queries,
            writer,
            points: vec![],
            reserve: crate::frames::RoiReserve::start(&[Roi::new(0, 0, 385, 385)?; 2]).ok(),
            archive: Archive::open(":memory:").ok()?,
            hr,
            #[cfg(windows)]
            service,
            actions,
            lanes,
            budget,
            active: HashMap::new(),
            last_id: 0,
            set: TargetSet::new(Roi::new(0, 0, 16384, 16384)?, 100000),
        })
    }

    // One immutable lane index per generation. Retired entries cannot address
    // a replacement even when a timer or a provider reply is already in flight.
    fn emit(&mut self, id: u64, target: &str, message: String, now: u64) -> Option<Value> {
        if message.len() > 2048
            || self.pending.values().map(|q| q.len()).sum::<usize>() >= self.budget as usize
        {
            return None;
        }
        let f = self.active.get(&id)?;
        let dest = self.hr.resolve(target).ok()?;
        let lane = self.lanes.iter().position(|l| {
            l.source == dest && l.spec.kind == "signal" && l.spec.source == Some(f.lane)
        })?;
        let t = self.hr.kernel_mut().signal(
            &f.turn,
            dest,
            now,
            |from, to| from == f.turn.source() && to == dest,
            || true,
        )?;
        self.pending
            .entry(dest)
            .or_default()
            .push_back((t, message));
        Some(json!(lane))
    }
    fn define(&mut self, id: u64, target: &str, code: String, steps: Vec<Value>) -> Option<Value> {
        self.hr.prune();
        let t = &self.active.get(&id)?.turn;
        let dest = self.hr.resolve(target).ok()?;
        if t.ring() == Ring::Reactor
            || !self.hr.kernel().can_execute(t)
            || self.hr.kernel().ring(dest) != Some(Ring::Reactor)
            || !self.hr.has(t.source(), dest, "macro")
            || steps.iter().any(|op| op.get("program").is_some())
                && !self
                    .lanes
                    .iter()
                    .any(|l| l.source == dest && l.spec.program)
            || code.len() != 1
            || !code.as_bytes()[0].is_ascii_uppercase()
            || steps.len() > 16
            || steps.iter().any(|v| {
                !v.as_object().is_some_and(|m| {
                    m.keys().all(|k| {
                        matches!(
                            k.as_str(),
                            "click"
                                | "track"
                                | "method"
                                | "program"
                                | "fill"
                                | "text"
                                | "any"
                                | "count"
                                | "emit"
                                | "message"
                                | "wait"
                                | "look"
                        )
                    })
                })
            })
        {
            return None;
        }
        if steps.is_empty() {
            self.macros.remove(&(dest, code));
        } else {
            self.macros.insert((dest, code), (t.source(), steps));
        }
        Some(json!(true))
    }
    fn expand(&mut self, id: u64, code: String) -> Option<Value> {
        self.hr.prune();
        let t = &self.active.get(&id)?.turn;
        let (issuer, steps) = self.macros.get(&(t.source(), code))?;
        (self.hr.kernel().can_execute(t) && self.hr.has(*issuer, t.source(), "macro"))
            .then(|| json!(steps))
    }
    fn routes(&mut self, now: u64) -> Vec<Value> {
        self.hr.prune();
        self.macros
            .retain(|(target, _), (who, _)| self.hr.has(*who, *target, "macro"));
        self.pending.retain(|h, q| {
            if !self.hr.kernel().permits(*h, Rights::FIRE)
                || self
                    .hr
                    .kernel()
                    .lookup(*h)
                    .is_some_and(|s| s.paused || s.state != State::Running)
            {
                for (t, _) in q.drain(..) {
                    self.hr.kernel_mut().fail(t);
                }
            }
            !q.is_empty()
        });

        let k = self.hr.kernel();
        self.lanes
            .iter()
            .map(|l| {
                let h = l.source;
                let slot = k.lookup(h);
                let enabled = slot.is_some_and(|s| {
                    !s.paused
                        && s.awaiting.is_none()
                        && s.rights.contains(Rights::FIRE)
                        && matches!(
                            s.state,
                            State::Running | State::PendingGrace | State::InGrace
                        )
                });
                let changed = self.queries.iter().any(|(_,q)|q.reader()==h&&q.changed());
                let delay = k
                    .next_due_us(h)
                    .map(|d| d.saturating_sub(now).div_ceil(1000));
                let ms = slot.and_then(|s| match s.schedule?.config.source {
                    Source::Periodic { period_us, .. } => Some(period_us.get() / 1000),
                    _ => None,
                });
                let macros: std::collections::BTreeMap<_, _> = self
                    .macros
                    .iter()
                    .filter(|((dest, _), _)| *dest == h)
                    .map(|((_, code), (_, steps))| (code, steps))
                    .collect();
                json!({
                    "creator":l.creator,"changed":changed,"macros":macros, "pending":self.pending.contains_key(&h),
                    "name":name(h), "enabled":enabled, "period_ms":ms, "delay":delay,
                    "kind":l.spec.kind, "ring":l.spec.ring, "pre_ms":l.spec.pre_ms,
                    "actions":l.spec.actions, "frames":l.spec.frames, "ttl_ms":l.spec.ttl_ms,
                    "rewind_after":l.spec.rewind_after, "follow":l.spec.follow,
                    "effort":slot.map(|s|s.inference.effort)
                })
            })
            .collect()
    }

    fn manage(&mut self, id: u64, cmd: &str, now: u64) -> Option<Value> {
        let f = self.active.get_mut(&id)?;
        if cmd.len() > 8192
            || f.turn.ring() == Ring::Reactor
            || self.lanes.len() >= 128
                && matches!(cmd.split_whitespace().next(), Some("new" | "copy"))
        {
            return None;
        }
        let who = f.turn.source();
        let caller = f.lane;
        let mut policy = LanePatch::default();
        let mut patch_target = None;
        let mut copy_from = None;
        let native = if let Some((head, body)) = cmd.split_once('{') {
            let mut words = head.split_whitespace();
            let (Some(verb), Some(arg), None) = (words.next(), words.next(), words.next()) else {
                return None;
            };
            if !matches!(verb, "new" | "set" | "copy") {
                return None;
            }
            let mut fields = serde_json::from_str::<Value>(&format!("{{{body}")).ok()?;
            let obj = fields.as_object_mut()?;
            let mut extras = serde_json::Map::new();
            for key in ["frames", "pre_ms", "follow", "ttl_ms", "rewind_after"] {
                if let Some(v) = obj.remove(key) {
                    if v.is_null() {
                        return None;
                    }
                    extras.insert(key.into(), v);
                }
            }
            if !extras.is_empty() {
                policy = serde_json::from_value(Value::Object(extras)).ok()?;
                if !policy.valid() {
                    return None;
                }
                if verb == "set" {
                    self.hr.prune();
                    let target = self.hr.resolve(arg).ok()?;
                    if !self.hr.has(who, target, "policy") {
                        return None;
                    }
                    patch_target = Some(target);
                }
            }
            if verb == "copy" {
                copy_from = Some(self.hr.resolve(arg).ok()?)
            }
            if patch_target.is_some() && obj.is_empty() {
                "list".to_owned()
            } else {
                format!("{verb} {arg} {fields}")
            }
        } else {
            let trimmed = cmd.trim();
            if let Some(key) = trimmed.strip_prefix("copy ") {
                copy_from = Some(self.hr.resolve(key.trim()).ok()?)
            }
            trimmed.to_owned()
        };
        let mut value = self.hr.tg(&mut f.turn, &native, now).ok()?;
        if let Some(n) = native.trim().strip_prefix("get ")
            && let Some(l) = self.lanes.iter().find(|l| name(l.source) == n.trim())
        {
            value["policy"] = json!({"ttl_ms":l.spec.ttl_ms,"pre_ms":l.spec.pre_ms,"frames":l.spec.frames,"follow":l.spec.follow,"rewind_after":l.spec.rewind_after});
        }
        if let Some(target) = patch_target {
            let l = self.lanes.iter_mut().find(|l| l.source == target)?;
            policy.apply(&mut l.spec);
            let slot = &mut self.hr.kernel_mut().slots[target.slot];
            for b in &mut std::sync::Arc::make_mut(slot.recipe.as_mut()?).blocks {
                if let Block::Feed(f) = b
                    && f.kind == Kind::Frames
                {
                    f.pre_roll_us = l.spec.pre_ms * 1000
                }
            }
            return Some(json!(true));
        }
        if let Some(child) = value.as_str().and_then(|v| self.hr.resolve(v).ok()) {
            // Only this trusted host grants the browser-specific view and three
            // entry points. No grants or feed descriptors are copied from a parent.
            let k = self.hr.kernel_mut();
            let slot = &mut k.slots[child.slot];
            slot.rights = slot.rights | Rights::VIEW | Rights::DELEGATE_FRAME | Rights::SIGNAL;
            let recipe = std::sync::Arc::make_mut(slot.recipe.as_mut()?);
            recipe.blocks.extend([
                Block::Feed(Feed {
                    id: 1,
                    kind: Kind::Text,
                    pre_roll_us: 0,
                }),
                Block::Timing,
                Block::Feed(Feed {
                    id: 2,
                    kind: Kind::Frames,
                    pre_roll_us: 0,
                }),
            ]);
            let mut spec = Route {
                kind: "periodic".into(),
                program: false,
                macro_only: false,
                actions: self.lanes[caller].spec.actions.clone(),
                ring: 2,
                query: None,
                source: None,
                follow: false,
                period_ms: None,
                pre_ms: 0,
                frames: 1,
                ttl_ms: self.lanes[caller].spec.ttl_ms,
                rewind_after: None,
                effort: slot.inference.effort,
            };
            if let Some(src) = copy_from.and_then(|h| self.lanes.iter().find(|l| l.source == h)) {
                spec.frames = src.spec.frames;
                spec.follow = src.spec.follow;
                spec.pre_ms = src.spec.pre_ms;
                spec.rewind_after = src.spec.rewind_after;
                spec.ttl_ms = src.spec.ttl_ms;
            }
            policy.apply(&mut spec);
            if let Some(Block::Feed(f)) = recipe.blocks.last_mut() {
                f.pre_roll_us = spec.pre_ms * 1000
            }
            for (method, key) in self.methods.into_iter().zip(["select", "fill", "track"]) {
                if spec
                    .actions
                    .as_ref()
                    .is_some_and(|v| !v.iter().any(|s| s == key))
                {
                    continue;
                }
                if !k.set_call_grant(child, method, true) {
                    k.revoke(None, child, Rights::ALL, |_, _, _| true);
                    return None;
                }
            }
            for op in [
                "new", "copy", "@get", "@text", "@ms", "@effort", "@pause", "@delete", "@new",
                "@copy", "macro", "@macro", "policy", "@policy",
            ] {
                self.hr.allow(who, child, op).ok()?;
            }
            self.lanes.push(Lane {
                source: child,
                spec,
                head: 0,
                anchor: None,
                creator: Some(caller),
                depth: 0,
                stats: Window::new(64),
            });
        }
        Some(value)
    }
    fn point(&self, id: u64) -> Option<std::sync::Arc<CachePoint>> {
        let f = self.active.get(&id)?;
        if f.turn.ring() == Ring::Reactor
            || !self.hr.kernel().permits(f.turn.source(), Rights::COMMIT)
            || !self.hr.kernel().can_execute(&f.turn)
        {
            return None;
        }
        Some(
            f.edit
                .clone()
                .unwrap_or_else(|| f.turn.recipe.as_ref().unwrap().point.clone()),
        )
    }
    fn query(&mut self, id: u64, sql: &str) -> Option<Value> {
        let point = self.point(id)?;
        let mut scope = vec![];
        let mut cursor = Some(&point);
        while let Some(cp) = cursor {
            scope.push(self.archive.save(cp).ok()?);
            cursor = cp.parent();
        }
        if self.active.get(&id)?.turn.ring() == Ring::System {
            for cp in &self.points {
                let mut cursor = Some(cp);
                while let Some(p) = cursor {
                    let key = self.archive.save(p).ok()?;
                    if scope.contains(&key) {
                        break;
                    }
                    scope.push(key);
                    cursor = p.parent();
                }
            }
        }
        let rows = self.archive.select(&scope, sql, &[]).ok()?;
        let data = json!(rows);
        (data.to_string().len() <= 4096).then_some(data)
    }
    fn edit(&mut self, id: u64, ops: &[Op]) -> Option<Value> {
        let point = self.point(id)?;
        if ops.len() > 128 || !matches!(ops.first(),Some(Op::Keep(n)) if *n>=2) {
            return None;
        }
        let old = self.archive.save(&point).ok()?;
        let edited = self.archive.edit(old, ops).ok()?;
        // The legacy browser bridge's edit is a trusted-host operation (it has
        // no Principal/category configuration and is not the formal HostConfig
        // context path). Use the explicit trusted-host load_for entry.
        self.active.get_mut(&id)?.edit = Some(
            self.archive.load_for(&Principal::host(), edited).ok()?
        );
        Some(json!(edited))
    }
    fn begin(
        &mut self,
        id: u64,
        lane: usize,
        grace: bool,
        context: String,
        frames: Vec<String>,
        now: u64,
    ) -> Option<Value> {
        if id <= self.last_id
            || self.budget == 0
            || context.len() > 65536
            || frames.is_empty()
            || frames.len() > 8
            || frames
                .iter()
                .any(|s| !s.starts_with("frame:") || s.len() > 40)
        {
            return None;
        }
        let r = self.lanes.get(lane)?;
        let h = r.source;
        let k = self.hr.kernel_mut();
        let event = if grace {
            Event::Grace
        } else {
            match r.spec.kind.as_str() {
                "change" | "query" => {
                    let _ = k.trigger(h, Event::Condition(false), now, || false);
                    Event::Condition(true)
                }
                "periodic" => Event::Timer,
                _ => Event::External,
            }
        };
        let (t, context) = if !grace && r.spec.kind == "signal" {
            let slot = k.lookup(h)?;
            if slot.paused || slot.state != State::Running {
                return None;
            }
            let (t, message) = self.pending.get_mut(&h)?.pop_front()?;
            let mut ctx: Value = match serde_json::from_str(&context) {
                Ok(v @ Value::Object(_)) => v,
                _ => json!({}),
            };
            ctx["message"] = json!(message);
            (t, ctx.to_string())
        } else {
            if self.pending.values().map(|q| q.len()).sum::<usize>() >= self.budget as usize {
                return None;
            }
            (k.trigger(h, event, now, || true)?, context)
        };
        let req = k.responses_request(&t, now, r.stats.snapshot(), |f| match f.kind {
            Kind::Text if f.id == 3 => self
                .queries
                .iter()
                .find(|(i, _)| *i == lane)?
                .1
                .sample(h, f, 0),
            Kind::Text => Some(Sample::Text(context.clone())),
            Kind::Frames => Some(Sample::Images(frames.clone())),
            _ => None,
        });
        let Ok(mut body) = req else {
            k.fail(t);
            return None;
        };
        let input = body["input"].take();
        let Some(suffix) = input.as_array().and_then(|items| items.last()).cloned() else {
            k.fail(t);
            return None;
        };
        if let Some((_, q)) = self.queries.iter_mut().find(|(i, _)| *i == lane) {
            q.acknowledge();
        }
        self.active.insert(
            id,
            Flight {
                edit: None,
                sent: now,
                turn: t,
                lane,
                suffix,
            },
        );
        self.budget -= 1;
        self.last_id = id;
        Some(json!({"input":input,"effort":body["reasoning"]["effort"],"active":self.active.len()}))
    }
    fn end(
        &mut self,
        id: u64,
        output: String,
        ok: bool,
        timing: (Option<u64>, Option<u64>, u64),
        now: u64,
    ) -> Option<Value> {
        let flight = self.active.remove(&id)?;
        let lane = &mut self.lanes[flight.lane];
        let k = self.hr.kernel_mut();
        let h = flight.turn.source();
        if !k.permits(h, Rights::COMMIT)
            || !k.can_execute(&flight.turn)
            || !ok
            || output.is_empty()
            || output.len() > 65536
        {
            k.fail(flight.turn);
            return Some(json!({"outcome":"Failed"}));
        }
        let stream = match k.open_stream(flight.turn, flight.sent) {
            Ok(stream) => stream,
            Err(turn) => {
                k.fail(turn);
                return Some(json!({"outcome":"Failed"}));
            }
        };
        if k.close_stream(stream, now).is_err() {
            let _ = k.abort_stream(stream, now);
            let _ = k.collect_stream(stream, &mut Window::new(1));
            return Some(json!({"outcome":"Failed"}));
        }
        let mut t = match collect_stream_or_abort(k, stream, now, &mut Window::new(1)) {
            Some(turn) => turn,
            None => return Some(json!({"outcome":"Failed"})),
        };
        let (first, action, elapsed) = timing;
        lane.stats.record_action(0, first, action, elapsed);
        if let Some(point) = flight.edit {
            let Some(recipe) = t.recipe.as_mut() else {
                k.fail(t);
                return Some(json!({"outcome":"Failed"}));
            };
            std::sync::Arc::make_mut(recipe).point = point;
        }
        if lane.anchor.is_none() {
            let Some(recipe) = t.recipe.as_ref() else {
                k.fail(t);
                return Some(json!({"outcome":"Failed"}));
            };
            lane.anchor = Some(recipe.point.clone());
        }
        let Some(cp) = k.commit_branch(
            &mut t,
            vec![flight.suffix, json!({"role":"assistant","content":output})],
        ) else {
            k.fail(t);
            return Some(json!({"outcome":"Failed"}));
        };
        let mut changed = vec![];
        let mut failed_queries = vec![];
        for (i, q) in &mut self.queries {
            if q.source() == h {
                match q.publish(&cp) {
                    Ok(true) => changed.push(*i),
                    Err(_) => failed_queries.push(*i),
                    _ => {}
                }
            }
        }
        let persisted = self.writer.as_ref().map(|w| w.enqueue(cp.clone()).is_ok());
        let checkpoint = id;
        self.points.push(cp.clone());
        // Out-of-order replies may branch but never rewind the tip.
        let rewind = lane.spec.rewind_after.is_some_and(|n| lane.depth + 1 >= n);
        let advanced = if lane.spec.follow && id > lane.head {
            let next = if rewind {
                lane.anchor.clone().unwrap_or_else(|| cp.clone())
            } else {
                cp
            };
            k.retarget_prompt(h, next)
        } else {
            false
        };
        if advanced {
            lane.head = id;
            lane.depth = if rewind { 0 } else { lane.depth + 1 };
        }
        let result = if lane.spec.ring < 2 {
            self.hr.finish(t)
        } else {
            k.finish(t, Decision::Renew)
        };
        Some(
            json!({"outcome":format!("{result:?}"),"advanced":advanced,"changed":changed,"failed_queries":failed_queries,"checkpoint":checkpoint,"queued":persisted}),
        )
    }
}

/// Collect a browser stream and make every failed collection terminal.
/// `collect_stream` intentionally leaves an unfinished or busy round in the
/// kernel so the caller can repair it. Browser `end` has already removed its
/// flight by this point, therefore it must abort and collect that round before
/// returning a failed outcome.
fn collect_stream_or_abort(
    kernel: &mut Kernel,
    stream: Stream,
    now: u64,
    stats: &mut Window,
) -> Option<Turn> {
    match kernel.collect_stream(stream, stats) {
        Ok(turn) => turn,
        Err(_) => {
            let _ = kernel.abort_stream(stream, now);
            if kernel.collect_stream(stream, stats).is_err() {
                // A running call cannot be made terminal by abort_stream until
                // its worker reports back. Browser::end has already discarded
                // the flight, so leave no round or permit pinned if the
                // second collection still sees that in-flight call.
                let _ = kernel.abandon_stream(stream);
                let _ = kernel.collect_stream(stream, stats);
            }
            None
        }
    }
}

fn send(value: Value) {
    println!("{value}");
    io::stdout().flush().unwrap();
}
pub fn serve() {
    let start = Instant::now();
    let clock = || start.elapsed().as_micros() as u64;
    let mut stdin = io::stdin().lock();
    let mut line = String::new();
    let mut runtime: Option<Runtime> = None;
    'wire: loop {
        line.clear();
        let Ok(read) = stdin.read_line(&mut line) else {
            break;
        };
        if read == 0 {
            break;
        }
        let line_str = line.trim_end_matches(['\r', '\n']);
        let Ok(Packet { seq, id, command }) = serde_json::from_str(line_str) else {
            let Ok(raw) = serde_json::from_str::<Value>(line_str) else {
                break;
            };
            let Some(seq) = raw["seq"].as_u64() else {
                break;
            };
            send(json!({"seq":seq,"result":null}));
            continue;
        };
        if let Command::Init {
            rpm,
            hard,
            voice,
            concurrency,
            budget,
            routes,
            prefix,
        } = command
        {
            if runtime.is_some() {
                break;
            }
            runtime = Runtime::new(concurrency, budget, routes, prefix, (rpm, hard, voice));
            send(json!({"seq":seq,"ok":runtime.is_some()}));
            continue;
        }
        let Some(r) = runtime.as_mut() else {
            break;
        };
        let now = clock();
        let sync = matches!(
            &command,
            Command::Define { .. }
                | Command::Emit { .. }
                | Command::Tg { .. }
                | Command::End { .. }
                | Command::Begin { .. }
        );
        #[cfg(windows)]
        if let Some(s) = r.service.as_mut() {
            s.pump(r.hr.kernel_mut(), now)
        }
        let result = match command {
            #[cfg(windows)]
            Command::Program { data } => r.active.get(&id).and_then(|f| {
                let worker = r.service.as_mut()?;
                if let Some(line) = data {
                    worker.submit(r.hr.kernel_mut(), id, &f.turn, line, now)
                } else {
                    worker.poll(r.hr.kernel(), id, &f.turn)
                }
            }),
            Command::Init { .. } => unreachable!(),
            Command::Burst { lane, extra, ms } => r.lanes.get(lane).and_then(|l| {
                r.hr.kernel_mut()
                    .grant_burst(l.source, extra, now.checked_add(ms.checked_mul(1000)?)?)
                    .map(|_| json!(true))
            }),
            Command::Begin {
                lane,
                grace,
                context,
                frames,
            } => r.begin(id, lane, grace, context, frames, now),
            Command::Define {
                target,
                code,
                steps,
            } => r.define(id, &target, code, steps),
            Command::Run { code } => r.expand(id, code),
            Command::Emit { target, message } => r.emit(id, &target, message, now),
            Command::Tg { cmd } => r.manage(id, &cmd, now),
            Command::Sql { sql } => r.query(id, &sql),
            Command::Edit { edit } => r.edit(id, &edit),
            Command::End {
                output,
                ok,
                first,
                action,
                elapsed,
            } => r.end(id, output, ok, (first, action, elapsed), now),
            Command::Effect {
                epoch,
                width,
                height,
                items,
                text,
                track,
            } => {
                macro_rules! reject {
                    () => {{ send(json!({"seq":seq,"result":null}));continue 'wire; }};
                }
                if items.len() > 128
                    || text.as_ref().is_some_and(|s| {
                        !items.is_empty()
                            || track.is_some()
                            || s.len() > 128
                            || s.chars().any(char::is_control)
                    })
                {
                    reject!()
                }
                let Some(area) = Roi::new(0, 0, width, height) else {
                    reject!();
                };
                let Some(f) = r.active.get(&id) else {
                    reject!();
                };
                if !r.hr.kernel().permits(f.turn.source(), Rights::SIGNAL)
                    || !r.hr.kernel().can_execute(&f.turn)
                {
                    send(json!({"seq":seq,"result":null}));
                    continue;
                }
                let mut visible = Vec::new();
                for (object, x, y, w, h) in items {
                    let Some(bounds) = Roi::new(x, y, w, h) else {
                        reject!();
                    };
                    if !area.contains(bounds) {
                        reject!();
                    }
                    visible.push(Candidate {
                        id: Identity {
                            namespace: 1,
                            object,
                            generation: epoch,
                        },
                        bounds,
                    });
                }
                let owner = r.actions[if track.is_some() {
                    2
                } else {
                    usize::from(text.is_some())
                }];
                let k = r.hr.kernel_mut();
                let route = |from, to| from == r.lanes[f.lane].source && to == owner;
                let mut selection = None;
                let turn = if let Some(pair) = track {
                    selection = pair.select(owner, now, r.reserve.clone());
                    selection.as_ref().and_then(|v| {
                        let resource = k.frame_ref(&f.turn, &v.pool)?.restrict(v.region)?;
                        k.call(
                            &f.turn,
                            owner,
                            (json!({}), resource),
                            clock(),
                            route,
                            || false,
                        )
                        .map(|p| p.0)
                    })
                } else {
                    k.signal(&f.turn, owner, now, route, || false)
                };
                let Some(t) = turn else {
                    send(json!({"seq":seq,"result":null}));
                    continue;
                };
                if let Err(item) = k.enqueue_program(Invocation {
                    turn: t,
                    event: seq,
                }) {
                    k.fail(item.turn);
                    reject!()
                }
                let Some(Invocation { turn: mut t, .. }) = k.next_program(100, clock(), |_| {})
                else {
                    reject!();
                };
                let s = if let Some(v) = selection.as_mut() {
                    let frame = k
                        .received_roi(&mut t)
                        .ok()
                        .filter(|fr| v.tracker.observe(fr) == crate::tracking::State::Visible);
                    let Some(frame) = frame else {
                        k.fail(t);
                        send(json!({"seq":seq,"result":null}));
                        continue;
                    };
                    match k.program_track_click(t, &v.tracker.reference(), clock(), move || {
                        Some(frame.clone())
                    }) {
                        Ok(s) => s,
                        Err(t) => {
                            k.fail(t);
                            send(json!({"seq":seq,"result":null}));
                            continue;
                        }
                    }
                } else if let Some(text) = text {
                    match k.program_action(t, Action::Type { text }, now) {
                        Ok(s) => s,
                        Err(t) => {
                            k.fail(t);
                            reject!()
                        }
                    }
                } else {
                    if !r.set.publish(seq, now, visible) {
                        k.fail(t);
                        reject!()
                    }
                    match k.program_any_click(t, &r.set.grant(owner), now, move |_, version| {
                        version == seq
                    }) {
                        Ok(s) => s,
                        Err(t) => {
                            k.fail(t);
                            reject!()
                        }
                    }
                };
                let mut pos = None;
                let mut text = None;
                let Ok(Some((ticket, state))) = k.dispatch_next(clock, |_, job, _| {
                    match &job.action {
                        Action::Click { x, y } => pos = Some((*x, *y)),
                        Action::Type { text: value } => text = Some(value.clone()),
                        _ => unreachable!(),
                    }
                    Submission::InFlight
                }) else {
                    let _ = k.collect_program(s, Decision::Renew);
                    send(json!({"seq":seq,"result":null}));
                    continue;
                };
                send(json!({"seq":seq,"click":pos,"text":text,"us":clock()-now}));
                if state == Status::Running {
                    line.clear();
                    let Ok(read) = stdin.read_line(&mut line) else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    let Ok(ack) = serde_json::from_str::<Ack>(line.trim_end_matches(['\r', '\n']))
                    else {
                        break;
                    };
                    if ack.seq != seq {
                        break;
                    }
                    if k.job_done(ticket, ack.effect, clock()).is_err() {
                        break;
                    }
                }
                k.collect_program(s, Decision::Renew)
                    .ok()
                    .map(|(result, _)| json!(format!("{result:?}")))
            }
        };
        let routes = sync.then(|| r.routes(clock()));
        let refund =
            r.hr.kernel()
                .admission
                .as_ref()
                .and_then(|a| a.next_refund())
                .map(|d| d.saturating_sub(clock()).div_ceil(1000));
        send(json!({"seq":seq,"result":result,"routes":routes,"refund":refund}));
    }
    if let Some(w) = runtime.and_then(|r| r.writer)
        && w.finish().is_err()
    {
        eprintln!("History persistence failed")
    }
}

