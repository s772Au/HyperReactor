//! Action risk: what an effect can cost if it is wrong.
//!
//! Risk is a property of the effect and the element it lands on, not of who
//! asked for it. The engine never lowers a level because the request came from
//! a trusted caller; a scope can only lower the ceiling.
use super::effect::{EffectOp, EffectRequest, Element, ElementKind, KeySpec};
use serde::{Deserialize, Serialize};

/// How hard an effect is to take back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// Changes nothing outside the pointer or the output channel.
    Safe,
    /// Changes page state that can be changed back.
    Reversible,
    /// Money, data or access leaves, or the scene is left for good.
    Irreversible,
}

/// Why an effect is irreversible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskCategory {
    None,
    Navigation,
    Credential,
    FileAccess,
    Download,
    Payment,
    Transfer,
    Delete,
    Send,
    Authorize,
    AddressBar,
    FormSubmit,
    Shortcut,
}

impl RiskCategory {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Navigation => "navigation",
            Self::Credential => "credential",
            Self::FileAccess => "file_access",
            Self::Download => "download",
            Self::Payment => "payment",
            Self::Transfer => "transfer",
            Self::Delete => "delete",
            Self::Send => "send",
            Self::Authorize => "authorize",
            Self::AddressBar => "address_bar",
            Self::FormSubmit => "form_submit",
            Self::Shortcut => "shortcut",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Risk {
    pub level: RiskLevel,
    pub category: RiskCategory,
}

impl Risk {
    pub const SAFE: Self = Self {
        level: RiskLevel::Safe,
        category: RiskCategory::None,
    };
    pub const REVERSIBLE: Self = Self {
        level: RiskLevel::Reversible,
        category: RiskCategory::None,
    };

    pub const fn irreversible(category: RiskCategory) -> Self {
        Self {
            level: RiskLevel::Irreversible,
            category,
        }
    }
}

/// Keywords that mark a control as one whose activation cannot be taken back.
/// ASCII keywords match on word boundaries; the others match as substrings.
const KEYWORDS: &[(RiskCategory, &[&str])] = &[
    (
        RiskCategory::Payment,
        &[
            "pay",
            "pay now",
            "payment",
            "checkout",
            "place order",
            "buy now",
            "purchase",
            "donate",
            "donation",
            "subscribe",
            "tip",
            "支付",
            "付款",
            "买单",
            "结算",
            "下单",
            "提交订单",
            "购买",
            "立即购买",
            "充值",
            "打赏",
            "捐赠",
            "续费",
            "付费",
        ],
    ),
    (
        RiskCategory::Transfer,
        &[
            "transfer",
            "wire",
            "send money",
            "withdraw",
            "cash out",
            "remit",
            "转账",
            "汇款",
            "提现",
            "收款",
            "打款",
            "划转",
        ],
    ),
    (
        RiskCategory::Delete,
        &[
            "delete",
            "remove",
            "destroy",
            "erase",
            "purge",
            "discard",
            "trash",
            "revoke",
            "terminate",
            "close account",
            "删除",
            "移除",
            "清空",
            "销毁",
            "注销",
            "销户",
        ],
    ),
    (
        RiskCategory::Send,
        &[
            "send",
            "submit",
            "post",
            "publish",
            "share",
            "tweet",
            "reply",
            "forward",
            "upload",
            "发送",
            "提交",
            "发布",
            "分享",
            "转发",
            "上传",
            "群发",
        ],
    ),
    (
        RiskCategory::Authorize,
        &[
            "authorize",
            "authorise",
            "allow",
            "grant",
            "permit",
            "approve",
            "accept",
            "agree",
            "sign in with",
            "login with",
            "log in with",
            "continue with",
            "connect",
            "link account",
            "授权",
            "允许",
            "同意",
            "接受",
            "批准",
            "绑定账号",
            "关联账号",
        ],
    ),
    (
        RiskCategory::Download,
        &["download", "install", "下载", "安装"],
    ),
];

const DOWNLOAD_EXTENSIONS: &[&str] = &[
    ".exe", ".msi", ".bat", ".cmd", ".scr", ".ps1", ".vbs", ".jar", ".apk", ".dmg", ".pkg",
    ".iso", ".zip", ".7z", ".rar", ".tar.gz", ".deb", ".rpm", ".sh", ".app",
];

fn has_keyword(haystack: &str, keyword: &str) -> bool {
    if !keyword.is_ascii() {
        return haystack.contains(keyword);
    }
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(keyword) {
        let at = start + offset;
        let before = haystack[..at].chars().next_back();
        let after = haystack[at + keyword.len()..].chars().next();
        let bounded = before.is_none_or(|c| !c.is_ascii_alphanumeric())
            && after.is_none_or(|c| !c.is_ascii_alphanumeric());
        if bounded {
            return true;
        }
        start = at + keyword.len();
    }
    false
}

fn href_has_download_extension(href: &str) -> bool {
    let path = href.split(['?', '#']).next().unwrap_or_default().as_bytes();
    DOWNLOAD_EXTENSIONS.iter().any(|ext| {
        path.len() >= ext.len() && path[path.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

/// True when activating `element` makes the browser fetch a file to disk.
pub fn triggers_download(element: &Element) -> bool {
    element.download
        || element
            .href
            .as_deref()
            .is_some_and(href_has_download_extension)
        || KEYWORDS
            .iter()
            .find(|(category, _)| *category == RiskCategory::Download)
            .is_some_and(|(_, words)| {
                let text = element.searchable();
                words.iter().any(|word| has_keyword(&text, word))
            })
}

/// The irreversible risk `element` carries, if any.
pub fn element_risk(element: &Element) -> Option<Risk> {
    match element.kind {
        ElementKind::FileInput => {
            return Some(Risk::irreversible(RiskCategory::FileAccess));
        }
        ElementKind::AddressBar => {
            return Some(Risk::irreversible(RiskCategory::AddressBar));
        }
        _ => {}
    }
    if element.download {
        return Some(Risk::irreversible(RiskCategory::Download));
    }
    let text = element.searchable();
    for (category, words) in KEYWORDS {
        if words.iter().any(|word| has_keyword(&text, word)) {
            return Some(Risk::irreversible(*category));
        }
    }
    if element.href.as_deref().is_some_and(href_has_download_extension) {
        return Some(Risk::irreversible(RiskCategory::Download));
    }
    None
}

fn key_risk(key: &KeySpec, target: Option<&Element>) -> Risk {
    let name = key.key.as_str();
    let is_del = name.eq_ignore_ascii_case("delete") || name.eq_ignore_ascii_case("del");
    let is_wq = name.eq_ignore_ascii_case("w") || name.eq_ignore_ascii_case("q");
    let command = key.ctrl || key.meta;
    let shortcut = (command && is_wq)
        || (key.alt && name.eq_ignore_ascii_case("f4"))
        || (command && key.shift && (is_del || is_wq))
        || (key.shift && is_del)
        // Focus moves to the address bar, where typing leaves the page.
        || ((key.ctrl || key.alt) && name.eq_ignore_ascii_case("d"))
        || (key.ctrl && name.eq_ignore_ascii_case("l"))
        || name.eq_ignore_ascii_case("f6");
    if shortcut {
        return Risk::irreversible(RiskCategory::Shortcut);
    }
    if (name.eq_ignore_ascii_case("enter") || name.eq_ignore_ascii_case("numpadenter"))
        && target.is_some_and(|element| element.in_form)
    {
        return Risk::irreversible(RiskCategory::FormSubmit);
    }
    Risk::REVERSIBLE
}

/// Classify one effect. The result is the highest risk any part of it carries.
#[must_use]
pub fn classify_risk(request: &EffectRequest) -> Risk {
    use EffectOp::*;
    let mut risk = match request.op {
        Move | Scroll | Hover | Speak | Display | Announce | Capture => Risk::SAFE,
        Navigate => Risk::irreversible(RiskCategory::Navigation),
        Click | DblClick | Fill | Drag | Press | KeyDown | KeyUp => Risk::REVERSIBLE,
    };
    if !matches!(
        request.op,
        Click | DblClick | Fill | Drag | Press | KeyDown | KeyUp
    ) {
        return risk;
    }
    let target = request.target.as_ref();
    if let Some(element) = target {
        risk = risk.max(element_risk(element).unwrap_or(Risk::REVERSIBLE));
    }
    if request.op == Drag
        && let Some(drop) = &request.drop_target
    {
        risk = risk.max(element_risk(drop).unwrap_or(Risk::REVERSIBLE));
    }
    if let Some(key) = request.key() {
        risk = risk.max(key_risk(&key, target));
    }
    if request.writes_text() && target.is_some_and(Element::is_password) {
        risk = risk.max(Risk::irreversible(RiskCategory::Credential));
    }
    risk
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(kind: ElementKind, label: &str) -> Element {
        Element {
            kind,
            label: Some(label.to_owned()),
            ..Element::default()
        }
    }

    #[test]
    fn keywords_respect_word_boundaries() {
        assert!(has_keyword("btn delete-account", "delete"));
        assert!(has_keyword("pay now", "pay"));
        assert!(!has_keyword("paypal", "pay"));
        assert!(!has_keyword("undelete", "delete"));
        assert!(has_keyword("立即购买", "购买"));
    }

    #[test]
    fn ordinary_controls_carry_no_irreversible_risk() {
        for label in ["Next", "Search", "Play", "Show more", "查看详情", "Settings"] {
            assert!(element_risk(&element(ElementKind::Button, label)).is_none(), "{label}");
        }
    }
}
