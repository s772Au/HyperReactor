//! Pure conversions from the legacy types. No legacy module is modified.
//!
//! Both conversions return the smallest configuration the legacy value
//! determines plus the list of fields that were lost or cannot be mapped.
//! The caller (T03) fills those in before the configuration is validated.

use std::fmt;

use super::config::{
    ConditionSpec, Edge, ExternalSpec, KERNEL_PROGRAM_ID, MacroRef, Policy, ProgramRef, RpmClass,
    SignalSpec, SourceKind, TargetKind, TriggerConfig,
};
use crate::programs::Policy as LegacyPolicy;
use crate::triggers::{Source as LegacySource, Target as LegacyTarget, Trigger as LegacyTrigger};

/// A legacy field that has no exact place in the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unmapped {
    /// Contract path of the field that stays unset or only approximates.
    pub field: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompatError {
    UnknownKind(String),
    UnknownRing(u8),
    MissingValue(&'static str),
    InvalidValue {
        field: &'static str,
        value: String,
        expected: &'static str,
    },
}

impl fmt::Display for CompatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKind(kind) => write!(f, "unknown route kind `{kind}`"),
            Self::UnknownRing(ring) => write!(f, "unknown ring {ring}"),
            Self::MissingValue(field) => write!(f, "missing `{field}`"),
            Self::InvalidValue {
                field,
                value,
                expected,
            } => write!(f, "`{field}` = {value}: expected {expected}"),
        }
    }
}

impl std::error::Error for CompatError {}

fn unmapped(field: &str, reason: &str) -> Unmapped {
    Unmapped {
        field: field.to_string(),
        reason: reason.to_string(),
    }
}

/// `triggers::Trigger` to the smallest `TriggerConfig`.
///
/// Absolute times in microseconds become milliseconds: instants are floored,
/// the period is rounded up so that it never gets shorter.
pub fn from_legacy_trigger(trigger: &LegacyTrigger) -> (TriggerConfig, Vec<Unmapped>) {
    let mut config = TriggerConfig::default();
    let mut lost = Vec::new();
    let llm = trigger.target == LegacyTarget::Llm;
    let periodic = matches!(trigger.source, LegacySource::Periodic { .. });

    match trigger.source {
        LegacySource::Once { at_us } => {
            config.source.kind = SourceKind::Once;
            config.source.at_ms = Some(at_us / 1000);
            if at_us % 1000 != 0 {
                lost.push(unmapped(
                    "source.at_ms",
                    "at_us 的微秒余数被截断为毫秒",
                ));
            }
        }
        LegacySource::Periodic {
            first_us,
            period_us,
        } => {
            config.source.kind = SourceKind::Periodic;
            config.source.first_ms = Some(first_us / 1000);
            config.source.period_ms = Some(period_us.get().div_ceil(1000));
            if first_us % 1000 != 0 {
                lost.push(unmapped(
                    "source.first_ms",
                    "first_us 的微秒余数被截断为毫秒",
                ));
            }
            if period_us.get() % 1000 != 0 {
                lost.push(unmapped(
                    "source.period_ms",
                    "period_us 不是整毫秒，向上取整为毫秒",
                ));
            }
        }
        LegacySource::Condition { cooldown_us } => {
            config.source.kind = SourceKind::Condition;
            config.source.condition = Some(ConditionSpec {
                r#ref: String::new(),
                edge: Edge::Rising,
                cooldown_ms: cooldown_us / 1000,
            });
            lost.push(unmapped(
                "source.condition.ref",
                "旧 Source::Condition 只有冷却时间，条件由宿主回调 Event::Condition(bool) 提供",
            ));
            if cooldown_us % 1000 != 0 {
                lost.push(unmapped(
                    "source.condition.cooldown_ms",
                    "cooldown_us 的微秒余数被截断为毫秒",
                ));
            }
        }
        LegacySource::Signal => {
            config.source.kind = SourceKind::Signal;
            config.source.signal = Some(SignalSpec {
                name: String::new(),
            });
            lost.push(unmapped(
                "source.signal.name",
                "旧 Source::Signal 按 Handle 寻址，没有信号名",
            ));
        }
        LegacySource::External => {
            config.source.kind = SourceKind::External;
            config.source.external = Some(ExternalSpec {
                channel: String::new(),
            });
            lost.push(unmapped(
                "source.external.channel",
                "旧 Source::External 没有通道名",
            ));
        }
    }

    match trigger.target {
        LegacyTarget::Llm => {}
        LegacyTarget::Program(id) => {
            config.target.kind = TargetKind::Program;
            config.target.program = Some(ProgramRef {
                id,
                version: None,
                function: String::new(),
            });
            lost.push(unmapped(
                "target.program.function",
                "旧 Target::Program 只有程序 ID，没有具名函数",
            ));
        }
        LegacyTarget::Function(f) => {
            config.target.kind = TargetKind::Program;
            config.target.program = Some(ProgramRef {
                id: f.program,
                version: None,
                function: String::new(),
            });
            lost.push(unmapped(
                "target.program.function",
                "旧 Target::Function 只有 (kernel, program, index)，函数名须经 Kernel::entry_name 解析；内核归属未校验",
            ));
        }
        LegacyTarget::Kernel(builtin) => {
            config.target.kind = TargetKind::Program;
            config.target.program = Some(ProgramRef {
                id: KERNEL_PROGRAM_ID,
                version: None,
                function: builtin.name().to_string(),
            });
        }
        LegacyTarget::Macro { id, version } => {
            config.target.kind = TargetKind::Macro;
            config.target.r#macro = Some(MacroRef { id, version });
        }
    }
    config.target.policy = match trigger.policy {
        None => Policy::Inherit,
        Some(LegacyPolicy::Ordered) => Policy::Ordered,
        Some(LegacyPolicy::Latest) => Policy::Latest,
        Some(LegacyPolicy::Parallel) => Policy::Parallel,
        Some(LegacyPolicy::Exclusive) => Policy::Exclusive,
    };

    // A one-shot source fires exactly once, whatever the legacy count said.
    config.limits.max_fires = Some(if matches!(trigger.source, LegacySource::Once { .. }) {
        1
    } else {
        trigger.max_fires.get()
    });
    // The browser host used u64::MAX for "never expires".
    config.limits.expires_at_us = (trigger.expires_us != u64::MAX).then_some(trigger.expires_us);
    config.limits.budget.rpm_class = if llm && periodic {
        RpmClass::Reserved
    } else {
        RpmClass::Shared
    };

    lost.push(unmapped(
        "context.anchor",
        "旧 Trigger 不携带前缀引用，前缀由 prompt::Recipe 绑定",
    ));
    lost.push(unmapped(
        "input.blocks",
        "注入块在 prompt::Recipe 里（Text / Feed / Timing / Tools），不在 Trigger 上",
    ));
    lost.push(unmapped(
        "capture.feeds",
        "旧 prompt::Feed 只有 id、kind、pre_roll_us，没有窗口、编码与 ROI",
    ));
    lost.push(unmapped(
        "inference",
        "旧 Trigger 不携带推理配置，inference::Profile 在内核 Slot 上",
    ));
    (config, lost)
}

/// Structural mirror of the private `browser::Route` (`kernel/src/browser.rs`).
#[cfg(feature = "browser-host")]
pub mod route {
    use super::{CompatError, Unmapped, unmapped};
    use crate::inference::Effort as LegacyEffort;
    use serde::Deserialize;
    use serde_json::{Map, Value, json};
    use std::fmt;

    use crate::contract::config::{
        BlockKind, BlockSpec, BlockSpec as Block, Effort, FeedSpec, FeedWindow, LatestWindow,
        Ring, RpmClass, Scale, SourceKind, TriggerConfig,
    };

    /// Same field names, types and defaults as the browser host's route.
    #[derive(Debug, Clone, PartialEq, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct BrowserRoute {
        pub kind: String,
        #[serde(default)]
        pub program: bool,
        #[serde(default)]
        pub macro_only: bool,
        pub actions: Option<Vec<String>>,
        pub ring: u8,
        pub query: Option<String>,
        pub source: Option<usize>,
        pub period_ms: Option<u64>,
        pub pre_ms: u64,
        pub frames: usize,
        pub ttl_ms: u64,
        pub rewind_after: Option<usize>,
        pub effort: LegacyEffort,
        pub follow: bool,
    }

    impl BrowserRoute {
        /// Field name and type of the mirror, for the drift test against the
        /// private struct in `kernel/src/browser.rs`.
        pub const FIELDS: &'static [(&'static str, &'static str)] = &[
            ("kind", "String"),
            ("program", "bool"),
            ("macro_only", "bool"),
            ("actions", "Option<Vec<String>>"),
            ("ring", "u8"),
            ("query", "Option<String>"),
            ("source", "Option<usize>"),
            ("period_ms", "Option<u64>"),
            ("pre_ms", "u64"),
            ("frames", "usize"),
            ("ttl_ms", "u64"),
            ("rewind_after", "Option<usize>"),
            ("effort", "Effort"),
            ("follow", "bool"),
        ];

        /// Serde attributes of the struct, for the drift test.
        pub const SERDE_ATTRS: &'static str = "deny_unknown_fields";

        /// Serde attributes per field, for the drift test.
        pub const FIELD_ATTRS: &'static [(&'static str, &'static str)] =
            &[("program", "default"), ("macro_only", "default")];

        pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
            serde_json::from_str(text)
        }
    }

    fn invalid(field: &'static str, value: impl fmt::Display, expected: &'static str) -> CompatError {
        CompatError::InvalidValue {
            field,
            value: value.to_string(),
            expected,
        }
    }

    /// `browser::Route` to a `TriggerConfig` plus everything that was lost.
    ///
    /// The route's blocks are rebuilt as the legacy recipe bound them: an
    /// empty text slot, a timing block and the frame feed.
    pub fn from_browser_route(
        route: &BrowserRoute,
    ) -> Result<(TriggerConfig, Vec<Unmapped>), CompatError> {
        let mut config = TriggerConfig::default();
        let mut lost = Vec::new();

        if !(1..=8).contains(&route.frames) {
            return Err(invalid("frames", route.frames, "1..=8"));
        }
        if route.pre_ms > 10_000 {
            return Err(invalid("pre_ms", route.pre_ms, "0..=10000"));
        }
        if !(1..=30_000).contains(&route.ttl_ms) {
            return Err(invalid("ttl_ms", route.ttl_ms, "1..=30000"));
        }
        if let Some(n) = route.rewind_after
            && !(1..=100).contains(&n)
        {
            return Err(invalid("rewind_after", n, "1..=100"));
        }

        config.identity.ring = match route.ring {
            0 => Ring::System,
            1 => Ring::Supervisor,
            2 => Ring::Reactor,
            other => return Err(CompatError::UnknownRing(other)),
        };

        match route.kind.as_str() {
            "periodic" => {
                let period = route.period_ms.ok_or(CompatError::MissingValue("period_ms"))?;
                if period == 0 {
                    return Err(invalid("period_ms", period, "at least 1"));
                }
                config.source.kind = SourceKind::Periodic;
                config.source.period_ms = Some(period);
                // The browser host registered first_us = 0: due as soon as possible.
                config.source.first_ms = Some(0);
                config.limits.budget.rpm_class = RpmClass::Reserved;
            }
            "signal" => {
                config.source.kind = SourceKind::Signal;
                config.source.signal = Some(super::SignalSpec {
                    name: route.source.map(|i| format!("lane:{i}")).unwrap_or_default(),
                });
                if route.source.is_some() {
                    lost.push(unmapped(
                        "source.signal.name",
                        "Route.source 是宿主 lane 下标，契约用信号名；这里写成 lane:<下标>，须由宿主解析",
                    ));
                } else {
                    lost.push(unmapped(
                        "source.signal.name",
                        "Route 没有给出信号来源，契约需要信号名",
                    ));
                }
            }
            "change" => {
                config.source.kind = SourceKind::Condition;
                config.source.condition = Some(super::ConditionSpec {
                    r#ref: String::new(),
                    edge: super::Edge::Rising,
                    cooldown_ms: 0,
                });
                lost.push(unmapped(
                    "source.condition.ref",
                    "Route.kind=change 的条件由宿主回调提供（browser.rs:839–842），契约需要具名条件来源",
                ));
            }
            "query" => {
                if route.query.is_none() {
                    return Err(CompatError::MissingValue("query"));
                }
                config.source.kind = SourceKind::Condition;
                config.source.condition = Some(super::ConditionSpec {
                    r#ref: "sql".to_string(),
                    edge: super::Edge::Rising,
                    cooldown_ms: 0,
                });
            }
            "event" | "voice" | "bridge" => {
                config.source.kind = SourceKind::External;
                config.source.external = Some(super::ExternalSpec {
                    channel: route.kind.clone(),
                });
                if route.kind == "voice" {
                    config.limits.budget.rpm_class = RpmClass::Voice;
                }
            }
            other => return Err(CompatError::UnknownKind(other.to_string())),
        }

        // Fields the kind does not use are dropped; say so.
        if route.kind != "periodic" && route.period_ms.is_some() {
            lost.push(unmapped(
                "Route.period_ms",
                "Route.period_ms 只对 kind=periodic 有效，此路由未使用",
            ));
        }
        if route.source.is_some() && !matches!(route.kind.as_str(), "signal" | "query") {
            lost.push(unmapped(
                "Route.source",
                "Route.source 是来源 lane 下标，只对 kind=signal 与 kind=query 有效，此路由未使用",
            ));
        }

        // The legacy recipe: empty text slot, timing, frame feed with pre-roll.
        config.input.blocks = vec![
            Block {
                kind: BlockKind::Text,
                ..Default::default()
            },
            Block {
                kind: BlockKind::Timing,
                ..Default::default()
            },
            Block {
                kind: BlockKind::Video,
                source: Some("feed:2".to_string()),
                preroll_ms: route.pre_ms,
                ..Default::default()
            },
        ];
        if let Some(sql) = &route.query {
            let mut params = Map::new();
            params.insert("query".to_string(), Value::String(sql.clone()));
            if let Some(from) = route.source {
                params.insert("from".to_string(), json!(from));
            }
            config.input.blocks.push(BlockSpec {
                kind: BlockKind::Sql,
                source: Some("sql:query".to_string()),
                params,
                ..Default::default()
            });
            if route.source.is_none() {
                lost.push(unmapped(
                    "input.blocks[*].params.from",
                    "旧 SqlProgram 绑定一个来源 lane（browser.rs:427–431），契约没有跨 Trigger 绑定字段",
                ));
            }
        }
        lost.push(unmapped(
            "input.blocks",
            "旧文本 Feed（id 1）每轮由宿主提供场景文本，契约的 text 块是静态文本；未映射",
        ));

        config.capture.feeds = vec![FeedSpec {
            id: 2,
            scale: Scale::Device,
            window: FeedWindow {
                latest: Some(LatestWindow {
                    count: route.frames as u32,
                    max_age_ms: 1000,
                }),
                ..Default::default()
            },
            ..Default::default()
        }];

        if route.program {
            lost.push(unmapped(
                "target.kind",
                "Route.program 只启用托管 worker 服务（browser.rs:385），路由本身仍注册为 Target::Llm；契约的 program 目标需要 program.id 与 function",
            ));
        }
        if route.macro_only {
            lost.push(unmapped(
                "output",
                "Route.macro_only 只是 Ring 2 纯执行标记（browser.rs:216 仅校验 ring），契约用 output.actions / macros / lifecycle / free_text 表达",
            ));
        }
        if let Some(actions) = &route.actions {
            config.output.actions = actions.clone();
            lost.push(unmapped(
                "output.actions",
                "Route.actions 是程序方法的调用授权（set_call_grant，browser.rs:365），契约的 output.actions 是输出声明；实际授权由权限层重建",
            ));
        }

        config.context.follow = route.follow;
        config.context.rewind_after = route.rewind_after.map(|n| n as u64);
        config.validity.max_age_ms = Some(route.ttl_ms);
        lost.push(unmapped(
            "validity.max_age_ms",
            "Route.ttl_ms 在浏览器宿主里只做范围校验和展示（browser.rs:239、670），没有接入调度；按审计 A04 的解释映射到动作年龄上限",
        ));
        config.inference.effort = match route.effort {
            LegacyEffort::None => Effort::None,
            LegacyEffort::Low => Effort::Low,
            LegacyEffort::Medium => Effort::Medium,
            LegacyEffort::High => Effort::High,
            LegacyEffort::Xhigh => Effort::Xhigh,
            LegacyEffort::Max => Effort::Max,
        };
        lost.push(unmapped(
            "limits",
            "旧浏览器宿主用试验级 budget 作每路 max_fires（browser.rs:283），Route 本身不带；须补上 limits.max_fires 或 limits.expires_at_us",
        ));

        Ok((config, lost))
    }
}
