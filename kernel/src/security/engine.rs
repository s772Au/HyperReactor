//! The decision procedure.
//!
//! [`findings`] lists every rule whose condition holds, in a fixed order.
//! [`evaluate`] applies the policy to that list: the first Deny in order
//! wins, otherwise the first Confirm, otherwise Allow. A rule the engine
//! cannot judge from its inputs produces no finding; `docs/SECURITY.md` says
//! which inputs each rule needs.
use super::{
    Verdict,
    context::{SecurityContext, rights_names},
    effect::{EffectOp, EffectRequest, ElementKind},
    lookalike::{brand_concat, lookalike},
    policy::{Mode, Policy, Rule, normalize_host},
    redact::contains_secret_with,
    risk::{RiskLevel, classify_risk, triggers_download},
    scene::{Navigation, SceneState},
    url::{is_ip_literal, is_loopback_name, parse_url, resolve},
};

/// One rule whose condition held, with the reason shown to the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub rule: Rule,
    pub reason: String,
}

impl Finding {
    fn new(rule: Rule, reason: impl Into<String>) -> Self {
        Self {
            rule,
            reason: reason.into(),
        }
    }
}

/// Decide whether `request` may be submitted to the device right now.
///
/// Pure: no clock, no I/O, no shared state. The host calls it immediately
/// before each effect is committed and never caches the result.
#[must_use]
pub fn evaluate(
    request: &EffectRequest,
    scene: &SceneState,
    context: &SecurityContext,
    policy: &Policy,
) -> Verdict {
    let mut confirm = None;
    for finding in findings(request, scene, context, policy) {
        let mode = policy.mode(finding.rule);
        // An approval answers one rule for one exact effect on one scene, and
        // only while that rule is in `confirm` mode. It is never a substitute
        // for a capability or a policy: an approval granted under an older,
        // looser policy must not survive the rule being tightened to `deny`.
        if mode == Mode::Confirm
            && context
                .confirmation
                .as_ref()
                .is_some_and(|approval| approval.covers(request, scene, finding.rule))
        {
            continue;
        }
        match mode {
            Mode::Off => {}
            Mode::Confirm => {
                if confirm.is_none() {
                    confirm = Some(Verdict::Confirm {
                        reason: finding.reason,
                        rule: finding.rule,
                    });
                }
            }
            Mode::Deny => {
                return Verdict::Deny {
                    reason: finding.reason,
                    rule: finding.rule,
                };
            }
        }
    }
    confirm.unwrap_or(Verdict::Allow)
}

/// Every rule whose condition holds for this effect, in evaluation order,
/// whatever the policy modes are. For audit records and tests.
pub fn findings(
    request: &EffectRequest,
    scene: &SceneState,
    context: &SecurityContext,
    policy: &Policy,
) -> Vec<Finding> {
    let mut out = Vec::new();
    scene_findings(request, scene, policy, &mut out);
    if let Some(url) = scene.url.as_deref() {
        url_findings(url, policy, "scene", &mut out);
    }
    scope_findings(scene, context, &mut out);
    capability_findings(request, context, &mut out);
    geometry_findings(request, scene, &mut out);
    target_findings(request, &mut out);
    element_findings(request, &mut out);
    destination_findings(request, scene, policy, &mut out);
    let risk = classify_risk(request);
    if risk.level == RiskLevel::Irreversible {
        out.push(Finding::new(
            Rule::IrreversibleAction,
            format!(
                "{} is irreversible: {}",
                request.op.name(),
                risk.category.name()
            ),
        ));
    }
    if risk.level > context.scope.max_risk {
        out.push(Finding::new(
            Rule::ScopeRisk,
            "effect risk exceeds the ceiling of the Trigger's scope",
        ));
    }
    if let Some(payload) = request.payload()
        && contains_secret_with(payload, &policy.redaction)
    {
        out.push(Finding::new(
            Rule::SensitivePayload,
            "effect text carries a secret pattern",
        ));
    }
    out
}

fn short(text: &str) -> &str {
    if text.len() <= 96 {
        return text;
    }
    let mut end = 96;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn same_origin(a: &str, b: &str) -> Option<bool> {
    let a = parse_url(a).ok()?.origin()?;
    let b = parse_url(b).ok()?.origin()?;
    Some(a == b)
}

fn scene_findings(
    request: &EffectRequest,
    scene: &SceneState,
    policy: &Policy,
    out: &mut Vec<Finding>,
) {
    if scene.url.is_none() && request.op.is_state_changing() {
        out.push(Finding::new(
            Rule::SceneUnknown,
            "scene URL is unknown, so the effect cannot be tied to an origin",
        ));
    }
    if !scene.foreground || !scene.visible {
        out.push(Finding::new(
            Rule::SceneNotForeground,
            "scene is not both foreground and visible",
        ));
    }
    if let Some(pattern) = &policy.title_pattern {
        let title = scene.title.as_deref().unwrap_or_default();
        if !title_matches(pattern, title) {
            out.push(Finding::new(
                Rule::TitleMismatch,
                "scene title does not match the expected pattern",
            ));
        }
    }
    if request.epoch != scene.epoch {
        out.push(Finding::new(
            Rule::EpochMismatch,
            format!(
                "effect was planned for scene epoch {}, current epoch is {}",
                request.epoch, scene.epoch
            ),
        ));
    }
    if request.revision != scene.revision {
        out.push(Finding::new(
            Rule::RevisionMismatch,
            format!(
                "effect was planned for scene revision {}, current revision is {}",
                request.revision, scene.revision
            ),
        ));
    }
    if let Some(dialog) = &scene.dialog {
        out.push(Finding::new(
            Rule::DialogOpen,
            format!("a {} dialog is open over the scene", dialog.kind.name()),
        ));
    }

    let planned = request.scene_url.as_deref();
    let current = scene.url.as_deref();
    let cause = scene.navigation.name();
    if current.is_some() && planned.is_none() {
        // Without the scene URL the effect was planned on, neither the
        // navigation nor the origin can be checked. That is not a pass.
        out.push(Finding::new(
            Rule::UnexpectedNavigation,
            "effect does not name the scene URL it was planned on",
        ));
    } else if planned != current {
        if !scene.navigation.is_user_initiated() {
            out.push(Finding::new(
                Rule::UnexpectedNavigation,
                format!(
                    "scene URL differs from the one the effect was planned on ({cause} navigation)"
                ),
            ));
        }
    } else if !matches!(
        scene.navigation,
        Navigation::None | Navigation::UserInitiated
    ) {
        out.push(Finding::new(
            Rule::UnexpectedNavigation,
            format!("scene was reached by {cause} navigation"),
        ));
    }
    if let (Some(planned), Some(current)) = (planned, current)
        && planned != current
    {
        match same_origin(planned, current) {
            Some(true) if scene.navigation.is_user_initiated() => out.push(Finding::new(
                Rule::StaleScene,
                "scene URL changed since the effect was planned",
            )),
            Some(false) => out.push(Finding::new(
                Rule::CrossOrigin,
                "effect was planned on another origin than the current scene",
            )),
            Some(true) => {}
            None => out.push(Finding::new(
                Rule::UrlMalformed,
                "effect or scene URL cannot be parsed",
            )),
        }
    }
}

/// Rules S01 to S08, applied to a scene URL or to an effect destination.
fn url_findings(url: &str, policy: &Policy, what: &str, out: &mut Vec<Finding>) {
    let parsed = match parse_url(url) {
        Ok(parsed) => parsed,
        Err(error) => {
            out.push(Finding::new(
                Rule::UrlMalformed,
                format!("{what} URL is malformed: {}", error.describe()),
            ));
            return;
        }
    };
    let scheme = parsed.scheme.to_ascii_lowercase();
    let scheme_allowed = policy
        .allowed_schemes
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&scheme));
    if !scheme_allowed {
        out.push(Finding::new(
            Rule::UrlScheme,
            format!("{what} URL scheme '{}' is not allowed", short(&scheme)),
        ));
    }
    let Some(raw_host) = parsed.host else {
        // Without an authority there is no host to judge. A scheme the policy
        // allows must have one.
        if scheme_allowed {
            out.push(Finding::new(
                Rule::UrlMalformed,
                format!("{what} URL has no host"),
            ));
        }
        return;
    };
    if raw_host.is_empty() {
        // `file:///path` and `https:///path` have an authority but no host.
        if scheme_allowed {
            out.push(Finding::new(
                Rule::UrlMalformed,
                format!("{what} URL has no host"),
            ));
        }
        return;
    }
    if parsed.userinfo.is_some() {
        out.push(Finding::new(
            Rule::UrlUserinfo,
            format!("{what} URL carries userinfo before the host"),
        ));
    }
    let host = normalize_host(raw_host);
    if is_ip_literal(&host) || is_loopback_name(&host) {
        out.push(Finding::new(
            Rule::UrlIpLiteral,
            format!(
                "{what} URL host '{}' is an address literal or a loopback name",
                short(&host)
            ),
        ));
    }
    if let Some(port) = parsed.port
        && !policy.allowed_ports.contains(&port)
    {
        out.push(Finding::new(
            Rule::UrlPort,
            format!("{what} URL port {port} is not allowed"),
        ));
    }
    if policy.denied_hosts.iter().any(|p| p.matches(&host)) {
        out.push(Finding::new(
            Rule::UrlHostDenied,
            format!("{what} URL host '{}' is denied", short(&host)),
        ));
    }
    let explicitly_allowed = policy.allowed_hosts.iter().any(|p| p.matches(&host));
    if !policy.allowed_hosts.is_empty() && !explicitly_allowed {
        out.push(Finding::new(
            Rule::UrlHostNotAllowed,
            format!(
                "{what} URL host '{}' is not in the allowed list",
                short(&host)
            ),
        ));
    }
    // An explicit allowed-list entry overrides the imitation heuristic.
    if !explicitly_allowed {
        if let Some(imitation) = lookalike(&host, &policy.protected_domains) {
            out.push(Finding::new(
                Rule::UrlLookalike,
                format!(
                    "{what} URL host '{}' imitates '{}'",
                    short(&host),
                    short(&imitation.brand)
                ),
            ));
        } else if let Some(imitation) = brand_concat(&host, &policy.protected_domains) {
            out.push(Finding::new(
                Rule::UrlBrandConcat,
                format!(
                    "{what} URL host '{}' is '{}' followed by a deceptive word",
                    short(&host),
                    short(&imitation.brand)
                ),
            ));
        }
    }
}

fn scope_findings(scene: &SceneState, context: &SecurityContext, out: &mut Vec<Finding>) {
    if context.scope.allowed_hosts.is_empty() {
        return;
    }
    let host = scene
        .url
        .as_deref()
        .and_then(|url| parse_url(url).ok())
        .and_then(|parsed| parsed.normalized_host());
    if !host.is_some_and(|host| {
        context
            .scope
            .allowed_hosts
            .iter()
            .any(|pattern| pattern.matches(&host))
    }) {
        out.push(Finding::new(
            Rule::ScopeHost,
            "scene host is outside the hosts the Trigger is scoped to",
        ));
    }
}

fn capability_findings(
    request: &EffectRequest,
    context: &SecurityContext,
    out: &mut Vec<Finding>,
) {
    let required = request.required_rights();
    if !context.rights.contains(required) {
        out.push(Finding::new(
            Rule::CapabilityMissing,
            format!(
                "{} requires {}",
                request.op.name(),
                rights_names(required).join("+")
            ),
        ));
    }
}

fn geometry_findings(request: &EffectRequest, scene: &SceneState, out: &mut Vec<Finding>) {
    if !request.op.is_pointer() {
        return;
    }
    let (Some(at), Some(viewport)) = (request.at, scene.viewport) else {
        return;
    };
    let inside = at.x >= 0
        && at.y >= 0
        && (at.x as u32) < viewport.width
        && (at.y as u32) < viewport.height;
    if !inside {
        out.push(Finding::new(
            Rule::OutOfViewport,
            format!(
                "point ({}, {}) is outside the {}x{} viewport",
                at.x, at.y, viewport.width, viewport.height
            ),
        ));
    }
}

fn target_findings(request: &EffectRequest, out: &mut Vec<Finding>) {
    if request.op.is_key() {
        // A key op acts on the focused element. When the adapter names both
        // an object and its metadata, they must agree.
        if let (Some(element), Some(id)) = (&request.target, request.object_id)
            && element.object_id != id
        {
            out.push(Finding::new(
                Rule::TargetIdentity,
                "element metadata does not describe the focused object",
            ));
        }
        return;
    }
    if !request.op.is_element_bound() {
        return;
    }
    match (&request.target, request.object_id) {
        (Some(element), Some(id)) if element.object_id != id => out.push(Finding::new(
            Rule::TargetIdentity,
            "element metadata does not describe the requested object",
        )),
        (Some(_), None) => out.push(Finding::new(
            Rule::TargetIdentity,
            "element metadata without an object id",
        )),
        (None, Some(_)) => out.push(Finding::new(
            Rule::TargetIdentity,
            "object id without element metadata",
        )),
        (None, None) if matches!(request.op, EffectOp::Click | EffectOp::DblClick | EffectOp::Fill) => {
            out.push(Finding::new(
                Rule::UnidentifiedTarget,
                "effect names no element",
            ))
        }
        (Some(_), Some(_)) => match &request.hit {
            None => out.push(Finding::new(
                Rule::HitTestMissing,
                "element-bound pointer effect carries no hit test",
            )),
            Some(hit) if !hit.passes_for(request.object_id) => out.push(Finding::new(
                Rule::HitTestFailed,
                "hit test shows the target is covered, moved, hidden or detached",
            )),
            Some(_) => {}
        },
        (None, None) => {
            // A coordinate drag names no target, so only the flags can be judged.
            if let Some(hit) = &request.hit
                && !hit.passes()
            {
                out.push(Finding::new(
                    Rule::HitTestFailed,
                    "hit test shows the point is covered by an overlay or off the page",
                ));
            }
        }
    }
}

fn element_findings(request: &EffectRequest, out: &mut Vec<Finding>) {
    let Some(target) = &request.target else {
        return;
    };
    if target.is_password() && request.writes_text() {
        out.push(Finding::new(
            Rule::PasswordField,
            "effect would write text into a password field",
        ));
    }
    if target.kind == ElementKind::FileInput
        && (request.op.is_element_bound() || request.op.is_key())
    {
        out.push(Finding::new(
            Rule::FileChooser,
            "effect would act on a file input",
        ));
    }
    if triggers_download(target) && request.is_activation() {
        out.push(Finding::new(
            Rule::Download,
            "effect would activate a download",
        ));
    }
}

fn destination_findings(
    request: &EffectRequest,
    scene: &SceneState,
    policy: &Policy,
    out: &mut Vec<Finding>,
) {
    let base = scene.url.as_deref().and_then(|url| parse_url(url).ok());
    match request.op {
        EffectOp::Navigate => {
            let Some(destination) = request
                .destination
                .as_deref()
                .or(request.text.as_deref())
            else {
                out.push(Finding::new(
                    Rule::UrlMalformed,
                    "navigate effect carries no destination",
                ));
                return;
            };
            check_destination(destination, base.as_ref(), false, policy, out);
        }
        _ => {
            let Some(target) = &request.target else {
                return;
            };
            if target.kind == ElementKind::AddressBar {
                if request.writes_text() {
                    // Typed address-bar text is a destination, not a reference.
                    if let Some(text) = request.text.as_deref() {
                        check_destination(text, base.as_ref(), false, policy, out);
                    }
                }
                return;
            }
            if !request.is_activation() {
                return;
            }
            for reference in [target.href.as_deref(), target.form_action.as_deref()]
                .into_iter()
                .flatten()
            {
                check_destination(reference, base.as_ref(), true, policy, out);
            }
        }
    }
}

fn check_destination(
    destination: &str,
    base: Option<&super::url::ParsedUrl<'_>>,
    allow_relative: bool,
    policy: &Policy,
    out: &mut Vec<Finding>,
) {
    if !has_scheme(destination) {
        // A browser resolves this against the scene URL.
        if !allow_relative {
            out.push(Finding::new(
                Rule::UrlMalformed,
                "destination is not an absolute URL",
            ));
            return;
        }
        match base.and_then(|base| resolve(base, destination)) {
            Some(resolved) => url_findings(&resolved, policy, "destination", out),
            None => out.push(Finding::new(
                Rule::UrlMalformed,
                "destination is relative and cannot be resolved against the scene URL",
            )),
        }
        return;
    }
    match parse_url(destination) {
        Ok(_) => url_findings(destination, policy, "destination", out),
        Err(error) => out.push(Finding::new(
            Rule::UrlMalformed,
            format!("destination URL is malformed: {}", error.describe()),
        )),
    }
}

/// A scheme is a letter, then letters, digits, `+`, `-` or `.`, then `:`.
/// Anything else before the first colon is a relative reference, the way a
/// browser reads it: `/path?time=12:30`, `docs/2024:report.html`, `./a:b`.
fn has_scheme(url: &str) -> bool {
    url.find(':').is_some_and(|colon| {
        let head = &url[..colon];
        !head.is_empty()
            && head.starts_with(|c: char| c.is_ascii_alphabetic())
            && head
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// `|`-separated globs; `*` matches any run, `?` one character.
fn title_matches(pattern: &str, title: &str) -> bool {
    pattern
        .split('|')
        .any(|alternative| glob_match(alternative.trim(), title))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<usize> = None;
    let mut resume = 0;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            resume = t;
            p += 1;
        } else if let Some(at) = star {
            p = at + 1;
            resume += 1;
            t = resume;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_match_titles() {
        assert!(title_matches("I'm Not a Robot", "I'm Not a Robot"));
        assert!(title_matches("Level *|Dashboard", "Level 12"));
        assert!(title_matches("Level ?", "Level 3"));
        assert!(!title_matches("Level ?", "Level 12"));
        assert!(!title_matches("Level *", "Levels"));
        assert!(title_matches("*", "anything"));
    }
}
