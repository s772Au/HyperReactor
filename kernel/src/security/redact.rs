//! Egress redaction: secret patterns are replaced before text reaches a log,
//! an archive or a model request.
//!
//! Detection is pattern based and therefore a floor, not a ceiling. It finds
//! credential-shaped text; it cannot know that an arbitrary string is a
//! secret. A value taken from a password field is replaced as a whole by
//! [`redact_field`], whatever it looks like.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;

pub const PASSWORD: &str = "[REDACTED:password]";
pub const SECRET: &str = "[REDACTED:secret]";
pub const TOKEN: &str = "[REDACTED:token]";
pub const API_KEY: &str = "[REDACTED:api_key]";
pub const COOKIE: &str = "[REDACTED:cookie]";
pub const SECURITY_CODE: &str = "[REDACTED:security_code]";
pub const CARD: &str = "[REDACTED:card]";
pub const ID_CARD: &str = "[REDACTED:id_card]";
pub const URL_CREDENTIAL: &str = "[REDACTED:url_credential]";
pub const PRIVATE_KEY: &str = "[REDACTED:private_key]";
/// A query or fragment parameter whose name looks like a credential.
pub const URL_PARAM: &str = "[REDACTED:url_param]";
/// A path segment or parameter value that looks like a long random token.
pub const URL_TOKEN: &str = "[REDACTED:url_token]";

/// Which classes of secret are replaced by pattern. Secrets written as
/// `key=value` or `key: value`, and JSON values under a secret key, are always
/// replaced and have no switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Redaction {
    /// Prefixed API keys such as `sk-…`, `AKIA…`, `AIza…`.
    pub api_keys: bool,
    /// PEM private key blocks.
    pub private_keys: bool,
    /// Bearer and Basic credentials, GitHub, Slack and JWT tokens.
    pub tokens: bool,
    /// Payment card numbers that pass the Luhn check.
    pub cards: bool,
    /// Mainland China resident identity numbers with a valid checksum.
    pub id_cards: bool,
    /// Passwords embedded in URLs.
    pub url_credentials: bool,
}

impl Default for Redaction {
    fn default() -> Self {
        Self {
            api_keys: true,
            private_keys: true,
            tokens: true,
            cards: true,
            id_cards: true,
            url_credentials: true,
        }
    }
}

/// Replace every secret pattern in `text`. Borrows when nothing matched.
#[must_use]
pub fn redact(text: &str) -> Cow<'_, str> {
    redact_with(text, &Redaction::default())
}

/// Replace the enabled secret classes in `text`.
#[must_use]
pub fn redact_with<'a>(text: &'a str, classes: &Redaction) -> Cow<'a, str> {
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut at = 0;
    while at < text.len() {
        match match_at(text, at, classes) {
            Some(found) => {
                let buffer = out.get_or_insert_with(String::new);
                buffer.push_str(&text[copied..at + found.secret_at]);
                buffer.push_str(found.placeholder);
                at += found.consumed;
                copied = at;
            }
            None => at += utf8_len(text.as_bytes()[at]),
        }
    }
    match out {
        Some(mut buffer) => {
            buffer.push_str(&text[copied..]);
            Cow::Owned(buffer)
        }
        None => Cow::Borrowed(text),
    }
}

/// True when `text` contains a secret pattern.
#[must_use]
pub fn contains_secret(text: &str) -> bool {
    contains_secret_with(text, &Redaction::default())
}

#[must_use]
pub fn contains_secret_with(text: &str, classes: &Redaction) -> bool {
    matches!(redact_with(text, classes), Cow::Owned(_))
}

/// Redact a value read from a field of the given kind. The value of a password
/// field is replaced as a whole, whatever it looks like.
#[must_use]
pub fn redact_field(kind: super::effect::ElementKind, text: &str) -> Cow<'_, str> {
    if kind == super::effect::ElementKind::PasswordInput {
        Cow::Owned(PASSWORD.to_owned())
    } else {
        redact(text)
    }
}

/// Strip credentials from a URL so that it can be logged, archived or sent to
/// a model.
///
/// Userinfo is removed. Query and fragment parameters whose name looks like a
/// credential are masked, as are values and path segments that look like long
/// random tokens. The result then goes through [`redact_with`], so prefixed
/// keys, JWTs, bearer credentials and card numbers anywhere in the string are
/// replaced as well.
#[must_use]
pub fn redact_url(url: &str) -> Cow<'_, str> {
    redact_url_with(url, &Redaction::default())
}

#[must_use]
pub fn redact_url_with<'a>(url: &'a str, classes: &Redaction) -> Cow<'a, str> {
    let mut out = String::with_capacity(url.len());
    let mut changed = false;
    let mut rest = url;
    let mut authority = "";
    // scheme:// or //: only then is there an authority that may carry userinfo.
    let mut has_authority = false;
    if let Some((scheme, after)) = url.split_once("://")
        && is_scheme(scheme)
    {
        out.push_str(scheme);
        out.push_str("://");
        rest = after;
        has_authority = true;
    } else if let Some(after) = url.strip_prefix("//") {
        out.push_str("//");
        rest = after;
        has_authority = true;
    }
    if has_authority {
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        authority = &rest[..end];
        rest = &rest[end..];
    }
    if !authority.is_empty() {
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(&authority[at + 1..]);
                changed = true;
            }
            None => out.push_str(authority),
        }
    }
    let (path, tail) = match rest.find(['?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    for (index, segment) in path.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if looks_random(segment) {
            out.push_str(URL_TOKEN);
            changed = true;
        } else {
            out.push_str(segment);
        }
    }
    let (query, fragment) = match tail.find('#') {
        Some(i) => (&tail[..i], &tail[i..]),
        None => (tail, ""),
    };
    for part in [query, fragment] {
        let Some(body) = part.strip_prefix(['?', '#']) else {
            continue;
        };
        out.push_str(&part[..1]);
        for (index, pair) in body.split('&').enumerate() {
            if index > 0 {
                out.push('&');
            }
            if let Some((name, value)) = pair.split_once('=') {
                out.push_str(name);
                out.push('=');
                if is_credential_param(name) {
                    out.push_str(URL_PARAM);
                    changed = true;
                } else if looks_random(value) {
                    out.push_str(URL_TOKEN);
                    changed = true;
                } else {
                    out.push_str(value);
                }
            } else if looks_random(pair) {
                // A bare token in the query or fragment.
                out.push_str(URL_TOKEN);
                changed = true;
            } else {
                out.push_str(pair);
            }
        }
    }
    if !changed {
        return redact_with(url, classes);
    }
    match redact_with(&out, classes) {
        Cow::Owned(redacted) => Cow::Owned(redacted),
        Cow::Borrowed(_) => Cow::Owned(out),
    }
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// True for a long token that looks machine generated: a mixed-case token, a
/// long hexadecimal string, a UUID, or a long alphanumeric string with many
/// distinct characters. Ordinary slugs such as `2024-05-01-report-final` are
/// not matched.
fn looks_random(text: &str) -> bool {
    let len = text.len();
    if !(20..=1024).contains(&len) {
        return false;
    }
    let mut upper = false;
    let mut lower = false;
    let mut digit = false;
    let mut separator = false;
    let mut hex = true;
    let mut seen = [false; 256];
    let mut distinct = 0;
    for byte in text.bytes() {
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=' | b'%')) {
            return false;
        }
        upper |= byte.is_ascii_uppercase();
        lower |= byte.is_ascii_lowercase();
        digit |= byte.is_ascii_digit();
        separator |= matches!(byte, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=' | b'%');
        hex &= byte.is_ascii_hexdigit();
        if !seen[byte as usize] {
            seen[byte as usize] = true;
            distinct += 1;
        }
    }
    let bytes = text.as_bytes();
    let uuid = len == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes.iter().enumerate().all(|(i, b)| {
            matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit()
        });
    (upper && lower && digit)
        || (hex && len >= 32)
        || uuid
        || (!separator && digit && (upper || lower) && len >= 24 && distinct >= 10)
}

const MAX_COMPACT_KEY_BYTES: usize = 256;

fn compact_key(input: &str, strip_dot: bool) -> Option<String> {
    let mut compact = String::with_capacity(input.len().min(MAX_COMPACT_KEY_BYTES));
    for ch in input.chars() {
        if matches!(ch, '_' | '-' | ' ') || (strip_dot && ch == '.') {
            continue;
        }
        for lc in ch.to_lowercase() {
            let need = lc.len_utf8();
            if compact.len() + need > MAX_COMPACT_KEY_BYTES {
                return None;
            }
            compact.push(lc);
        }
    }
    Some(compact)
}

/// Query and fragment parameter names that carry a credential.
fn is_credential_param(name: &str) -> bool {
    let decoded = percent_decode(name);
    let Some(compact) = compact_key(&decoded, true) else {
        return false;
    };
    matches!(
        compact.as_str(),
        "key"
            | "apikey"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "idtoken"
            | "authtoken"
            | "oauthtoken"
            | "sessiontoken"
            | "session"
            | "sessionid"
            | "sid"
            | "jwt"
            | "code"
            | "password"
            | "passwd"
            | "pwd"
            | "secret"
            | "clientsecret"
            | "signature"
            | "sig"
            | "xamzsignature"
            | "xamzsecuritytoken"
            | "xgoogsignature"
            | "xgoogcredential"
            | "credential"
            | "credentials"
            | "auth"
            | "authorization"
            | "assertion"
            | "verifier"
            | "privatekey"
            | "accesskey"
            | "accesskeyid"
            | "secretkey"
            | "ticket"
            | "otp"
            | "pin"
            | "cvv"
            | "cvc"
            | "密码"
            | "口令"
            | "密钥"
            | "令牌"
            | "卡号"
    )
        || [
            "apikey",
            "accesskey",
            "privatekey",
            "clientsecret",
            "appsecret",
            "accesstoken",
            "refreshtoken",
            "sessiontoken",
            "authorization",
            "credential",
        ]
        .iter()
        .any(|marker| compact.contains(marker))
}

/// Decode a bounded number of `%XX` layers, so that a doubly escaped name
/// such as `access%255Ftoken` is read as `access_token` too. The bound keeps a
/// hostile parameter name from causing unbounded work while still covering
/// the nested escaping produced by common URL serializers.
fn percent_decode(text: &str) -> Cow<'_, str> {
    let mut current: Cow<'_, str> = Cow::Borrowed(text);
    for _ in 0..4 {
        let decoded = percent_decode_once(current.as_ref());
        if decoded.as_ref() == current.as_ref() {
            return current;
        }
        current = Cow::Owned(decoded.into_owned());
    }
    current
}

fn percent_decode_once(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    if !bytes.contains(&b'%') {
        return Cow::Borrowed(text);
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes.get(at + 1..at + 3);
        if bytes[at] == b'%'
            && let Some(pair) = hex
            && pair.iter().all(u8::is_ascii_hexdigit)
        {
            let high = (pair[0] as char).to_digit(16).unwrap_or_default() as u8;
            let low = (pair[1] as char).to_digit(16).unwrap_or_default() as u8;
            out.push(high * 16 + low);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// Redact every string, number and sensitive key in a JSON value, recursively.
pub fn redact_value(value: &mut Value) {
    redact_value_with(value, &Redaction::default());
}

pub fn redact_value_with(value: &mut Value, classes: &Redaction) {
    match value {
        Value::String(text) => {
            if let Cow::Owned(redacted) = redact_with(text, classes) {
                *text = redacted;
            }
        }
        Value::Number(number) => {
            if let Some(placeholder) = redact_number(number, classes) {
                *value = Value::String(placeholder.to_owned());
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value_with(item, classes);
            }
        }
        Value::Object(map) => {
            // An object that describes a password field loses its value entirely.
            let password_field = map.iter().any(|(key, marker)| {
                matches!(
                    key.as_str(),
                    "kind" | "type" | "tag" | "input_type" | "role"
                ) && marker.as_str().is_some_and(is_password_marker)
            });
            for (key, item) in map.iter_mut() {
                if password_field && key == "value" {
                    *item = Value::String(PASSWORD.to_owned());
                    continue;
                }
                if let Some(placeholder) = sensitive_key(key)
                    && !item.is_null()
                {
                    *item = Value::String(placeholder.to_owned());
                    continue;
                }
                redact_value_with(item, classes);
            }
        }
        _ => {}
    }
}

fn is_password_marker(marker: &str) -> bool {
    marker.eq_ignore_ascii_case("password")
        || marker.eq_ignore_ascii_case("password_input")
        || marker.eq_ignore_ascii_case("passwordinput")
        || marker.eq_ignore_ascii_case("passwd")
}

/// The placeholder for a JSON key that names a secret, whatever its value is.
fn sensitive_key(key: &str) -> Option<&'static str> {
    let compact = compact_key(key.trim(), false)?;
    let placeholder = match compact.as_str() {
        "password" | "passwd" | "pwd" | "密码" | "口令" | "登录密码" => PASSWORD,
        "secret" | "clientsecret" | "appsecret" | "credential" | "credentials" => SECRET,
        "token" | "accesstoken" | "refreshtoken" | "idtoken" | "authtoken" | "sessiontoken"
        | "sessionid" | "csrftoken" | "xsrftoken" | "authorization" | "auth"
        | "proxyauthorization" | "令牌" => TOKEN,
        "apikey" | "accesskey" | "accesskeyid" | "secretkey" | "privatekey" | "appkey" | "密钥" => {
            API_KEY
        }
        "cookie" | "setcookie" => COOKIE,
        "cvv" | "cvc" | "cvv2" | "cvc2" | "securitycode" | "安全码" => SECURITY_CODE,
        "cardnumber" | "cardno" | "bankcard" | "pan" | "卡号" | "银行卡号" => CARD,
        "idcard" | "身份证" | "身份证号" => ID_CARD,
        key if key.contains("password") || key.contains("passwd") || key.contains("pwd") => PASSWORD,
        key if key.contains("secretkey")
            || key.contains("apikey")
            || key.contains("accesskey")
            || key.contains("privatekey")
            || key.contains("appkey") => API_KEY,
        key if key.contains("clientsecret")
            || key.contains("appsecret")
            || key.contains("credential")
            || key.contains("secret") => SECRET,
        key if key.contains("token")
            || key.contains("authorization")
            || key.contains("sessionid")
            || key.contains("auth") => TOKEN,
        key if key.contains("cookie") => COOKIE,
        key if key.contains("securitycode") || key.contains("cvv") || key.contains("cvc") => {
            SECURITY_CODE
        }
        key if key.contains("cardnumber") || key.contains("cardno") || key.contains("bankcard") => {
            CARD
        }
        _ => return None,
    };
    Some(placeholder)
}

fn redact_number(number: &serde_json::Number, classes: &Redaction) -> Option<&'static str> {
    if !classes.id_cards && !classes.cards {
        return None;
    }
    let Some(mut n) = number.as_u64() else {
        return None;
    };
    // Both 18-digit id cards and 13..=19-digit payment cards are at least 10^12.
    if n < 1_000_000_000_000 {
        return None;
    }
    let mut buf = [0u8; 20];
    let mut start = buf.len();
    while n > 0 {
        start -= 1;
        buf[start] = (n % 10) as u8;
        n /= 10;
    }
    let digits = &buf[start..];
    if classes.id_cards && id_card_valid(digits) {
        return Some(ID_CARD);
    }
    if classes.cards && (13..=19).contains(&digits.len()) && luhn(digits) {
        return Some(CARD);
    }
    None
}

struct Found {
    /// Bytes consumed from the scan position, including the kept prefix.
    consumed: usize,
    /// Offset of the secret within the consumed span.
    secret_at: usize,
    placeholder: &'static str,
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

fn token_run(text: &str, allowed: impl Fn(char) -> bool) -> usize {
    text.char_indices()
        .find(|(_, c)| !allowed(*c))
        .map_or(text.len(), |(i, _)| i)
}

fn find_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn match_at(text: &str, at: usize, classes: &Redaction) -> Option<Found> {
    let rest = &text[at..];
    let prev = text[..at].chars().next_back();
    // Every pattern starts with an ASCII letter, digit, `-`, `:` or the lead
    // byte of a CJK key. Anything else cannot begin a match, and this keeps
    // the per-character cost low on long texts.
    let first = rest.as_bytes()[0];
    if !(first.is_ascii_alphanumeric()
        || matches!(first, b'-' | b':')
        || (0xE4..=0xE9).contains(&first))
    {
        return None;
    }
    if classes.private_keys
        && let Some(found) = match_pem(rest)
    {
        return Some(found);
    }
    if (classes.api_keys || classes.tokens)
        && let Some(found) = match_prefixed(rest, prev, classes)
    {
        return Some(found);
    }
    if classes.tokens
        && let Some(found) = match_bearer(rest, prev)
    {
        return Some(found);
    }
    if classes.url_credentials
        && let Some(found) = match_url_credential(rest)
    {
        return Some(found);
    }
    if let Some(found) = match_key_value(rest, prev) {
        return Some(found);
    }
    if classes.id_cards
        && let Some(found) = match_id_card(rest, prev)
    {
        return Some(found);
    }
    if classes.cards
        && let Some(found) = match_card(rest, prev)
    {
        return Some(found);
    }
    None
}

fn match_pem(rest: &str) -> Option<Found> {
    const BEGIN: &[u8] = b"-----BEGIN ";
    if !rest
        .as_bytes()
        .get(..BEGIN.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(BEGIN))
    {
        return None;
    }
    let header_end = find_ci(&rest.as_bytes()[BEGIN.len()..], b"-----")? + BEGIN.len() + 5;
    let header = &rest[..header_end];
    find_ci(header.as_bytes(), b"PRIVATE KEY")?;
    // A block without its end marker is redacted to the end of the text.
    let consumed = find_ci(&rest.as_bytes()[header_end..], b"-----END ")
        .and_then(|end| {
            find_ci(&rest.as_bytes()[header_end + end + 9..], b"-----")
                .map(|close| header_end + end + 9 + close + 5)
        })
        .unwrap_or(rest.len());
    Some(Found {
        consumed,
        secret_at: 0,
        placeholder: PRIVATE_KEY,
    })
}

fn match_prefixed(rest: &str, prev: Option<char>, classes: &Redaction) -> Option<Found> {
    if prev.is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    let bytes = rest.as_bytes();
    let whole = |len: usize, placeholder: &'static str| Found {
        consumed: len,
        secret_at: 0,
        placeholder,
    };
    let key_chars = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if classes.api_keys {
        if bytes.len() > 3 && bytes[..3].eq_ignore_ascii_case(b"sk-") {
            let run = token_run(&rest[3..], key_chars);
            if run >= 16 {
                return Some(whole(3 + run, API_KEY));
            }
        }
        if let Some(tail) = rest.strip_prefix("AKIA") {
            let run = token_run(tail, |c: char| c.is_ascii_alphanumeric());
            if run == 16 {
                return Some(whole(20, API_KEY));
            }
        }
        if let Some(tail) = rest.strip_prefix("AIza") {
            let run = token_run(tail, key_chars);
            if run >= 30 {
                return Some(whole(4 + run, API_KEY));
            }
        }
        // Stripe-style keys with an underscore: sk_live_, pk_test_, rk_live_, whsec_.
        if bytes.len() > 8 {
            let head = &bytes[..8];
            let kind = head[..3].eq_ignore_ascii_case(b"sk_")
                || head[..3].eq_ignore_ascii_case(b"pk_")
                || head[..3].eq_ignore_ascii_case(b"rk_");
            let mode = head[3..].eq_ignore_ascii_case(b"live_") || head[3..].eq_ignore_ascii_case(b"test_");
            if kind && mode {
                let run = token_run(&rest[8..], key_chars);
                if run >= 10 {
                    return Some(whole(8 + run, API_KEY));
                }
            }
        }
        // `whsec_` is six bytes, not the eight-byte `sk_live_` shape above.
        // Comparing the eight-byte `head` with the six-byte literal never
        // matched and silently left Stripe webhook secrets unredacted.
        if bytes.len() > 6 && bytes[..6].eq_ignore_ascii_case(b"whsec_") {
            let run = token_run(&rest[6..], key_chars);
            if run >= 10 {
                return Some(whole(6 + run, API_KEY));
            }
        }
        // Mailgun: key- followed by exactly 32 hex digits.
        if let Some(tail) = rest.strip_prefix("key-") {
            let run = token_run(tail, |c: char| c.is_ascii_hexdigit());
            if run == 32 {
                return Some(whole(36, API_KEY));
            }
        }
    }
    if classes.tokens {
        for (prefix, minimum) in [
            ("ghp_", 20),
            ("gho_", 20),
            ("ghu_", 20),
            ("ghs_", 20),
            ("ghr_", 20),
            ("github_pat_", 20),
            ("npm_", 20),
            ("hf_", 20),
            ("glpat-", 12),
            ("glrt-", 12),
            ("gldt-", 12),
            ("pypi-", 20),
            ("sq0atp-", 20),
            ("sq0csp-", 20),
        ] {
            if let Some(tail) = rest.strip_prefix(prefix) {
                let run = token_run(tail, key_chars);
                if run >= minimum {
                    return Some(whole(prefix.len() + run, TOKEN));
                }
            }
        }
        if bytes.len() > 5
            && bytes[..3].eq_ignore_ascii_case(b"xox")
            && matches!(bytes[3] | 0x20, b'b' | b'a' | b'p' | b'r' | b's')
            && bytes[4] == b'-'
        {
            let run = token_run(&rest[5..], key_chars);
            if run >= 10 {
                return Some(whole(5 + run, TOKEN));
            }
        }
        if let Some(tail) = rest.strip_prefix("eyJ") {
            let first = token_run(tail, key_chars);
            let second_at = 3 + first;
            let second = rest
                .as_bytes()
                .get(second_at)
                .filter(|c| **c == b'.')
                .map(|_| token_run(&rest[second_at + 1..], key_chars))?;
            let third_at = second_at + 1 + second;
            let third = rest
                .as_bytes()
                .get(third_at)
                .filter(|c| **c == b'.')
                .map(|_| token_run(&rest[third_at + 1..], key_chars))?;
            if first >= 8 && second >= 8 && third >= 8 {
                return Some(whole(third_at + 1 + third, TOKEN));
            }
        }
        // SendGrid: SG.<key>.<secret>
        if let Some(tail) = rest.strip_prefix("SG.") {
            let first = token_run(tail, key_chars);
            let second = tail
                .as_bytes()
                .get(first)
                .filter(|c| **c == b'.')
                .map(|_| token_run(&tail[first + 1..], key_chars))?;
            if first >= 10 && second >= 10 {
                return Some(whole(3 + first + 1 + second, TOKEN));
            }
        }
    }
    None
}

fn match_bearer(rest: &str, prev: Option<char>) -> Option<Found> {
    if prev.is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    let bytes = rest.as_bytes();
    let scheme_len = if bytes.len() >= 6 && bytes[..6].eq_ignore_ascii_case(b"bearer") {
        6
    } else if bytes.len() >= 5 && bytes[..5].eq_ignore_ascii_case(b"basic") {
        5
    } else {
        return None;
    };
    let after = &rest[scheme_len..];
    let gap = after.len() - after.trim_start().len();
    if gap == 0 {
        return None;
    }
    let run = token_run(
        &after[gap..],
        |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '=' | '-'),
    );
    if run < 4 {
        return None;
    }
    Some(Found {
        consumed: scheme_len + gap + run,
        secret_at: scheme_len + gap,
        placeholder: TOKEN,
    })
}

fn match_url_credential(rest: &str) -> Option<Found> {
    if !rest.starts_with("://") {
        return None;
    }
    let authority = &rest[3..];
    let end = authority
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>' | ')' | ']')
        })
        .unwrap_or(authority.len());
    let authority = &authority[..end];
    let at = authority.rfind('@')?;
    let colon = authority[..at].find(':')?;
    if colon + 1 >= at {
        return None;
    }
    if authority[colon + 1..at].starts_with("[REDACTED:") {
        return None;
    }
    Some(Found {
        consumed: 3 + at,
        secret_at: 3 + colon + 1,
        placeholder: URL_CREDENTIAL,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SecretClass {
    Password,
    Secret,
    Token,
    ApiKey,
    Cookie,
    SecurityCode,
    Card,
    IdCard,
}

impl SecretClass {
    const fn placeholder(self) -> &'static str {
        match self {
            Self::Password => PASSWORD,
            Self::Secret => SECRET,
            Self::Token => TOKEN,
            Self::ApiKey => API_KEY,
            Self::Cookie => COOKIE,
            Self::SecurityCode => SECURITY_CODE,
            Self::Card => CARD,
            Self::IdCard => ID_CARD,
        }
    }
}

/// Key names whose value is a secret. Longer names come first so that
/// `secret_key` is not read as `secret`.
const SECRET_KEYS: &[(&str, SecretClass)] = &[
    ("proxy-authorization", SecretClass::Token),
    ("authorization", SecretClass::Token),
    ("security_code", SecretClass::SecurityCode),
    ("refresh_token", SecretClass::Token),
    ("client_secret", SecretClass::Secret),
    ("access_key_id", SecretClass::ApiKey),
    ("access_token", SecretClass::Token),
    ("session_token", SecretClass::Token),
    ("银行卡号", SecretClass::Card),
    ("private_key", SecretClass::ApiKey),
    ("card_number", SecretClass::Card),
    ("credentials", SecretClass::Secret),
    ("登录密码", SecretClass::Password),
    ("set-cookie", SecretClass::Cookie),
    ("session_id", SecretClass::Token),
    ("csrf_token", SecretClass::Token),
    ("xsrf_token", SecretClass::Token),
    ("secret_key", SecretClass::ApiKey),
    ("access_key", SecretClass::ApiKey),
    ("app_secret", SecretClass::Secret),
    ("credential", SecretClass::Secret),
    ("身份证号", SecretClass::IdCard),
    ("sessionid", SecretClass::Token),
    ("bank_card", SecretClass::Card),
    ("x-api-key", SecretClass::ApiKey),
    ("cardnumber", SecretClass::Card),
    ("password", SecretClass::Password),
    ("api_key", SecretClass::ApiKey),
    ("api-key", SecretClass::ApiKey),
    ("app_key", SecretClass::ApiKey),
    ("card_no", SecretClass::Card),
    ("id_card", SecretClass::IdCard),
    ("安全码", SecretClass::SecurityCode),
    ("身份证", SecretClass::IdCard),
    ("apikey", SecretClass::ApiKey),
    ("passwd", SecretClass::Password),
    ("secret", SecretClass::Secret),
    ("cookie", SecretClass::Cookie),
    ("idcard", SecretClass::IdCard),
    ("密码", SecretClass::Password),
    ("口令", SecretClass::Password),
    ("密钥", SecretClass::ApiKey),
    ("令牌", SecretClass::Token),
    ("卡号", SecretClass::Card),
    ("token", SecretClass::Token),
    ("cvv2", SecretClass::SecurityCode),
    ("cvc2", SecretClass::SecurityCode),
    ("auth", SecretClass::Token),
    ("pwd", SecretClass::Password),
    ("cvv", SecretClass::SecurityCode),
    ("cvc", SecretClass::SecurityCode),
    ("pan", SecretClass::Card),
    ("sid", SecretClass::Token),
];

const AUTH_KEYS: &[&str] = &["authorization", "proxy-authorization", "auth"];
const AUTH_SCHEMES: &[&str] = &["bearer", "basic", "token", "digest", "hmac", "negotiate"];
const NON_SECRET_LITERALS: &[&str] = &["null", "none", "true", "false", "undefined", "nil"];

fn is_value_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ',' | ';' | '&' | '"' | '\'' | '<' | '>' | ')' | ']' | '}' | '`' | '|' | '\\' | '#'
        )
}

/// Offset of the first character that is not whitespace or a quote.
fn skip_filler(text: &str) -> usize {
    text.char_indices()
        .find(|(_, c)| !(c.is_whitespace() || *c == '"' || *c == '\''))
        .map_or(text.len(), |(i, _)| i)
}

fn match_key_value(rest: &str, prev: Option<char>) -> Option<Found> {
    for (key, class) in SECRET_KEYS {
        let key_len = key.len();
        if rest.len() < key_len || !rest.as_bytes()[..key_len].eq_ignore_ascii_case(key.as_bytes())
        {
            continue;
        }
        if key.is_ascii() && prev.is_some_and(|c| c.is_alphanumeric()) {
            continue;
        }
        let tail = &rest[key_len..];
        // The key must end here: `tokenizer=` and `token_id=` are not this key.
        if tail
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-')
        {
            continue;
        }
        let after_separator = tail
            .char_indices()
            .find(|(_, c)| !(c.is_whitespace() || *c == '"' || *c == '\''))
            .filter(|(_, c)| matches!(*c, ':' | '=' | '：' | '＝'))
            .map(|(i, c)| i + c.len_utf8())?;
        let value_at = after_separator + skip_filler(&tail[after_separator..]);
        let value = &tail[value_at..];
        let run = token_run(value, |c| !is_value_delimiter(c));
        if run == 0 {
            continue;
        }
        let first = &value[..run];
        if first.starts_with("[REDACTED:")
            || NON_SECRET_LITERALS.contains(&first.to_ascii_lowercase().as_str())
        {
            continue;
        }
        let mut secret_len = run;
        if AUTH_KEYS.contains(key)
            && AUTH_SCHEMES.contains(&first.to_ascii_lowercase().as_str())
        {
            // `Authorization: Bearer <token>`: the scheme word is not the secret.
            let gap = value[run..].len() - value[run..].trim_start().len();
            let second = token_run(&value[run + gap..], |c| !is_value_delimiter(c));
            if gap > 0 && second > 0 {
                secret_len = run + gap + second;
            }
        }
        if *class != SecretClass::Password && secret_len < 4 {
            continue;
        }
        return Some(Found {
            consumed: key_len + value_at + secret_len,
            secret_at: key_len + value_at,
            placeholder: class.placeholder(),
        });
    }
    None
}

const ID_REGIONS: &[u8] = &[
    11, 12, 13, 14, 15, 21, 22, 23, 31, 32, 33, 34, 35, 36, 37, 41, 42, 43, 44, 45, 46, 50, 51,
    52, 53, 54, 61, 62, 63, 64, 65, 71, 81, 82, 83,
];

/// ISO 7064 MOD 11-2 check over 17 digits, returning the expected check character.
fn id_check_char(digits: &[u8]) -> u8 {
    let mut sum = 0u32;
    for (index, digit) in digits[..17].iter().enumerate() {
        let weight = 2u32.pow(17 - index as u32) % 11;
        sum += u32::from(*digit) * weight;
    }
    match (12 - sum % 11) % 11 {
        10 => b'X',
        other => b'0' + other as u8,
    }
}

fn id_card_valid(digits: &[u8]) -> bool {
    if digits.len() != 18 || !digits[..17].iter().all(|d| *d <= 9) {
        return false;
    }
    let region = digits[0] * 10 + digits[1];
    let year = u32::from(digits[6]) * 1000
        + u32::from(digits[7]) * 100
        + u32::from(digits[8]) * 10
        + u32::from(digits[9]);
    let month = digits[10] * 10 + digits[11];
    let day = digits[12] * 10 + digits[13];
    let check = if digits[17] == 10 { b'X' } else { b'0' + digits[17] };
    ID_REGIONS.contains(&region)
        && (1900..=2099).contains(&year)
        && (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && id_check_char(digits) == check
}

fn match_id_card(rest: &str, prev: Option<char>) -> Option<Found> {
    if prev.is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    let bytes = rest.as_bytes();
    if bytes.len() < 18 || !bytes[..17].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let check = match bytes[17] {
        b'0'..=b'9' => bytes[17] - b'0',
        b'X' | b'x' => 10,
        _ => return None,
    };
    if rest[18..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric())
    {
        return None;
    }
    let mut all = [0u8; 18];
    for (dst, &byte) in all[..17].iter_mut().zip(&bytes[..17]) {
        *dst = byte - b'0';
    }
    all[17] = check;
    if !id_card_valid(&all) {
        return None;
    }
    Some(Found {
        consumed: 18,
        secret_at: 0,
        placeholder: ID_CARD,
    })
}

fn luhn(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    for (index, digit) in digits.iter().rev().enumerate() {
        let mut value = u32::from(*digit);
        if index % 2 == 1 {
            value *= 2;
            if value > 9 {
                value -= 9;
            }
        }
        sum += value;
    }
    sum.is_multiple_of(10)
}

fn match_card(rest: &str, prev: Option<char>) -> Option<Found> {
    if prev.is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut digits = [0u8; 19];
    let mut len = 0usize;
    let mut at = 0;
    let mut end = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte.is_ascii_digit() {
            if len == 19 {
                return None;
            }
            digits[len] = byte - b'0';
            len += 1;
            at += 1;
            end = at;
        } else if (byte == b' ' || byte == b'-')
            && len > 0
            && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)
        {
            at += 1;
        } else {
            break;
        }
    }
    if len < 13 {
        return None;
    }
    if rest[end..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric())
    {
        return None;
    }
    if !luhn(&digits[..len]) {
        return None;
    }
    Some(Found {
        consumed: end,
        secret_at: 0,
        placeholder: CARD,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrows_clean_text() {
        let text = "nothing to see, 订单 42, version 1.2.3";
        assert!(matches!(redact(text), Cow::Borrowed(s) if s == text));
    }

    #[test]
    fn redaction_is_idempotent() {
        let once = redact(concat!("token=", "abcdef123456 password=hunter2")).into_owned();
        assert_eq!(redact(&once), once);
    }

    #[test]
    fn url_cleanup_keeps_structure_and_drops_credentials() {
        assert_eq!(redact_url("https://user:pw@example.com/a"), "https://example.com/a");
        assert_eq!(redact_url("//user@example.com/a"), "//example.com/a");
        assert_eq!(
            redact_url("https://example.com/a?token=abcdef123456&page=2"),
            "https://example.com/a?token=[REDACTED:url_param]&page=2"
        );
        assert_eq!(
            redact_url("https://example.com/r/0123456789abcdef0123456789abcdef"),
            "https://example.com/r/[REDACTED:url_token]"
        );
        // A reference without an authority is left alone.
        assert_eq!(redact_url("mailto:someone@example.com"), "mailto:someone@example.com");
        assert_eq!(redact_url("/orders/17?time=12:30"), "/orders/17?time=12:30");
        assert!(matches!(
            redact_url("https://example.com/orders/17"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn url_credentials_decode_nested_percent_escapes() {
        assert_eq!(
            redact_url("https://example.com/cb?access%255Ftoken=secret123"),
            "https://example.com/cb?access%255Ftoken=[REDACTED:url_param]"
        );
    }

    #[test]
    fn pem_redaction_accepts_case_variants_of_armour_markers() {
        let text = "-----begin rsa private key-----\nsecret\n-----end rsa private key-----";
        let redacted = redact(text);
        assert!(!redacted.contains("secret"));
        assert!(redacted.contains("[REDACTED:private_key]"));
    }

    #[test]
    fn random_token_heuristic_spares_ordinary_segments() {
        for ordinary in [
            "2024-05-01-report-final-v2",
            "how-to-do-x-2024",
            "report2024finalversion",
            "TheQuickBrownFoxJumpsOver",
            "orders",
        ] {
            assert!(!looks_random(ordinary), "{ordinary}");
        }
        for token in [
            "AbCdEfGhIjKlMnOpQrStUvWxYz012345",
            "0123456789abcdef0123456789abcdef",
            "550e8400-e29b-41d4-a716-446655440000",
            "a1b2c3d4e5f6g7h8i9j0k1l2m3",
        ] {
            assert!(looks_random(token), "{token}");
        }
    }

    #[test]
    fn luhn_and_id_checks() {
        assert!(luhn(&[4, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]));
        assert!(!luhn(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 1, 2, 3]));
        let id: Vec<u8> = "11010519491231002X"
            .bytes()
            .map(|b| if b == b'X' { 10 } else { b - b'0' })
            .collect();
        assert!(id_card_valid(&id));
    }
}
