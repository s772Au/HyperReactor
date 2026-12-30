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
    url::{ParsedUrl, UrlError, is_ip_literal, is_loopback_name, parse_url, resolve},
};
use std::borrow::Cow;
use std::ops::ControlFlow;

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

trait FindingSink {
    fn emit(&mut self, rule: Rule, reason: impl FnOnce() -> String) -> ControlFlow<()>;
    fn cares(&self, rule: Rule) -> bool;
}

struct VecSink<'a>(&'a mut Vec<Finding>);

impl FindingSink for VecSink<'_> {
    fn emit(&mut self, rule: Rule, reason: impl FnOnce() -> String) -> ControlFlow<()> {
        self.0.push(Finding::new(rule, reason()));
        ControlFlow::Continue(())
    }

    fn cares(&self, _rule: Rule) -> bool {
        true
    }
}

struct VerdictSink<'a> {
    request: &'a EffectRequest,
    scene: &'a SceneState,
    context: &'a SecurityContext,
    policy: &'a Policy,
    confirm: Option<Verdict>,
    deny: Option<Verdict>,
}

impl FindingSink for VerdictSink<'_> {
    fn emit(&mut self, rule: Rule, reason: impl FnOnce() -> String) -> ControlFlow<()> {
        let mode = self.policy.mode(rule);
        if mode == Mode::Confirm
            && self
                .context
                .confirmation
                .as_ref()
                .is_some_and(|approval| approval.covers(self.request, self.scene, rule))
        {
            return ControlFlow::Continue(());
        }
        match mode {
            Mode::Off => ControlFlow::Continue(()),
            Mode::Confirm => {
                if self.confirm.is_none() {
                    self.confirm = Some(Verdict::Confirm {
                        reason: reason(),
                        rule,
                    });
                }
                ControlFlow::Continue(())
            }
            Mode::Deny => {
                self.deny = Some(Verdict::Deny {
                    reason: reason(),
                    rule,
                });
                ControlFlow::Break(())
            }
        }
    }

    fn cares(&self, rule: Rule) -> bool {
        self.policy.mode(rule) != Mode::Off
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
    let mut sink = VerdictSink {
        request,
        scene,
        context,
        policy,
        confirm: None,
        deny: None,
    };
    let _ = visit_findings(request, scene, context, policy, &mut sink);
    sink.deny.or(sink.confirm).unwrap_or(Verdict::Allow)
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
    let mut sink = VecSink(&mut out);
    let _ = visit_findings(request, scene, context, policy, &mut sink);
    out
}

fn visit_findings<S: FindingSink>(
    request: &EffectRequest,
    scene: &SceneState,
    context: &SecurityContext,
    policy: &Policy,
    sink: &mut S,
) -> ControlFlow<()> {
    let scene_parsed = scene.url.as_deref().map(parse_url);
    let scene_ok = scene_parsed.as_ref().and_then(|res| res.as_ref().ok());
    scene_findings(request, scene, scene_ok, policy, sink)?;
    if let Some(parsed) = scene_parsed.as_ref() {
        url_findings_result(parsed, policy, "scene", sink)?;
    }
    scope_findings(scene_ok, context, sink)?;
    capability_findings(request, context, sink)?;
    geometry_findings(request, scene, sink)?;
    target_findings(request, sink)?;
    element_findings(request, sink)?;
    destination_findings(request, scene_ok, policy, sink)?;
    if sink.cares(Rule::IrreversibleAction) || sink.cares(Rule::ScopeRisk) {
        let risk = classify_risk(request);
        if risk.level == RiskLevel::Irreversible {
            sink.emit(Rule::IrreversibleAction, || {
                format!(
                    "{} is irreversible: {}",
                    request.op.name(),
                    risk.category.name()
                )
            })?;
        }
        if risk.level > context.scope.max_risk {
            sink.emit(Rule::ScopeRisk, || {
                "effect risk exceeds the ceiling of the Trigger's scope".to_owned()
            })?;
        }
    }
    if sink.cares(Rule::SensitivePayload)
        && let Some(payload) = request.payload()
        && contains_secret_with(payload, &policy.redaction)
    {
        sink.emit(Rule::SensitivePayload, || {
            "effect text carries a secret pattern".to_owned()
        })?;
    }
    ControlFlow::Continue(())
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

fn normalize_host_cow(host: &str) -> Cow<'_, str> {
    if !host.ends_with('.') && !host.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(host)
    } else {
        Cow::Owned(normalize_host(host))
    }
}

fn scene_findings<S: FindingSink>(
    request: &EffectRequest,
    scene: &SceneState,
    scene_ok: Option<&ParsedUrl<'_>>,
    policy: &Policy,
    sink: &mut S,
) -> ControlFlow<()> {
    if scene.url.is_none() && request.op.is_state_changing() {
        sink.emit(Rule::SceneUnknown, || {
            "scene URL is unknown, so the effect cannot be tied to an origin".to_owned()
        })?;
    }
    if !scene.foreground || !scene.visible {
        sink.emit(Rule::SceneNotForeground, || {
            "scene is not both foreground and visible".to_owned()
        })?;
    }
    if let Some(pattern) = &policy.title_pattern {
        let title = scene.title.as_deref().unwrap_or_default();
        if !title_matches(pattern, title) {
            sink.emit(Rule::TitleMismatch, || {
                "scene title does not match the expected pattern".to_owned()
            })?;
        }
    }
    if request.epoch != scene.epoch {
        sink.emit(Rule::EpochMismatch, || {
            format!(
                "effect was planned for scene epoch {}, current epoch is {}",
                request.epoch, scene.epoch
            )
        })?;
    }
    if request.revision != scene.revision {
        sink.emit(Rule::RevisionMismatch, || {
            format!(
                "effect was planned for scene revision {}, current revision is {}",
                request.revision, scene.revision
            )
        })?;
    }
    if let Some(dialog) = &scene.dialog {
        sink.emit(Rule::DialogOpen, || {
            format!("a {} dialog is open over the scene", dialog.kind.name())
        })?;
    }

    let planned = request.scene_url.as_deref();
    let current = scene.url.as_deref();
    let cause = scene.navigation.name();
    if current.is_some() && planned.is_none() {
        // Without the scene URL the effect was planned on, neither the
        // navigation nor the origin can be checked. That is not a pass.
        sink.emit(Rule::UnexpectedNavigation, || {
            "effect does not name the scene URL it was planned on".to_owned()
        })?;
    } else if planned != current {
        if !scene.navigation.is_user_initiated() {
            sink.emit(Rule::UnexpectedNavigation, || {
                format!(
                    "scene URL differs from the one the effect was planned on ({cause} navigation)"
                )
            })?;
        }
    } else if !matches!(
        scene.navigation,
        Navigation::None | Navigation::UserInitiated
    ) {
        sink.emit(Rule::UnexpectedNavigation, || {
            format!("scene was reached by {cause} navigation")
        })?;
    }
    if let (Some(planned), Some(current)) = (planned, current)
        && planned != current
    {
        let origin_match = match (parse_url(planned).ok(), scene_ok) {
            (Some(p), Some(c)) => p.same_origin(c),
            _ => None,
        };
        match origin_match {
            Some(true) if scene.navigation.is_user_initiated() => sink.emit(Rule::StaleScene, || {
                "scene URL changed since the effect was planned".to_owned()
            })?,
            Some(false) => sink.emit(Rule::CrossOrigin, || {
                "effect was planned on another origin than the current scene".to_owned()
            })?,
            Some(true) => {}
            None => sink.emit(Rule::UrlMalformed, || {
                "effect or scene URL cannot be parsed".to_owned()
            })?,
        }
    }
    ControlFlow::Continue(())
}

/// Rules S01 to S08, applied to a scene URL or to an effect destination.
fn url_findings_result<S: FindingSink>(
    parsed: &Result<ParsedUrl<'_>, UrlError>,
    policy: &Policy,
    what: &str,
    sink: &mut S,
) -> ControlFlow<()> {
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(error) => {
            return sink.emit(Rule::UrlMalformed, || {
                format!("{what} URL is malformed: {}", error.describe())
            });
        }
    };
    let scheme_allowed = policy
        .allowed_schemes
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(parsed.scheme));
    if !scheme_allowed {
        sink.emit(Rule::UrlScheme, || {
            let scheme = parsed.scheme.to_ascii_lowercase();
            format!("{what} URL scheme '{}' is not allowed", short(&scheme))
        })?;
    }
    let Some(raw_host) = parsed.host else {
        // Without an authority there is no host to judge. A scheme the policy
        // allows must have one.
        if scheme_allowed {
            sink.emit(Rule::UrlMalformed, || format!("{what} URL has no host"))?;
        }
        return ControlFlow::Continue(());
    };
    if raw_host.is_empty() {
        // `file:///path` and `https:///path` have an authority but no host.
        if scheme_allowed {
            sink.emit(Rule::UrlMalformed, || format!("{what} URL has no host"))?;
        }
        return ControlFlow::Continue(());
    }
    if parsed.userinfo.is_some() {
        sink.emit(Rule::UrlUserinfo, || {
            format!("{what} URL carries userinfo before the host")
        })?;
    }
    let host = normalize_host_cow(raw_host);
    if is_ip_literal(&host) || is_loopback_name(&host) {
        sink.emit(Rule::UrlIpLiteral, || {
            format!(
                "{what} URL host '{}' is an address literal or a loopback name",
                short(&host)
            )
        })?;
    }
    if let Some(port) = parsed.port
        && !policy.allowed_ports.contains(&port)
    {
        sink.emit(Rule::UrlPort, || {
            format!("{what} URL port {port} is not allowed")
        })?;
    }
    if policy.denied_hosts.iter().any(|p| p.matches(&host)) {
        sink.emit(Rule::UrlHostDenied, || {
            format!("{what} URL host '{}' is denied", short(&host))
        })?;
    }
    let explicitly_allowed = policy.allowed_hosts.iter().any(|p| p.matches(&host));
    if !policy.allowed_hosts.is_empty() && !explicitly_allowed {
        sink.emit(Rule::UrlHostNotAllowed, || {
            format!(
                "{what} URL host '{}' is not in the allowed list",
                short(&host)
            )
        })?;
    }
    // An explicit allowed-list entry overrides the imitation heuristic.
    if !explicitly_allowed && (sink.cares(Rule::UrlLookalike) || sink.cares(Rule::UrlBrandConcat)) {
        if let Some(imitation) = lookalike(&host, &policy.protected_domains) {
            sink.emit(Rule::UrlLookalike, || {
                format!(
                    "{what} URL host '{}' imitates '{}'",
                    short(&host),
                    short(&imitation.brand)
                )
            })?;
        } else if let Some(imitation) = brand_concat(&host, &policy.protected_domains) {
            sink.emit(Rule::UrlBrandConcat, || {
                format!(
                    "{what} URL host '{}' is '{}' followed by a deceptive word",
                    short(&host),
                    short(&imitation.brand)
                )
            })?;
        }
    }
    ControlFlow::Continue(())
}

fn scope_findings<S: FindingSink>(
    scene_ok: Option<&ParsedUrl<'_>>,
    context: &SecurityContext,
    sink: &mut S,
) -> ControlFlow<()> {
    if context.scope.allowed_hosts.is_empty() {
        return ControlFlow::Continue(());
    }
    let host = scene_ok.and_then(|parsed| parsed.host);
    if !host.is_some_and(|host| {
        context
            .scope
            .allowed_hosts
            .iter()
            .any(|pattern| pattern.matches(host))
    }) {
        sink.emit(Rule::ScopeHost, || {
            "scene host is outside the hosts the Trigger is scoped to".to_owned()
        })?;
    }
    ControlFlow::Continue(())
}

fn capability_findings<S: FindingSink>(
    request: &EffectRequest,
    context: &SecurityContext,
    sink: &mut S,
) -> ControlFlow<()> {
    let required = request.required_rights();
    if !context.rights.contains(required) {
        sink.emit(Rule::CapabilityMissing, || {
            format!(
                "{} requires {}",
                request.op.name(),
                rights_names(required).join("+")
            )
        })?;
    }
    ControlFlow::Continue(())
}

fn geometry_findings<S: FindingSink>(
    request: &EffectRequest,
    scene: &SceneState,
    sink: &mut S,
) -> ControlFlow<()> {
    if !request.op.is_pointer() {
        return ControlFlow::Continue(());
    }
    let (Some(at), Some(viewport)) = (request.at, scene.viewport) else {
        return ControlFlow::Continue(());
    };
    let inside = at.x >= 0
        && at.y >= 0
        && (at.x as u32) < viewport.width
        && (at.y as u32) < viewport.height;
    if !inside {
        sink.emit(Rule::OutOfViewport, || {
            format!(
                "point ({}, {}) is outside the {}x{} viewport",
                at.x, at.y, viewport.width, viewport.height
            )
        })?;
    }
    ControlFlow::Continue(())
}

fn target_findings<S: FindingSink>(request: &EffectRequest, sink: &mut S) -> ControlFlow<()> {
    if request.op.is_key() {
        // A key op acts on the focused element. When the adapter names both
        // an object and its metadata, they must agree.
        if let (Some(element), Some(id)) = (&request.target, request.object_id)
            && element.object_id != id
        {
            sink.emit(Rule::TargetIdentity, || {
                "element metadata does not describe the focused object".to_owned()
            })?;
        }
        return ControlFlow::Continue(());
    }
    if !request.op.is_element_bound() {
        return ControlFlow::Continue(());
    }
    match (&request.target, request.object_id) {
        (Some(element), Some(id)) if element.object_id != id => {
            sink.emit(Rule::TargetIdentity, || {
                "element metadata does not describe the requested object".to_owned()
            })?;
        }
        (Some(_), None) => {
            sink.emit(Rule::TargetIdentity, || {
                "element metadata without an object id".to_owned()
            })?;
        }
        (None, Some(_)) => {
            sink.emit(Rule::TargetIdentity, || {
                "object id without element metadata".to_owned()
            })?;
        }
        (None, None)
            if matches!(
                request.op,
                EffectOp::Click | EffectOp::DblClick | EffectOp::Fill
            ) =>
        {
            sink.emit(Rule::UnidentifiedTarget, || {
                "effect names no element".to_owned()
            })?;
        }
        (Some(_), Some(_)) => match &request.hit {
            None => {
                sink.emit(Rule::HitTestMissing, || {
                    "element-bound pointer effect carries no hit test".to_owned()
                })?;
            }
            Some(hit) if !hit.passes_for(request.object_id) => {
                sink.emit(Rule::HitTestFailed, || {
                    "hit test shows the target is covered, moved, hidden or detached".to_owned()
                })?;
            }
            Some(_) => {}
        },
        (None, None) => {
            // A coordinate drag names no target, so only the flags can be judged.
            if let Some(hit) = &request.hit
                && !hit.passes()
            {
                sink.emit(Rule::HitTestFailed, || {
                    "hit test shows the point is covered by an overlay or off the page".to_owned()
                })?;
            }
        }
    }
    ControlFlow::Continue(())
}

fn element_findings<S: FindingSink>(request: &EffectRequest, sink: &mut S) -> ControlFlow<()> {
    let Some(target) = &request.target else {
        return ControlFlow::Continue(());
    };
    if target.is_password() && request.writes_text() {
        sink.emit(Rule::PasswordField, || {
            "effect would write text into a password field".to_owned()
        })?;
    }
    if target.kind == ElementKind::FileInput
        && (request.op.is_element_bound() || request.op.is_key())
    {
        sink.emit(Rule::FileChooser, || {
            "effect would act on a file input".to_owned()
        })?;
    }
    if triggers_download(target) && request.is_activation() {
        sink.emit(Rule::Download, || {
            "effect would activate a download".to_owned()
        })?;
    }
    ControlFlow::Continue(())
}

fn destination_findings<S: FindingSink>(
    request: &EffectRequest,
    base: Option<&ParsedUrl<'_>>,
    policy: &Policy,
    sink: &mut S,
) -> ControlFlow<()> {
    match request.op {
        EffectOp::Navigate => {
            let Some(destination) = request
                .destination
                .as_deref()
                .or(request.text.as_deref())
            else {
                return sink.emit(Rule::UrlMalformed, || {
                    "navigate effect carries no destination".to_owned()
                });
            };
            check_destination(destination, base, false, policy, sink)
        }
        _ => {
            let Some(target) = &request.target else {
                return ControlFlow::Continue(());
            };
            if target.kind == ElementKind::AddressBar {
                if request.writes_text() {
                    // Typed address-bar text is a destination, not a reference.
                    if let Some(text) = request.text.as_deref() {
                        check_destination(text, base, false, policy, sink)?;
                    }
                }
                return ControlFlow::Continue(());
            }
            if !request.is_activation() {
                return ControlFlow::Continue(());
            }
            for reference in [target.href.as_deref(), target.form_action.as_deref()]
                .into_iter()
                .flatten()
            {
                check_destination(reference, base, true, policy, sink)?;
            }
            ControlFlow::Continue(())
        }
    }
}

fn check_destination<S: FindingSink>(
    destination: &str,
    base: Option<&ParsedUrl<'_>>,
    allow_relative: bool,
    policy: &Policy,
    sink: &mut S,
) -> ControlFlow<()> {
    if !has_scheme(destination) {
        // A browser resolves this against the scene URL.
        if !allow_relative {
            return sink.emit(Rule::UrlMalformed, || {
                "destination is not an absolute URL".to_owned()
            });
        }
        return match base.and_then(|base| resolve(base, destination)) {
            Some(resolved) => url_findings_result(&parse_url(&resolved), policy, "destination", sink),
            None => sink.emit(Rule::UrlMalformed, || {
                "destination is relative and cannot be resolved against the scene URL".to_owned()
            }),
        };
    }
    url_findings_result(&parse_url(destination), policy, "destination", sink)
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

fn next_char_at(s: &str, offset: usize) -> Option<(char, usize)> {
    let ch = s[offset..].chars().next()?;
    Some((ch, offset + ch.len_utf8()))
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.is_ascii() && text.is_ascii() {
        let p_bytes = pattern.as_bytes();
        let t_bytes = text.as_bytes();
        let (mut p, mut t) = (0, 0);
        let mut star: Option<usize> = None;
        let mut resume = 0;
        while t < t_bytes.len() {
            if p < p_bytes.len() && (p_bytes[p] == b'?' || p_bytes[p] == t_bytes[t]) {
                p += 1;
                t += 1;
            } else if p < p_bytes.len() && p_bytes[p] == b'*' {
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
        return p_bytes[p..].iter().all(|b| *b == b'*');
    }

    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        let p_next = next_char_at(pattern, p);
        let (tc, t_after) = next_char_at(text, t).expect("t is within text");
        if let Some((pc, p_after)) = p_next
            && (pc == '?' || pc == tc)
        {
            p = p_after;
            t = t_after;
        } else if let Some(('*', p_after)) = p_next {
            star = Some((p, t));
            p = p_after;
        } else if let Some((star_p, star_t)) = star {
            let (_, next_t) = next_char_at(text, star_t).expect("star_t is within text");
            star = Some((star_p, next_t));
            p = star_p + 1;
            t = next_t;
        } else {
            return false;
        }
    }
    pattern.as_bytes()[p..].iter().all(|b| *b == b'*')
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
        assert!(title_matches("文档 ? * 页面", "文档 中 文 页面"));
        assert!(!title_matches("文档 ? 页面", "文档 中文 页面"));
    }
}
