//! Lookalike host detection for a configurable list of protected domains.
//!
//! Without a public suffix list the check is a heuristic. It catches the
//! common shapes of an imitation: a confusable spelling, the brand used as a
//! subdomain label of another domain, the brand glued to a deceptive word, and
//! punycode labels. It cannot tell `paypal.net` from a regional site of the
//! same brand; an allowed list entry is the way to express that exception.
use super::policy::normalize_host;
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookalikeKind {
    /// A label is punycode, so the displayed name cannot be checked here.
    Punycode,
    /// The brand is a label of a domain that is not the protected one.
    BrandLabel,
    /// The brand is glued to a deceptive word such as `secure` or `login`.
    DeceptiveToken,
    /// A label is within one or two edits of the brand.
    Confusable,
    /// A deceptive word is glued in front of the brand without a separator,
    /// as in `securepaypal`.
    ConcatenatedWord,
    /// The brand is followed by a deceptive word without a separator, as in
    /// `paypalsecurity`. Real brand domains have this shape too
    /// (`microsoftonline`), so this kind is reported separately.
    BrandSuffix,
}

/// A host that imitates `brand`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lookalike {
    pub kind: LookalikeKind,
    /// The protected domain or token that was imitated.
    pub brand: String,
}

/// Second-level public suffixes, enough to find the registrable label of the
/// common two-level country domains.
const SECOND_LEVEL_SUFFIXES: &[&str] = &[
    "com.cn",
    "net.cn",
    "org.cn",
    "gov.cn",
    "edu.cn",
    "ac.cn",
    "com.hk",
    "com.tw",
    "com.au",
    "co.uk",
    "org.uk",
    "co.jp",
    "ne.jp",
    "co.kr",
    "com.sg",
    "com.my",
    "com.br",
    "com.mx",
    "com.ar",
    "co.in",
    "co.nz",
    "co.za",
    "com.tr",
    "com.ua",
    "com.pl",
    "co.il",
    "com.sa",
    "com.eg",
    "com.pk",
    "com.vn",
    "co.id",
    "com.ph",
];

const DECEPTIVE_WORDS: &[&str] = &[
    "secure",
    "security",
    "login",
    "signin",
    "verify",
    "verification",
    "account",
    "accounts",
    "update",
    "confirm",
    "confirmation",
    "support",
    "wallet",
    "auth",
    "authenticate",
    "recovery",
    "recover",
    "unlock",
    "suspended",
    "limited",
    "billing",
    "invoice",
    "payment",
    "payments",
    "official",
    "service",
    "services",
    "online",
    "help",
    "center",
    "centre",
    "portal",
    "access",
    "identity",
    // Generic words that sit in front of a brand in phishing domains.
    "my",
    "your",
    "user",
    "member",
    "customer",
    "client",
];

/// Words too generic to prove intent when glued in front of a brand. They
/// still count when they are separate hyphen tokens (`my-paypal`).
const GENERIC_WORDS: &[&str] = &["my", "your", "user", "member", "customer", "client"];

fn is_deceptive_prefix(word: &str) -> bool {
    DECEPTIVE_WORDS.contains(&word) && !GENERIC_WORDS.contains(&word)
}

fn registrable_index(labels: &[&str]) -> usize {
    let n = labels.len();
    if n >= 3
        && SECOND_LEVEL_SUFFIXES
            .iter()
            .filter_map(|suffix| suffix.split_once('.'))
            .any(|(a, b)| labels[n - 2] == a && labels[n - 1] == b)
    {
        n - 3
    } else {
        n.saturating_sub(2)
    }
}

fn normalize_host_cow(host: &str) -> Cow<'_, str> {
    if !host.ends_with('.') && !host.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(host)
    } else {
        Cow::Owned(normalize_host(host))
    }
}

fn needs_canonical(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes
        .iter()
        .any(|&b| matches!(b, b'0' | b'1' | b'i' | b'3' | b'4' | b'5' | b'6' | b'8'))
        || bytes
            .windows(2)
            .any(|pair| matches!(pair, b"rn" | b"nn" | b"vv" | b"cl"))
}

fn canonical_cow(token: &str) -> Cow<'_, str> {
    if needs_canonical(token) {
        Cow::Owned(canonical(token))
    } else {
        Cow::Borrowed(token)
    }
}

/// Fold the character substitutions phishing domains rely on, so that
/// `paypa1`, `rnicrosoft` and `app1e` compare equal to the brands they imitate.
fn canonical(token: &str) -> String {
    let bytes = token.as_bytes();
    let mut out = String::with_capacity(token.len());
    let mut at = 0;
    while at < bytes.len() {
        let pair = token.get(at..at + 2);
        let (folded, consumed) = match pair {
            Some("rn" | "nn") => ("m", 2),
            Some("vv") => ("w", 2),
            Some("cl") => ("d", 2),
            _ => match bytes[at] {
                b'0' => ("o", 1),
                b'1' | b'i' => ("l", 1),
                b'3' => ("e", 1),
                b'4' => ("a", 1),
                b'5' => ("s", 1),
                b'6' => ("g", 1),
                b'8' => ("b", 1),
                _ => {
                    // Anything else, including a multi-byte character, is kept whole.
                    let c = token[at..].chars().next().expect("at is a char boundary");
                    out.push(c);
                    at += c.len_utf8();
                    continue;
                }
            },
        };
        out.push_str(folded);
        at += consumed;
    }
    out
}

#[cfg(test)]
fn edit_distance(a: &str, b: &str) -> usize {
    let mut row = Vec::new();
    edit_distance_with_row(a, b, &mut row)
}

fn edit_distance_with_row(a: &str, b: &str, row: &mut Vec<usize>) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    row.clear();
    row.extend(0..=b.len());
    for (i, &x) in a.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, &y) in b.iter().enumerate() {
            let above = row[j + 1];
            let substitution = diag + usize::from(x != y);
            let next = (above + 1).min(row[j] + 1).min(substitution);
            diag = above;
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// Returns the imitation `host` performs, if any. A host that is the protected
/// domain or one of its subdomains is never a lookalike.
#[must_use]
pub fn lookalike(host: &str, protected: &[String]) -> Option<Lookalike> {
    let host = normalize_host_cow(host);
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|label| label.starts_with("xn--")) {
        return Some(Lookalike {
            kind: LookalikeKind::Punycode,
            brand: "xn--".to_owned(),
        });
    }
    if protected.is_empty() {
        return None;
    }
    let registrable = registrable_index(&labels);
    // Fold every hyphen token once, not once per protected domain.
    let mut tokens: Vec<(usize, &str, Cow<'_, str>)> = Vec::new();
    for (index, label) in labels.iter().enumerate() {
        for token in label.split('-').filter(|t| !t.is_empty()) {
            tokens.push((index, token, canonical_cow(token)));
        }
    }
    let mut dp_row = Vec::new();
    for domain in protected {
        let domain = normalize_host_cow(domain);
        if host == domain
            || host
                .strip_suffix(domain.as_ref())
                .is_some_and(|prefix| prefix.ends_with('.'))
        {
            continue;
        }
        let Some(brand) = domain.split('.').next().filter(|b| !b.is_empty()) else {
            continue;
        };
        let folded_brand = canonical_cow(brand);
        // Short brands have too many ordinary neighbours for a raw edit
        // distance: `phase` is one edit from `chase`. They are matched only
        // on the folded substitutions.
        let threshold = match brand.len() {
            0..=5 => 0,
            6..=8 => 1,
            _ => 2,
        };
        // `securepaypal`: a deceptive word glued in front of the brand.
        for label in &labels {
            if let Some(prefix) = label.strip_suffix(brand)
                && is_deceptive_prefix(prefix)
            {
                return Some(Lookalike {
                    kind: LookalikeKind::ConcatenatedWord,
                    brand: domain.into_owned(),
                });
            }
        }
        for (index, token, folded) in &tokens {
            if *token == brand {
                if *index != registrable {
                    return Some(Lookalike {
                        kind: LookalikeKind::BrandLabel,
                        brand: domain.into_owned(),
                    });
                }
                let deceptive = labels[*index]
                    .split('-')
                    .any(|t| t != brand && DECEPTIVE_WORDS.contains(&t));
                if deceptive {
                    return Some(Lookalike {
                        kind: LookalikeKind::DeceptiveToken,
                        brand: domain.into_owned(),
                    });
                }
            } else {
                let close = folded.as_ref() == folded_brand.as_ref()
                    || (threshold > 0
                        && token.len().abs_diff(brand.len()) <= threshold
                        && edit_distance_with_row(token, brand, &mut dp_row) <= threshold);
                if close {
                    return Some(Lookalike {
                        kind: LookalikeKind::Confusable,
                        brand: domain.into_owned(),
                    });
                }
            }
        }
    }
    None
}

/// `paypalsecurity`: the brand followed by a deceptive word without a
/// separator. Kept apart from [`lookalike`] because real brand domains have
/// this shape (`microsoftonline`, `facebooklogin`); the engine asks for a
/// human instead of denying outright.
#[must_use]
pub fn brand_concat(host: &str, protected: &[String]) -> Option<Lookalike> {
    if protected.is_empty() {
        return None;
    }
    let host = normalize_host_cow(host);
    for domain in protected {
        let domain = normalize_host_cow(domain);
        if host == domain
            || host
                .strip_suffix(domain.as_ref())
                .is_some_and(|prefix| prefix.ends_with('.'))
        {
            continue;
        }
        let Some(brand) = domain.split('.').next().filter(|b| !b.is_empty()) else {
            continue;
        };
        for label in host.split('.') {
            if let Some(suffix) = label.strip_prefix(brand)
                && DECEPTIVE_WORDS.contains(&suffix)
            {
                return Some(Lookalike {
                    kind: LookalikeKind::BrandSuffix,
                    brand: domain.into_owned(),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protected() -> Vec<String> {
        ["paypal.com", "microsoft.com", "google.com", "apple.com", "chase.com"]
            .map(str::to_owned)
            .to_vec()
    }

    #[test]
    fn flags_imitations() {
        for host in [
            "paypa1.com",
            "rnicrosoft.com",
            "micorsoft.com",
            "g00gle.com",
            "app1e.com",
            "paypal.com.evil.test",
            "login.paypal.evil.test",
            "secure-paypal.evil.test",
            "paypal-secure.com",
            "login-microsoft.net",
            "securepaypal.com",
            "loginpaypal.com",
            "my-paypal.test",
            "xn--p1ai",
        ] {
            assert!(lookalike(host, &protected()).is_some(), "{host}");
        }
    }

    #[test]
    fn leaves_legitimate_hosts_alone() {
        for host in [
            "paypal.com",
            "www.paypal.com",
            "microsoft.com",
            "microsoftonline.com",
            "amazonaws.com",
            "googleblog.com",
            "phase.com",
            "example.com",
        ] {
            assert!(lookalike(host, &protected()).is_none(), "{host}");
        }
    }

    #[test]
    fn brand_first_concatenation_is_reported_separately() {
        for host in ["paypalsecurity.com", "microsoftonline.com", "login.microsoftonline.com"] {
            let hit = brand_concat(host, &protected()).unwrap_or_else(|| panic!("{host}"));
            assert_eq!(hit.kind, LookalikeKind::BrandSuffix);
        }
        for host in ["paypal.com", "www.paypal.com", "paypal-secure.com", "example.com"] {
            assert!(brand_concat(host, &protected()).is_none(), "{host}");
        }
    }

    #[test]
    fn folds_substitutions() {
        assert_eq!(canonical("paypa1"), canonical("paypal"));
        assert_eq!(canonical("rnicrosoft"), canonical("microsoft"));
        assert_eq!(canonical("app1e"), canonical("apple"));
        assert_ne!(canonical("phase"), canonical("chase"));
    }

    #[test]
    fn empty_protected_and_second_level_suffixes_behave_as_expected() {
        assert!(lookalike("example.com", &[]).is_none());
        assert_eq!(lookalike("xn--p1ai", &[]).map(|l| l.kind), Some(LookalikeKind::Punycode));
        assert!(brand_concat("paypalsecurity.com", &[]).is_none());

        let uk_protected = vec!["paypal.co.uk".to_owned()];
        assert!(lookalike("www.paypal.co.uk", &uk_protected).is_none());
        assert_eq!(
            lookalike("paypal.evil.co.uk", &uk_protected).map(|l| l.kind),
            Some(LookalikeKind::BrandLabel)
        );
        assert_eq!(edit_distance("micorsoft", "microsoft"), 2);
        assert_eq!(edit_distance("microsft", "microsoft"), 1);
        assert_eq!(edit_distance("microsoft", "microsoft"), 0);
    }
}
