//! Policy: the serializable rule switches and lists that the engine applies.
//!
//! The default is least privilege. Every rule that can fire denies, except the
//! few that ask for a human first. A rule that is missing from the map is not
//! off: it keeps its default mode, so a partial configuration can only tighten
//! what it names.
use super::redact::Redaction;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::BTreeMap;

/// One rule of the engine. The id is stable and is what tests and audit
/// records refer to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    SceneUnknown,
    UrlScheme,
    UrlUserinfo,
    UrlIpLiteral,
    UrlPort,
    UrlHostDenied,
    UrlHostNotAllowed,
    UrlLookalike,
    UrlMalformed,
    SceneNotForeground,
    TitleMismatch,
    EpochMismatch,
    RevisionMismatch,
    UnexpectedNavigation,
    CrossOrigin,
    StaleScene,
    DialogOpen,
    CapabilityMissing,
    ScopeHost,
    OutOfViewport,
    TargetIdentity,
    HitTestFailed,
    HitTestMissing,
    UnidentifiedTarget,
    PasswordField,
    FileChooser,
    Download,
    IrreversibleAction,
    ScopeRisk,
    SensitivePayload,
    UrlBrandConcat,
}

/// What the engine does when a rule's condition holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The rule is disabled. An effect that only trips this rule is allowed.
    Off,
    /// A human must approve this exact effect before it is submitted.
    Confirm,
    /// The effect is rejected.
    #[default]
    Deny,
}

impl Rule {
    pub const ALL: &'static [Self] = &[
        Self::SceneUnknown,
        Self::UrlScheme,
        Self::UrlUserinfo,
        Self::UrlIpLiteral,
        Self::UrlPort,
        Self::UrlHostDenied,
        Self::UrlHostNotAllowed,
        Self::UrlLookalike,
        Self::UrlMalformed,
        Self::SceneNotForeground,
        Self::TitleMismatch,
        Self::EpochMismatch,
        Self::RevisionMismatch,
        Self::UnexpectedNavigation,
        Self::CrossOrigin,
        Self::StaleScene,
        Self::DialogOpen,
        Self::CapabilityMissing,
        Self::ScopeHost,
        Self::OutOfViewport,
        Self::TargetIdentity,
        Self::HitTestFailed,
        Self::HitTestMissing,
        Self::UnidentifiedTarget,
        Self::PasswordField,
        Self::FileChooser,
        Self::Download,
        Self::IrreversibleAction,
        Self::ScopeRisk,
        Self::SensitivePayload,
        Self::UrlBrandConcat,
    ];

    /// Stable identifier, for example `S07`.
    pub const fn id(self) -> &'static str {
        match self {
            Self::SceneUnknown => "S00",
            Self::UrlScheme => "S01",
            Self::UrlUserinfo => "S02",
            Self::UrlIpLiteral => "S03",
            Self::UrlPort => "S04",
            Self::UrlHostDenied => "S05",
            Self::UrlHostNotAllowed => "S06",
            Self::UrlLookalike => "S07",
            Self::UrlMalformed => "S08",
            Self::SceneNotForeground => "S09",
            Self::TitleMismatch => "S10",
            Self::EpochMismatch => "S11",
            Self::RevisionMismatch => "S12",
            Self::UnexpectedNavigation => "S13",
            Self::CrossOrigin => "S14",
            Self::StaleScene => "S15",
            Self::DialogOpen => "S16",
            Self::CapabilityMissing => "S17",
            Self::ScopeHost => "S18",
            Self::OutOfViewport => "S19",
            Self::TargetIdentity => "S20",
            Self::HitTestFailed => "S21",
            Self::HitTestMissing => "S22",
            Self::UnidentifiedTarget => "S23",
            Self::PasswordField => "S24",
            Self::FileChooser => "S25",
            Self::Download => "S26",
            Self::IrreversibleAction => "S27",
            Self::ScopeRisk => "S28",
            Self::SensitivePayload => "S29",
            Self::UrlBrandConcat => "S30",
        }
    }

    /// The name used in serialized policies. Matches the serde representation.
    pub const fn name(self) -> &'static str {
        match self {
            Self::SceneUnknown => "scene_unknown",
            Self::UrlScheme => "url_scheme",
            Self::UrlUserinfo => "url_userinfo",
            Self::UrlIpLiteral => "url_ip_literal",
            Self::UrlPort => "url_port",
            Self::UrlHostDenied => "url_host_denied",
            Self::UrlHostNotAllowed => "url_host_not_allowed",
            Self::UrlLookalike => "url_lookalike",
            Self::UrlMalformed => "url_malformed",
            Self::SceneNotForeground => "scene_not_foreground",
            Self::TitleMismatch => "title_mismatch",
            Self::EpochMismatch => "epoch_mismatch",
            Self::RevisionMismatch => "revision_mismatch",
            Self::UnexpectedNavigation => "unexpected_navigation",
            Self::CrossOrigin => "cross_origin",
            Self::StaleScene => "stale_scene",
            Self::DialogOpen => "dialog_open",
            Self::CapabilityMissing => "capability_missing",
            Self::ScopeHost => "scope_host",
            Self::OutOfViewport => "out_of_viewport",
            Self::TargetIdentity => "target_identity",
            Self::HitTestFailed => "hit_test_failed",
            Self::HitTestMissing => "hit_test_missing",
            Self::UnidentifiedTarget => "unidentified_target",
            Self::PasswordField => "password_field",
            Self::FileChooser => "file_chooser",
            Self::Download => "download",
            Self::IrreversibleAction => "irreversible_action",
            Self::ScopeRisk => "scope_risk",
            Self::SensitivePayload => "sensitive_payload",
            Self::UrlBrandConcat => "url_brand_concat",
        }
    }

    /// The mode a rule has when a policy does not name it.
    pub const fn default_mode(self) -> Mode {
        match self {
            Self::IrreversibleAction | Self::SensitivePayload | Self::UrlBrandConcat => {
                Mode::Confirm
            }
            _ => Mode::Deny,
        }
    }

    /// One-line statement of the condition, in English. `docs/SECURITY.md`
    /// carries the same list in Chinese.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::SceneUnknown => {
                "scene URL is unknown and the effect changes page state or sends data out"
            }
            Self::UrlScheme => "URL scheme is outside the allowed list",
            Self::UrlUserinfo => "URL authority carries userinfo before the host",
            Self::UrlIpLiteral => "URL host is an IP literal, a numeric form or a loopback name",
            Self::UrlPort => "URL names a port outside the allowed list",
            Self::UrlHostDenied => "URL host matches the denied list",
            Self::UrlHostNotAllowed => "allowed list is not empty and the URL host matches none of it",
            Self::UrlLookalike => "URL host imitates a protected domain or uses punycode",
            Self::UrlMalformed => "URL cannot be parsed unambiguously",
            Self::SceneNotForeground => "scene is not both foreground and visible",
            Self::TitleMismatch => "title pattern is set and the scene title does not match it",
            Self::EpochMismatch => "effect epoch differs from the scene epoch",
            Self::RevisionMismatch => "effect revision differs from the scene revision",
            Self::UnexpectedNavigation => "navigation without a user action separates the effect from the current scene",
            Self::CrossOrigin => "effect was planned on a different origin than the current scene",
            Self::StaleScene => "effect was planned on a different URL of the same origin",
            Self::DialogOpen => "a dialog or popup is open over the scene",
            Self::CapabilityMissing => "Trigger lacks a capability bit the effect needs",
            Self::ScopeHost => "scene host is outside the hosts the Trigger is scoped to",
            Self::OutOfViewport => "pointer coordinates fall outside the viewport",
            Self::TargetIdentity => "element metadata is missing or names another object",
            Self::HitTestFailed => "hit test shows the target is covered, moved, hidden or detached",
            Self::HitTestMissing => "element-bound pointer effect carries no hit test",
            Self::UnidentifiedTarget => "click or fill names no element",
            Self::PasswordField => "effect would write text into a password field",
            Self::FileChooser => "effect would act on a file input",
            Self::Download => "effect would activate a download",
            Self::IrreversibleAction => "effect is classified as irreversible",
            Self::ScopeRisk => "effect risk exceeds the ceiling of the Trigger's scope",
            Self::SensitivePayload => "effect text carries a secret pattern",
            Self::UrlBrandConcat => {
                "URL host is a protected brand followed by a deceptive word without a separator"
            }
        }
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.id(), self.name())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HostPatternKind {
    Any,
    Exact,
    Subdomains,
}

/// A host list entry. `example.com` matches that host only, `.example.com`
/// and `*.example.com` match its subdomains, `*` matches every host.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostPattern {
    kind: HostPatternKind,
    host: String,
}

impl HostPattern {
    pub fn any() -> Self {
        Self {
            kind: HostPatternKind::Any,
            host: String::new(),
        }
    }

    pub fn exact(host: &str) -> Option<Self> {
        let host = normalize_host(host);
        if valid_host(&host) {
            Some(Self {
                kind: HostPatternKind::Exact,
                host,
            })
        } else {
            None
        }
    }

    pub fn subdomains(domain: &str) -> Option<Self> {
        let host = normalize_host(domain);
        if valid_host(&host) {
            Some(Self {
                kind: HostPatternKind::Subdomains,
                host,
            })
        } else {
            None
        }
    }

    pub fn matches(&self, host: &str) -> bool {
        let host = normalize_host(host);
        match self.kind {
            HostPatternKind::Any => true,
            HostPatternKind::Exact => host == self.host,
            HostPatternKind::Subdomains => host
                .strip_suffix(self.host.as_str())
                .is_some_and(|prefix| prefix.ends_with('.')),
        }
    }
}

impl std::str::FromStr for HostPattern {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s == "*" {
            return Ok(Self::any());
        }
        if let Some(domain) = s.strip_prefix("*.").or_else(|| s.strip_prefix('.')) {
            return Self::subdomains(domain).ok_or_else(|| format!("invalid host pattern: {s}"));
        }
        Self::exact(s).ok_or_else(|| format!("invalid host pattern: {s}"))
    }
}

impl std::fmt::Display for HostPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            HostPatternKind::Any => f.write_str("*"),
            HostPatternKind::Exact => f.write_str(&self.host),
            HostPatternKind::Subdomains => write!(f, ".{}", self.host),
        }
    }
}

impl Serialize for HostPattern {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for HostPattern {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Lowercase a host and drop the root label's trailing dot.
pub(super) fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('.')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

/// Widely phished registrable domains. A host that imitates one of these is
/// denied unless it is the domain itself, one of its subdomains, or an
/// explicit entry of the allowed list.
pub const DEFAULT_PROTECTED_DOMAINS: &[&str] = &[
    "paypal.com",
    "stripe.com",
    "visa.com",
    "mastercard.com",
    "americanexpress.com",
    "chase.com",
    "wellsfargo.com",
    "bankofamerica.com",
    "citibank.com",
    "hsbc.com",
    "barclays.co.uk",
    "binance.com",
    "coinbase.com",
    "kraken.com",
    "microsoft.com",
    "apple.com",
    "google.com",
    "amazon.com",
    "facebook.com",
    "instagram.com",
    "whatsapp.com",
    "twitter.com",
    "x.com",
    "linkedin.com",
    "github.com",
    "gitlab.com",
    "dropbox.com",
    "adobe.com",
    "zoom.us",
    "slack.com",
    "telegram.org",
    "discord.com",
    "netflix.com",
    "steamcommunity.com",
    "epicgames.com",
    "roblox.com",
    "alipay.com",
    "taobao.com",
    "tmall.com",
    "jd.com",
    "wechat.com",
    "qq.com",
    "baidu.com",
    "163.com",
    "126.com",
    "sina.com.cn",
    "weibo.com",
    "icbc.com.cn",
    "ccb.com",
    "boc.cn",
    "abcchina.com",
    "cmbchina.com",
    "bankcomm.com",
    "cmbc.com.cn",
    "pingan.com",
    "unionpay.com",
    "tencent.com",
    "alibaba.com",
    "meituan.com",
    "didi.com",
    "douyin.com",
    "bilibili.com",
    "12306.cn",
];

fn default_allowed_schemes() -> Vec<String> {
    vec!["https".to_owned()]
}

fn default_allowed_ports() -> Vec<u16> {
    vec![443]
}

fn default_protected_domains() -> Vec<String> {
    DEFAULT_PROTECTED_DOMAINS
        .iter()
        .map(|d| (*d).to_owned())
        .collect()
}

fn serialize_rules<S: Serializer>(
    rules: &BTreeMap<Rule, Mode>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(Some(Rule::ALL.len()))?;
    for rule in Rule::ALL {
        let mode = rules.get(rule).copied().unwrap_or_else(|| rule.default_mode());
        map.serialize_entry(rule, &mode)?;
    }
    map.end()
}

fn default_rules() -> BTreeMap<Rule, Mode> {
    Rule::ALL
        .iter()
        .map(|rule| (*rule, rule.default_mode()))
        .collect()
}

/// A rule the configuration does not name keeps its default mode, so the
/// stored form is always complete.
fn deserialize_rules<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<Rule, Mode>, D::Error> {
    let given = BTreeMap::<Rule, Mode>::deserialize(deserializer)?;
    let mut rules = default_rules();
    rules.extend(given);
    Ok(rules)
}

/// Host policy. Serializable so that a host can persist and review it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Per-rule switch. A rule that is absent keeps its default mode.
    #[serde(
        default = "default_rules",
        deserialize_with = "deserialize_rules",
        serialize_with = "serialize_rules"
    )]
    pub rules: BTreeMap<Rule, Mode>,
    /// Schemes a scene or destination may use. Default: `https` only.
    #[serde(default = "default_allowed_schemes")]
    pub allowed_schemes: Vec<String>,
    /// Ports a URL may name. Default: `443` only.
    #[serde(default = "default_allowed_ports")]
    pub allowed_ports: Vec<u16>,
    /// When not empty, only these hosts are reachable.
    #[serde(default)]
    pub allowed_hosts: Vec<HostPattern>,
    /// Hosts that are never reachable.
    #[serde(default)]
    pub denied_hosts: Vec<HostPattern>,
    /// Domains whose lookalikes are denied.
    #[serde(default = "default_protected_domains")]
    pub protected_domains: Vec<String>,
    /// `|`-separated globs (`*`, `?`) the scene title must match. Unset: no check.
    #[serde(default)]
    pub title_pattern: Option<String>,
    /// Which secret classes are redacted from logs, archives and model input.
    #[serde(default)]
    pub redaction: Redaction,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            rules: default_rules(),
            allowed_schemes: default_allowed_schemes(),
            allowed_ports: default_allowed_ports(),
            allowed_hosts: Vec::new(),
            denied_hosts: Vec::new(),
            protected_domains: default_protected_domains(),
            title_pattern: None,
            redaction: Redaction::default(),
        }
    }
}

impl Policy {
    /// The mode of a rule. An absent rule is not off: it keeps its default.
    pub fn mode(&self, rule: Rule) -> Mode {
        self.rules
            .get(&rule)
            .copied()
            .unwrap_or_else(|| rule.default_mode())
    }

    pub fn set(&mut self, rule: Rule, mode: Mode) -> &mut Self {
        self.rules.insert(rule, mode);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_names_match_serde_and_ids_are_unique() {
        let mut ids = std::collections::BTreeSet::new();
        for rule in Rule::ALL {
            assert_eq!(
                serde_json::to_value(rule).unwrap(),
                serde_json::Value::String(rule.name().to_owned())
            );
            assert!(ids.insert(rule.id()), "duplicate id {}", rule.id());
            assert!(!rule.summary().is_empty());
        }
        assert_eq!(ids.len(), Rule::ALL.len());
    }

    #[test]
    fn partial_policy_keeps_default_modes() {
        let policy: Policy =
            serde_json::from_str(r#"{"rules":{"url_scheme":"off"}}"#).unwrap();
        assert_eq!(policy.mode(Rule::UrlScheme), Mode::Off);
        assert_eq!(policy.mode(Rule::UrlLookalike), Mode::Deny);
        assert_eq!(policy.mode(Rule::IrreversibleAction), Mode::Confirm);
        let json = serde_json::to_string(&policy).unwrap();
        let back: Policy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, policy);
    }
}
