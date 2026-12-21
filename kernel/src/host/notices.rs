//! Host-generated volatile notices: the model-visible monotonic clock,
//! the Grace anti-mis-stop reminder and the periodic Trigger aging warning.
//!
//! Everything here is Host policy, not editable Trigger configuration. The
//! notices are appended to the final outgoing request only; the committed
//! suffix, CachePoint and archive never receive them.

use serde::{Deserialize, Serialize};

use crate::contract::config::{RenewMode, SourceKind};
use crate::contract::state::Status;

/// Host policy for periodic aging notices. The bounds are advisory only;
/// changing them cannot grant a Trigger extra fires or lifetime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NoticeConfig {
    /// Warn once the remaining fires are at most this many (default 3).
    pub aging_fire_remaining: u64,
    /// Warn once this percentage of max_fires has been used (default 75).
    pub aging_fire_used_pct: u64,
    /// Warn once the remaining TTL is at most this many ms (default 3000).
    pub aging_ttl_ms: u64,
}

impl Default for NoticeConfig {
    fn default() -> Self {
        Self {
            aging_fire_remaining: 3,
            aging_fire_used_pct: 75,
            aging_ttl_ms: 3000,
        }
    }
}

/// The model-visible monotonic clock, in milliseconds floored from Host
/// microseconds (`at_ms` has the same unit). Never read system wall time.
pub fn clock_notice(now_us: u64) -> String {
    format!("[HR_CLOCK] now_ms={}", now_us / 1000)
}

/// The one anti-mis-stop text injected on an actual Grace confirmation round.
/// It deliberately never promises that renew adds fires or lifetime.
pub fn grace_text() -> &'static str {
    "[SYS_GRACE] Host notice: this is the only confirmation round before the host automatically stops the Trigger on silence. If your task is complete, explicitly call `tg stop`; otherwise continue with an action or renew. Do not repeat side effects already performed. Renew does not add fires or lifetime."
}

/// The immutable snapshot used to render an aging warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgingSnapshot {
    pub id: String,
    /// Completed fires before this round; the current in-flight round is not counted yet.
    pub used: u64,
    /// `None` means unbounded by max_fires.
    pub max_fires: Option<u64>,
    /// Fires remaining including the current round; `None` when unbounded.
    pub remaining: Option<u64>,
    /// Remaining lifetime in milliseconds, floored. `None` when there is no finite expiry.
    pub ttl_ms: Option<u64>,
    pub renew_mode: RenewMode,
}

/// Render one aging line. Threshold eligibility is decided by [`aging_for`];
/// this function only formats a snapshot that already qualifies.
pub fn aging_text(snapshot: &AgingSnapshot) -> String {
    let max = snapshot
        .max_fires
        .map_or_else(|| "unbounded".to_owned(), |n| n.to_string());
    let remaining = snapshot
        .remaining
        .map_or_else(|| "unbounded".to_owned(), |n| n.to_string());
    let ttl = snapshot
        .ttl_ms
        .map_or_else(|| "none".to_owned(), |n| n.to_string());
    let advice = match snapshot.renew_mode {
        RenewMode::Auto => {
            "No renewal is needed; this Trigger stops automatically when fires or TTL run out. If finished call tg stop/delete; otherwise continue."
        }
        RenewMode::Once => {
            "If finished call tg stop/delete; otherwise continue with an action."
        }
        RenewMode::Explicit => {
            "If finished call tg stop/delete. If still needed, use a permitted tg extend/reincarnate/new. Current renew does not add max_fires or TTL."
        }
    };
    format!(
        "[TG_AGING] id={} fires={}/{} remaining={} ttl_ms={} -> {}",
        snapshot.id, snapshot.used, max, remaining, ttl, advice
    )
}

/// Whether a periodic round should carry an aging line. Eligibility is:
/// non-once periodic, enabled, bounded, currently running (not Grace, paused,
/// terminal or draining), at/after a fire threshold, and/or with a finite
/// expiry at/below the TTL threshold. Legacy or clock-less rounds never fire.
pub fn aging_for(
    config: Option<&crate::contract::config::TriggerConfig>,
    state: Option<&crate::contract::TriggerState>,
    grace: bool,
    now_us: Option<u64>,
    id: &str,
    policy: &NoticeConfig,
) -> Option<String> {
    if grace {
        return None;
    }
    let config = config?;
    let state = state?;
    let now = now_us?;
    if config.source.kind != SourceKind::Periodic
        || !config.lifecycle.enabled
        || config.lifecycle.renew_mode == RenewMode::Once
        || state.status() != Status::Running
    {
        return None;
    }
    let max = config.limits.max_fires.map(u64::from);
    // A periodic source with at most one fire does not have a multi-round
    // aging profile; one-shot sources are excluded above.
    if max.is_some_and(|n| n <= 1) {
        return None;
    }
    let expiry = config.limits.expires_at_us;
    // A finite expiry already reached makes the Trigger expired even if its
    // state has not yet been swept to Expired. Expiry takes precedence over
    // any fire-count threshold: never emit an aging warning (and never render
    // a finite expiry as `ttl_ms=none`) at or after the deadline.
    if expiry.is_some_and(|at| now >= at) {
        return None;
    }
    if max.is_none() && expiry.is_none() {
        return None;
    }
    let used = state.fires().saturating_sub(1);
    let remaining = max.map(|n| n.saturating_sub(used));
    let ttl_us = expiry.and_then(|at| at.checked_sub(now).filter(|left| *left > 0));
    let ttl_ms = ttl_us.map(|left| left / 1000);
    let fire_due = remaining.is_some_and(|r| r <= policy.aging_fire_remaining)
        || max.is_some_and(|m| used.saturating_mul(100) >= m.saturating_mul(policy.aging_fire_used_pct));
    let ttl_due = ttl_us.is_some_and(|left| left <= policy.aging_ttl_ms.saturating_mul(1000));
    if !fire_due && !ttl_due {
        return None;
    }
    Some(aging_text(&AgingSnapshot {
        id: id.to_owned(),
        used,
        max_fires: max,
        remaining,
        ttl_ms,
        renew_mode: config.lifecycle.renew_mode,
    }))
}

/// Every volatile line for this final request: clock always, then exactly one
/// of Grace or Aging (Grace takes precedence and suppresses Aging).
pub fn round_notice(host: &super::Host, round: &super::round::RoundState, now: u64) -> String {
    let mut lines = vec![clock_notice(now)];
    let grace = round.turn.as_ref().is_some_and(|turn| turn.is_grace());
    if grace {
        lines.push(grace_text().to_owned());
    } else if let Some(aging) = aging_for(
        round.config.as_deref(),
        host.kernel().state(round.source).as_ref(),
        false,
        Some(now),
        &host.trigger_label(round.source),
        &host.config().notices,
    ) {
        lines.push(aging);
    }
    lines.join("\n")
}

/// Append the volatile notice text to the final request's trailing user
/// message only. The request owns its input; no round suffix or CachePoint
/// is touched. If the request has no trailing user message, add one so all
/// three protocols can see the notice.
pub fn append_to_request(request: &mut crate::transport::ModelRequest, text: &str) {
    use serde_json::{Value, json};
    let part = json!({"type":"input_text","text":text});
    if let Some(Value::Object(last)) = request.input.last_mut()
        && last.get("role").and_then(Value::as_str) == Some("user")
        && let Some(Value::Array(content)) = last.get_mut("content")
    {
        content.push(part);
        return;
    }
    request.input.push(json!({"role":"user","content":[part]}));
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{TriggerConfig, config::RpmClass, state::{StateParts, Status, TriggerState}};

    fn periodic(max: Option<u32>, expiry: Option<u64>) -> TriggerConfig {
        let mut config = TriggerConfig::default();
        config.source.kind = SourceKind::Periodic;
        config.source.period_ms = Some(1_000);
        config.limits.max_fires = max;
        config.limits.expires_at_us = expiry;
        config.limits.budget.rpm_class = RpmClass::Reserved;
        config
    }
    fn state(fires: u64, status: Status) -> TriggerState {
        TriggerState::new(StateParts { fires, status, remaining_fires: None, ..Default::default() })
    }

    #[test]
    fn clock_floors_microseconds_to_milliseconds() {
        assert_eq!(clock_notice(0), "[HR_CLOCK] now_ms=0");
        assert_eq!(clock_notice(999), "[HR_CLOCK] now_ms=0");
        assert_eq!(clock_notice(1_234_567), "[HR_CLOCK] now_ms=1234");
        assert_eq!(clock_notice(1_234_999), "[HR_CLOCK] now_ms=1234");
        assert_eq!(clock_notice(1_235_000), "[HR_CLOCK] now_ms=1235");
    }

    #[test]
    fn notice_defaults_are_the_documented_host_policy() {
        let config = NoticeConfig::default();
        assert_eq!(config.aging_fire_remaining, 3);
        assert_eq!(config.aging_fire_used_pct, 75);
        assert_eq!(config.aging_ttl_ms, 3000);
        let parsed: NoticeConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, config);
    }

    #[test]
    fn grace_text_covers_the_anti_misstop_points_without_promising_renew_adds() {
        let grace = grace_text();
        for needle in ["only confirmation round", "automatically stops", "tg stop", "otherwise continue", "renew", "does not add fires or lifetime", "Do not repeat"] {
            assert!(grace.contains(needle), "{needle}");
        }
        assert!(!grace.contains("only confirmation round before the host automatically stops" ) || grace.contains("silence"));
    }

    #[test]
    fn aging_text_handles_bounded_and_unbounded_fields() {
        let bounded = aging_text(&AgingSnapshot { id: "T4".into(), used: 2, max_fires: Some(5), remaining: Some(3), ttl_ms: Some(1234), renew_mode: RenewMode::Explicit });
        assert!(bounded.starts_with("[TG_AGING] id=T4 fires=2/5 remaining=3 ttl_ms=1234 -> "));
        assert!(bounded.contains("extend/reincarnate/new"));
        assert!(bounded.contains("renew does not add"));
        let unbounded = aging_text(&AgingSnapshot { id: "T9".into(), used: 0, max_fires: None, remaining: None, ttl_ms: Some(2000), renew_mode: RenewMode::Auto });
        assert!(unbounded.contains("fires=0/unbounded remaining=unbounded ttl_ms=2000"));
        let no_expiry = aging_text(&AgingSnapshot { id: "T1".into(), used: 4, max_fires: Some(5), remaining: Some(1), ttl_ms: None, renew_mode: RenewMode::Auto });
        assert!(no_expiry.contains("ttl_ms=none"));
    }

    #[test]
    fn fire_thresholds_warn_from_the_third_request_of_a_max_five_periodic_trigger() {
        let config = periodic(Some(5), Some(100_000_000));
        let policy = NoticeConfig::default();
        for fires in 1..=2 {
            let s = state(fires, Status::Running);
            assert!(aging_for(Some(&config), Some(&s), false, Some(1_000_000), "T1", &policy).is_none(), "fires={fires}");
        }
        for (fires, expected) in [(3u64, "fires=2/5 remaining=3"), (4, "fires=3/5 remaining=2"), (5, "fires=4/5 remaining=1")] {
            let s = state(fires, Status::Running);
            let line = aging_for(Some(&config), Some(&s), false, Some(1_000_000), "T1", &policy).expect("warning");
            assert!(line.contains(expected), "{line}");
            assert!(line.contains("ttl_ms="));
        }
    }

    #[test]
    fn used_percentage_can_trigger_without_the_remaining_threshold() {
        let config = periodic(Some(10), None);
        let policy = NoticeConfig { aging_fire_remaining: 0, aging_fire_used_pct: 75, aging_ttl_ms: 3000 };
        // used = fires-1 = 7/10 = 70%: below 75%, remaining 3 > 0. No warning.
        assert!(aging_for(Some(&config), Some(&state(8, Status::Running)), false, Some(1_000), "T1", &policy).is_none());
        // used = 8/10 = 80%: warning.
        let line = aging_for(Some(&config), Some(&state(9, Status::Running)), false, Some(1_000), "T1", &policy).expect("used pct warning");
        assert!(line.contains("fires=8/10 remaining=2"));
        assert!(line.contains("ttl_ms=none"), "no fake TTL when unbounded by time: {line}");
    }

    #[test]
    fn ttl_threshold_is_inclusive_at_3000ms_and_only_fires_with_a_stable_clock() {
        let base = 10_000_000u64;
        let policy = NoticeConfig::default();
        let config = periodic(Some(100), Some(base + 3_001_000));
        assert!(aging_for(Some(&config), Some(&state(1, Status::Running)), false, Some(base), "T1", &policy).is_none(), "3001ms is before threshold");
        let config = periodic(Some(100), Some(base + 3_000_000));
        let line = aging_for(Some(&config), Some(&state(1, Status::Running)), false, Some(base), "T1", &policy).expect("3000ms inclusive");
        assert!(line.contains("ttl_ms=3000"), "{line}");
        assert!(aging_for(Some(&config), Some(&state(1, Status::Running)), false, None, "T1", &policy).is_none(), "clock-less: no fake TTL");
        let config = periodic(Some(100), Some(base + 2_999_999));
        let line = aging_for(Some(&config), Some(&state(1, Status::Running)), false, Some(base), "T1", &policy).expect("below threshold");
        assert!(line.contains("ttl_ms=2999"), "{line}");
        let config = periodic(Some(100), Some(base));
        assert!(aging_for(Some(&config), Some(&state(1, Status::Running)), false, Some(base), "T1", &policy).is_none(), "expired at deadline");
    }

    #[test]
    fn expired_finite_ttl_with_fire_due_is_silent_at_and_after_expiry_but_warns_one_microsecond_before() {
        let expiry = 10_100_000u64;
        let policy = NoticeConfig::default();
        let config = periodic(Some(5), Some(expiry));
        for fires in [3u64, 4, 5] {
            let s = state(fires, Status::Running);
            let used = fires - 1;
            let remaining = 5 - used;
            let before = aging_for(Some(&config), Some(&s), false, Some(expiry - 1), "T1", &policy)
                .unwrap_or_else(|| panic!("1us before expiry still warns for fires={fires}"));
            assert!(before.contains(&format!("fires={used}/5 remaining={remaining}")), "{before}");
            assert!(before.contains("ttl_ms=0"), "1us before expiry floors to ttl_ms=0: {before}");
            assert!(!before.contains("ttl_ms=none"), "finite ttl is not none before expiry: {before}");
            for now in [expiry, expiry + 1, expiry + 1_000_000] {
                assert!(
                    aging_for(Some(&config), Some(&s), false, Some(now), "T1", &policy).is_none(),
                    "fires={fires} at/after finite expiry now={now} must be silent"
                );
            }
        }
        // Isolate the used>=75% branch from the remaining<=3 branch: a max10
        // Trigger at fires=9 has used 8/10=80%, while remaining=2 and policy
        // remaining threshold is 0. Before expiry it still warns with ttl_ms=0;
        // at/after expiry the same fire_due state must return None.
        let pct_policy = NoticeConfig { aging_fire_remaining: 0, aging_fire_used_pct: 75, aging_ttl_ms: 3000 };
        let pct_config = periodic(Some(10), Some(expiry));
        let pct_state = state(9, Status::Running);
        let before = aging_for(Some(&pct_config), Some(&pct_state), false, Some(expiry - 1), "T9", &pct_policy)
            .expect("used 80% with 1us TTL warns before expiry");
        assert!(before.contains("fires=8/10 remaining=2 ttl_ms=0"), "{before}");
        assert!(aging_for(Some(&pct_config), Some(&pct_state), false, Some(expiry), "T9", &pct_policy).is_none(), "used>=75% cannot bypass reached finite expiry");
        assert!(aging_for(Some(&pct_config), Some(&pct_state), false, Some(expiry + 5_000), "T9", &pct_policy).is_none(), "already-expired finite TTL is silent");
    }
    #[test]
    fn aging_suppresses_once_periodic_single_fire_grace_paused_terminal_and_other_sources() {
        let policy = NoticeConfig::default();
        let config = periodic(Some(5), Some(100_000_000));
        let s = state(3, Status::Running);
        assert!(aging_for(Some(&config), Some(&s), true, Some(1_000_000), "T1", &policy).is_none(), "Grace");
        assert!(aging_for(Some(&config), Some(&s), false, Some(1_000_000), "T1", &policy).is_some());
        for status in [Status::Paused, Status::PendingGrace, Status::InGrace, Status::Draining, Status::Exhausted, Status::Expired, Status::Revoked] {
            assert!(aging_for(Some(&config), Some(&state(3, status)), false, Some(1_000_000), "T1", &policy).is_none(), "{status:?}");
        }
        let mut once = periodic(Some(5), Some(100_000_000));
        once.source.kind = SourceKind::Once;
        assert!(aging_for(Some(&once), Some(&s), false, Some(1_000_000), "T1", &policy).is_none());
        let one = periodic(Some(1), Some(100_000_000));
        assert!(aging_for(Some(&one), Some(&s), false, Some(1_000_000), "T1", &policy).is_none());
        for kind in [SourceKind::External, SourceKind::Signal, SourceKind::Condition] {
            let mut other = periodic(Some(5), Some(100_000_000));
            other.source.kind = kind;
            assert!(aging_for(Some(&other), Some(&s), false, Some(1_000_000), "T1", &policy).is_none(), "{kind:?}");
        }
        let mut disabled = periodic(Some(5), Some(100_000_000));
        disabled.lifecycle.enabled = false;
        assert!(aging_for(Some(&disabled), Some(&s), false, Some(1_000_000), "T1", &policy).is_none());
        let mut once_mode = periodic(Some(5), Some(100_000_000));
        once_mode.lifecycle.renew_mode = RenewMode::Once;
        assert!(aging_for(Some(&once_mode), Some(&s), false, Some(1_000_000), "T1", &policy).is_none());
        assert!(aging_for(None, Some(&s), false, Some(1_000_000), "T1", &policy).is_none());
        assert!(aging_for(Some(&config), None, false, Some(1_000_000), "T1", &policy).is_none());
    }

    #[test]
    fn auto_and_explicit_advice_are_distinct_and_unbounded_fire_ttl_only_still_warns() {
        let mut auto = periodic(None, Some(12_000_000));
        auto.lifecycle.renew_mode = RenewMode::Auto;
        let policy = NoticeConfig::default();
        let line = aging_for(Some(&auto), Some(&state(1, Status::Running)), false, Some(10_000_000), "T2", &policy).expect("TTL-only warning");
        assert!(line.contains("no renewal is needed") || line.contains("No renewal is needed"), "{line}");
        assert!(line.contains("stops automatically"));
        assert!(line.contains("ttl_ms=2000"));
        assert!(line.contains("fires=0/unbounded remaining=unbounded"));
        let mut explicit = auto.clone();
        explicit.lifecycle.renew_mode = RenewMode::Explicit;
        let explicit_line = aging_for(Some(&explicit), Some(&state(1, Status::Running)), false, Some(10_000_000), "T2", &policy).unwrap();
        assert!(explicit_line.contains("extend/reincarnate/new"));
        assert!(!explicit_line.contains("No renewal is needed"));
    }
}